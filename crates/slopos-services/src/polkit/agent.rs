//! The polkit authentication agent on the system bus.
//!
//! The agent registers with `org.freedesktop.PolicyKit1.Authority`
//! (`RegisterAuthenticationAgent`, subject `unix-session`: the login session)
//! and serves `org.freedesktop.PolicyKit1.AuthenticationAgent` at its own
//! object path. polkit calls `BeginAuthentication` and takes its reply to mean
//! that the authentication is over, so the call is answered only when a
//! request thread, which runs the helper and asks the UI for the password
//! through a [`PromptSink`], is done. The helper is setuid root and tells the
//! Authority about a success itself; only root may. A wrong password is asked
//! for again within the same call, [`ATTEMPTS`] times at most.
//! `CancelAuthentication` stops a request. The agent never checks or stores a
//! password: the helper and polkit do that.
//!
//! `scripts/qa/polkit-runtime.sh` runs it against a real polkitd and helper.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures::{
    executor::block_on,
    future::{select, Either},
};
use tokio::sync::oneshot;
use zbus::{
    zvariant::{OwnedValue, Value},
    Connection,
};

use super::{
    helper::{CancelToken, Conversation, Helper, HelperOutcome},
    state::{choose_identity, AuthRequest, Failure, Identity},
};
use crate::polkit::helper::username_for_uid;

pub use zeroize::Zeroizing;

pub const AUTHORITY_SERVICE: &str = "org.freedesktop.PolicyKit1";
pub const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
pub const AUTHORITY_INTERFACE: &str = "org.freedesktop.PolicyKit1.Authority";
pub const AGENT_INTERFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
/// Where the agent serves its interface. Any path works; polkit learns it
/// from the registration call.
pub const AGENT_OBJECT_PATH: &str = "/org/slopos/PolicyKit1/AuthenticationAgent";

/// How many passwords one request accepts before it fails.
pub const ATTEMPTS: u32 = 3;

/// A `(sa{sv})` subject or identity as it crosses D-Bus.
pub type Wire = (String, HashMap<String, OwnedValue>);

#[derive(Debug, thiserror::Error)]
pub enum PolkitError {
    #[error("polkit D-Bus error: {0}")]
    Bus(#[from] zbus::Error),
    #[error("cannot read this process's start time: {0}")]
    StartTime(#[source] std::io::Error),
    #[error("polkit reused authentication cookie {0:?}")]
    DuplicateCookie(String),
    #[error("polkit offered no identity this agent can authenticate as")]
    NoIdentity,
    #[error("no account exists for uid {0}")]
    UnknownUser(u32),
    #[error("could not start a request thread: {0}")]
    Thread(#[source] std::io::Error),
    #[error("could not encode a D-Bus value: {0}")]
    Encode(#[from] zbus::zvariant::Error),
    #[error("this process belongs to no login session: {0}")]
    NoSession(#[source] zbus::Error),
}

/// What `BeginAuthentication` answers when it did not authenticate. polkit
/// tells a dismissed dialog apart from a failure by the error's name.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
enum Refusal {
    #[zbus(error)]
    ZBus(zbus::Error),
    Cancelled(String),
    Failed(String),
}

/// What the UI needs to show one password prompt.
#[derive(Debug)]
pub struct PromptRequest {
    pub cookie: String,
    pub action_id: String,
    /// polkit's message, shown as the dialog text.
    pub message: String,
    /// The account the password is for.
    pub username: String,
    /// True when polkit retried after the helper rejected the last password.
    pub wrong_password: bool,
    /// Cancelled once polkit withdraws the request. A UI that had the prompt
    /// waiting must not open it then.
    pub withdrawn: Arc<CancelToken>,
    /// Answer exactly once. Dropping it counts as cancelled.
    pub reply: oneshot::Sender<PromptReply>,
}

#[derive(Debug)]
pub enum PromptReply {
    Password(Zeroizing<String>),
    Cancel,
}

/// Commands from the agent to the UI.
#[derive(Debug)]
pub enum UiCommand {
    Prompt(PromptRequest),
    /// The request with this cookie was cancelled; close its dialog and drop
    /// its reply.
    Cancel {
        cookie: String,
    },
    /// Show a failure message (dialog with one OK button).
    Error(String),
}

/// Where the agent sends UI commands. Implemented for `mpsc::Sender`; the
/// window process wraps its sender so it can wake its event loop too.
pub trait PromptSink: Send + Sync + 'static {
    /// False when the UI is gone.
    fn send(&self, command: UiCommand) -> bool;
}

impl PromptSink for std::sync::mpsc::Sender<UiCommand> {
    fn send(&self, command: UiCommand) -> bool {
        std::sync::mpsc::Sender::send(self, command).is_ok()
    }
}

/// Decode one identity from polkit's `(sa{sv})`. Only `unix-user` with a
/// `uid` is usable; anything else is kept as `Other`.
pub fn identity_from_wire(kind: &str, details: &HashMap<String, OwnedValue>) -> Identity {
    if kind == "unix-user" {
        if let Some(uid) = details
            .get("uid")
            .and_then(|value| u32::try_from(value).ok())
        {
            return Identity::UnixUser { uid };
        }
    }
    Identity::Other {
        kind: kind.to_owned(),
    }
}

/// The start time (field 22 of `/proc/<pid>/stat`, in clock ticks). The
/// command name can contain spaces and parentheses, so fields are counted
/// after the last `)`.
pub fn parse_start_time(stat: &str) -> Option<u64> {
    let after_comm = stat.get(stat.rfind(')')? + 1..)?;
    // After ')' the first field is the state (field 3); starttime is field 22.
    after_comm.split_whitespace().nth(22 - 3)?.parse().ok()
}

/// This process alone as a subject. The agent serves the login session; a
/// check of the agent against itself uses this.
pub fn process_subject() -> Result<Wire, PolkitError> {
    let stat = std::fs::read_to_string("/proc/self/stat").map_err(PolkitError::StartTime)?;
    let start_time = parse_start_time(&stat).ok_or_else(|| {
        PolkitError::StartTime(std::io::Error::other("unparsable /proc/self/stat"))
    })?;
    let mut details = HashMap::new();
    details.insert(
        "pid".to_owned(),
        OwnedValue::try_from(Value::from(std::process::id()))?,
    );
    details.insert(
        "start-time".to_owned(),
        OwnedValue::try_from(Value::from(start_time))?,
    );
    Ok(("unix-process".to_owned(), details))
}

/// The login session this process is in, as polkit's `unix-session` subject:
/// `named` (`XDG_SESSION_ID`) when set, else logind's answer for this process.
async fn session_subject(
    connection: &Connection,
    named: Option<String>,
) -> Result<Wire, PolkitError> {
    let id = match named.filter(|id| !id.is_empty()) {
        Some(id) => id,
        None => logind_session_id(connection)
            .await
            .map_err(PolkitError::NoSession)?,
    };
    let mut details = HashMap::new();
    details.insert(
        "session-id".to_owned(),
        OwnedValue::try_from(Value::from(id))?,
    );
    Ok(("unix-session".to_owned(), details))
}

async fn logind_session_id(connection: &Connection) -> zbus::Result<String> {
    const LOGIND: &str = "org.freedesktop.login1";
    let reply = connection
        .call_method(
            Some(LOGIND),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "GetSessionByPID",
            &(std::process::id(),),
        )
        .await?;
    let path: zbus::zvariant::OwnedObjectPath = reply.body().deserialize()?;
    zbus::Proxy::new(connection, LOGIND, path, "org.freedesktop.login1.Session")
        .await?
        .get_property("Id")
        .await
}

#[cfg(test)]
fn unix_user_wire(uid: u32) -> Result<Wire, PolkitError> {
    let mut details = HashMap::new();
    details.insert("uid".to_owned(), OwnedValue::try_from(Value::from(uid))?);
    Ok(("unix-user".to_owned(), details))
}

fn current_uid() -> u32 {
    // SAFETY: getuid(2) has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

struct ActiveRequest {
    request: Mutex<AuthRequest>,
    cancel: Arc<CancelToken>,
    /// Dropped by a cancel, which ends a wait for the UI. The prompt may be
    /// queued behind another dialog, so the UI cannot be relied on to answer.
    interrupt: Mutex<Option<oneshot::Sender<()>>>,
}

/// State shared by the D-Bus object and the request threads.
struct Shared {
    agent_uid: u32,
    sink: Arc<dyn PromptSink>,
    helper: Arc<dyn Helper>,
    active: Mutex<HashMap<String, Arc<ActiveRequest>>>,
}

/// How a request thread ended.
enum Ending {
    Authenticated,
    Dismissed,
    Failed(Failure),
}

/// polkit's BeginAuthentication: validate, record the request and start its
/// thread. The receiver gets the thread's ending.
fn begin(
    shared: &Arc<Shared>,
    action_id: String,
    message: String,
    cookie: String,
    identities: Vec<Wire>,
) -> Result<oneshot::Receiver<Ending>, Refusal> {
    let refuse = |error: PolkitError| Refusal::Failed(error.to_string());
    if lock(&shared.active).contains_key(&cookie) {
        return Err(refuse(PolkitError::DuplicateCookie(cookie)));
    }
    let offered: Vec<Identity> = identities
        .iter()
        .map(|(kind, details)| identity_from_wire(kind, details))
        .collect();
    let identity = choose_identity(&offered, shared.agent_uid)
        .cloned()
        .ok_or_else(|| refuse(PolkitError::NoIdentity))?;
    let uid = match &identity {
        Identity::UnixUser { uid } => *uid,
        Identity::Other { .. } => return Err(refuse(PolkitError::NoIdentity)),
    };
    let username = username_for_uid(uid).ok_or_else(|| refuse(PolkitError::UnknownUser(uid)))?;
    let mut request = AuthRequest::new(&cookie, &action_id, &message, identity);
    request
        .begin()
        .map_err(|error| Refusal::Failed(error.to_string()))?;
    let active = Arc::new(ActiveRequest {
        request: Mutex::new(request),
        cancel: Arc::default(),
        interrupt: Mutex::default(),
    });
    lock(&shared.active).insert(cookie.clone(), Arc::clone(&active));
    let worker = Arc::clone(shared);
    let (ended, ending) = oneshot::channel();
    let name = cookie.clone();
    std::thread::Builder::new()
        .name("polkit-request".into())
        .spawn(move || {
            let result = run(&worker, &active, &cookie, &username);
            lock(&worker.active).remove(&cookie);
            let _ = ended.send(result);
        })
        .map_err(|error| {
            lock(&shared.active).remove(&name);
            refuse(PolkitError::Thread(error))
        })?;
    Ok(ending)
}

/// polkit's CancelAuthentication: stop the request, kill its helper and close
/// its dialog. Unknown cookies are ignored (polkit may cancel late).
fn cancel(shared: &Shared, cookie: &str) {
    let Some(active) = lock(&shared.active).get(cookie).cloned() else {
        return;
    };
    let _ = lock(&active.request).cancel();
    active.cancel.cancel();
    lock(&active.interrupt).take();
    shared.sink.send(UiCommand::Cancel {
        cookie: cookie.to_owned(),
    });
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// One request thread: run the helper until the password is right, the user
/// gives up or it cannot go on, and say how that went.
fn run(shared: &Arc<Shared>, active: &Arc<ActiveRequest>, cookie: &str, username: &str) -> Ending {
    loop {
        // Read each field in its own statement: a guard taken inside one
        // struct literal lives until the literal is finished, and a second
        // lock of the same mutex in that literal would deadlock this thread.
        let action_id = lock(&active.request).action_id.clone();
        let message = lock(&active.request).message.clone();
        let mut conversation = UiConversation {
            shared,
            active,
            cookie,
            action_id,
            message,
            username,
        };
        let outcome =
            shared
                .helper
                .authenticate(username, cookie, &mut conversation, &active.cancel);
        let failure = match outcome {
            HelperOutcome::Authenticated => {
                let _ = lock(&active.request).verified();
                return Ending::Authenticated;
            }
            HelperOutcome::Cancelled => {
                let _ = lock(&active.request).cancel();
                return Ending::Dismissed;
            }
            HelperOutcome::WrongPassword => {
                if lock(&active.request).attempt() < ATTEMPTS
                    && lock(&active.request).retry().is_ok()
                {
                    continue;
                }
                Failure::WrongPassword
            }
            HelperOutcome::Failed(_) => Failure::Helper,
            HelperOutcome::Unavailable(_) => Failure::HelperUnavailable,
        };
        let _ = lock(&active.request).fail(failure, "fail");
        shared
            .sink
            .send(UiCommand::Error(failure.message().to_owned()));
        return Ending::Failed(failure);
    }
}

/// The helper's conversation: each PAM prompt becomes a UI prompt.
struct UiConversation<'a> {
    shared: &'a Arc<Shared>,
    active: &'a Arc<ActiveRequest>,
    cookie: &'a str,
    action_id: String,
    message: String,
    username: &'a str,
}

impl Conversation for UiConversation<'_> {
    fn secret(&mut self, _prompt: &str) -> Option<Zeroizing<String>> {
        let (interrupt, interrupted) = oneshot::channel();
        *lock(&self.active.interrupt) = Some(interrupt);
        // Looked at after the sender is in place: a cancel before this is seen
        // here, and a later one drops the sender.
        if self.active.cancel.is_cancelled() {
            return None;
        }
        let wrong_password = lock(&self.active.request).shows_wrong_password();
        let (reply, answer) = oneshot::channel();
        let sent = self.shared.sink.send(UiCommand::Prompt(PromptRequest {
            cookie: self.cookie.to_owned(),
            action_id: self.action_id.clone(),
            message: self.message.clone(),
            username: self.username.to_owned(),
            wrong_password,
            withdrawn: Arc::clone(&self.active.cancel),
            reply,
        }));
        if !sent {
            return None;
        }
        match block_on(select(answer, interrupted)) {
            Either::Left((Ok(PromptReply::Password(password)), _)) => {
                lock(&self.active.request).submit().ok()?;
                Some(password)
            }
            Either::Left((Ok(PromptReply::Cancel) | Err(_), _)) | Either::Right(_) => None,
        }
    }

    fn error(&mut self, text: &str) {
        self.shared.sink.send(UiCommand::Error(text.to_owned()));
    }

    fn info(&mut self, _text: &str) {}
}

/// The D-Bus object polkit calls.
pub struct AgentObject {
    shared: Arc<Shared>,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl AgentObject {
    async fn begin_authentication(
        &self,
        action_id: String,
        message: String,
        icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<Wire>,
    ) -> Result<(), Refusal> {
        // The icon and details are polkit's presentation hints; the dialog
        // uses the message and the action id.
        let _ = (icon_name, details);
        match begin(&self.shared, action_id, message, cookie, identities)?.await {
            Ok(Ending::Authenticated) => Ok(()),
            Ok(Ending::Dismissed) => Err(Refusal::Cancelled("dismissed".to_owned())),
            Ok(Ending::Failed(failure)) => Err(Refusal::Failed(failure.message().to_owned())),
            Err(_) => Err(Refusal::Failed("the request thread died".to_owned())),
        }
    }

    async fn cancel_authentication(&self, cookie: String) -> zbus::fdo::Result<()> {
        cancel(&self.shared, &cookie);
        Ok(())
    }
}

/// A running agent: served on `connection` and registered with the
/// Authority.
pub struct AgentService {
    connection: Connection,
    subject: Wire,
    object_path: String,
}

impl AgentService {
    /// Serve the agent object on `connection` and register it for this login
    /// session. `connection` is the system bus in production.
    pub async fn start(
        connection: Connection,
        sink: Arc<dyn PromptSink>,
        helper: Arc<dyn Helper>,
        object_path: &str,
    ) -> Result<Self, PolkitError> {
        let named = std::env::var("XDG_SESSION_ID").ok();
        let subject = session_subject(&connection, named).await?;
        Self::start_for(connection, sink, helper, object_path, subject).await
    }

    /// As [`Self::start`], for a subject of the caller's choosing.
    pub async fn start_for(
        connection: Connection,
        sink: Arc<dyn PromptSink>,
        helper: Arc<dyn Helper>,
        object_path: &str,
        subject: Wire,
    ) -> Result<Self, PolkitError> {
        let shared = Arc::new(Shared {
            agent_uid: current_uid(),
            sink,
            helper,
            active: Mutex::new(HashMap::new()),
        });
        connection
            .object_server()
            .at(object_path, AgentObject { shared })
            .await?;
        let locale = std::env::var("LANG").unwrap_or_else(|_| "C".to_owned());
        connection
            .call_method(
                Some(AUTHORITY_SERVICE),
                AUTHORITY_PATH,
                Some(AUTHORITY_INTERFACE),
                "RegisterAuthenticationAgent",
                &(&subject, locale.as_str(), object_path),
            )
            .await?;
        Ok(Self {
            connection,
            subject,
            object_path: object_path.to_owned(),
        })
    }

    /// Unregister and stop serving the object.
    pub async fn stop(self) -> Result<(), PolkitError> {
        self.connection
            .call_method(
                Some(AUTHORITY_SERVICE),
                AUTHORITY_PATH,
                Some(AUTHORITY_INTERFACE),
                "UnregisterAuthenticationAgent",
                &(&self.subject, self.object_path.as_str()),
            )
            .await?;
        self.connection
            .object_server()
            .remove::<AgentObject, _>(self.object_path.as_str())
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_time_is_field_22_even_when_the_command_has_parentheses() {
        let mut fields = vec!["S".to_owned()];
        fields.extend((1..=19).map(|n| {
            if n == 19 {
                "4242".to_owned()
            } else {
                n.to_string()
            }
        }));
        let stat = format!("123 (slopos (agent) x) {}", fields.join(" "));
        assert_eq!(parse_start_time(&stat), Some(4242));
        assert_eq!(parse_start_time("garbage"), None);
    }

    #[test]
    fn unix_user_identity_needs_a_uid() {
        let mut details = HashMap::new();
        details.insert(
            "uid".to_owned(),
            OwnedValue::try_from(Value::from(0u32)).unwrap(),
        );
        assert_eq!(
            identity_from_wire("unix-user", &details),
            Identity::UnixUser { uid: 0 }
        );
        assert_eq!(
            identity_from_wire("unix-user", &HashMap::new()),
            Identity::Other {
                kind: "unix-user".into()
            }
        );
        assert_eq!(
            identity_from_wire("unix-group", &details),
            Identity::Other {
                kind: "unix-group".into()
            }
        );
    }
}

#[cfg(test)]
mod bus_tests {
    //! The agent against a fake Authority on a private bus. No polkitd, no
    //! helper binary: the helper is a fake, and the test plays the Authority.

    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Command, Stdio},
        sync::mpsc as std_mpsc,
        time::Duration,
    };
    use zbus::connection::Builder;

    const WAIT: Duration = Duration::from_secs(10);

    struct BusDaemon(std::process::Child);

    impl Drop for BusDaemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn private_bus() -> (BusDaemon, String) {
        let mut daemon = BusDaemon(
            Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon is installed"),
        );
        let mut address = String::new();
        BufReader::new(daemon.0.stdout.as_mut().unwrap())
            .read_line(&mut address)
            .unwrap();
        (daemon, address.trim().to_owned())
    }

    /// Stands in for `org.freedesktop.PolicyKit1.Authority` and records what
    /// the agent sends it.
    struct FakeAuthority {
        registered: std_mpsc::Sender<(Wire, String)>,
        responses: std_mpsc::Sender<(u32, String, Wire)>,
    }

    #[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
    impl FakeAuthority {
        fn register_authentication_agent(
            &self,
            subject: Wire,
            locale: String,
            object_path: String,
        ) {
            let _ = locale;
            let _ = self.registered.send((subject, object_path));
        }

        fn unregister_authentication_agent(&self, subject: Wire, object_path: String) {
            let _ = (subject, object_path);
        }

        fn authentication_agent_response2(&self, uid: u32, cookie: String, identity: Wire) {
            let _ = self.responses.send((uid, cookie, identity));
        }
    }

    /// Accepts only "correct horse", like a real helper would for a known
    /// password.
    struct AcceptingHelper;

    impl Helper for AcceptingHelper {
        fn authenticate(
            &self,
            username: &str,
            cookie: &str,
            conversation: &mut dyn Conversation,
            cancel: &CancelToken,
        ) -> HelperOutcome {
            let _ = (username, cookie, cancel);
            match conversation.secret("Password:") {
                Some(password) if password.as_str() == "correct horse" => {
                    HelperOutcome::Authenticated
                }
                Some(_) => HelperOutcome::WrongPassword,
                None => HelperOutcome::Cancelled,
            }
        }
    }

    struct Harness {
        _bus: BusDaemon,
        authority: Connection,
        agent_name: String,
        registered: std_mpsc::Receiver<(Wire, String)>,
        responses: std_mpsc::Receiver<(u32, String, Wire)>,
        commands: std_mpsc::Receiver<UiCommand>,
        _service: AgentService,
    }

    impl Harness {
        async fn start() -> Self {
            let (bus, address) = private_bus();
            let (registered_tx, registered) = std_mpsc::channel();
            let (responses_tx, responses) = std_mpsc::channel();
            let authority = Builder::address(address.as_str())
                .unwrap()
                .name(AUTHORITY_SERVICE)
                .unwrap()
                .serve_at(
                    AUTHORITY_PATH,
                    FakeAuthority {
                        registered: registered_tx,
                        responses: responses_tx,
                    },
                )
                .unwrap()
                .build()
                .await
                .unwrap();
            let agent = Builder::address(address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            let agent_name = agent.unique_name().unwrap().to_string();
            let (sink_tx, commands) = std_mpsc::channel();
            let service = AgentService::start_for(
                agent,
                Arc::new(sink_tx),
                Arc::new(AcceptingHelper),
                AGENT_OBJECT_PATH,
                process_subject().unwrap(),
            )
            .await
            .expect("the agent registers with the fake Authority");
            Self {
                _bus: bus,
                authority,
                agent_name,
                registered,
                responses,
                commands,
                _service: service,
            }
        }

        /// polkit's BeginAuthentication, sent by the fake Authority to the
        /// agent. polkit takes the reply to mean the authentication is over,
        /// so the call runs on its own task and the test watches it.
        fn begin(&self, cookie: &str) -> tokio::task::JoinHandle<zbus::Result<()>> {
            let identities: Vec<Wire> = vec![
                ("unix-group".to_owned(), HashMap::new()),
                unix_user_wire(current_uid()).unwrap(),
            ];
            let authority = self.authority.clone();
            let agent = self.agent_name.clone();
            let cookie = cookie.to_owned();
            tokio::spawn(async move {
                authority
                    .call_method(
                        Some(agent.as_str()),
                        AGENT_OBJECT_PATH,
                        Some(AGENT_INTERFACE),
                        "BeginAuthentication",
                        &(
                            "org.example.install",
                            "Install software.",
                            "",
                            HashMap::<String, String>::new(),
                            cookie,
                            identities,
                        ),
                    )
                    .await
                    .map(drop)
            })
        }

        /// polkit's CancelAuthentication.
        async fn cancel(&self, cookie: &str) {
            self.authority
                .call_method(
                    Some(self.agent_name.as_str()),
                    AGENT_OBJECT_PATH,
                    Some(AGENT_INTERFACE),
                    "CancelAuthentication",
                    &(cookie,),
                )
                .await
                .unwrap();
        }

        fn next_command(&self) -> UiCommand {
            self.commands.recv_timeout(WAIT).expect("a UI command")
        }

        fn next_prompt(&self) -> PromptRequest {
            match self.next_command() {
                UiCommand::Prompt(request) => request,
                other => panic!("expected a prompt, got {other:?}"),
            }
        }
    }

    /// The D-Bus error a finished BeginAuthentication came back with.
    async fn refusal(call: tokio::task::JoinHandle<zbus::Result<()>>) -> String {
        match tokio::time::timeout(WAIT, call).await.unwrap().unwrap() {
            Err(zbus::Error::MethodError(name, _, _)) => name.to_string(),
            other => panic!("expected a D-Bus error, got {other:?}"),
        }
    }

    fn answer(request: PromptRequest, password: &str) {
        request
            .reply
            .send(PromptReply::Password(Zeroizing::new(password.to_owned())))
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registers_for_the_subject_at_its_path() {
        let harness = Harness::start().await;
        let (subject, path) = harness.registered.recv_timeout(WAIT).unwrap();
        assert_eq!(subject.0, "unix-process");
        assert_eq!(path, AGENT_OBJECT_PATH);
        assert_eq!(
            u32::try_from(&subject.1["pid"]).unwrap(),
            std::process::id()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_call_returns_only_once_the_password_is_checked() {
        let harness = Harness::start().await;
        let call = harness.begin("cookie-ok");
        let request = harness.next_prompt();
        assert_eq!(request.cookie, "cookie-ok");
        assert_eq!(request.action_id, "org.example.install");
        assert_eq!(request.message, "Install software.");
        assert!(!request.wrong_password);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!call.is_finished(), "polkit would take that as the answer");

        answer(request, "correct horse");
        tokio::time::timeout(WAIT, call)
            .await
            .unwrap()
            .unwrap()
            .expect("authenticated");
        // The helper, which runs as root, is what answers the Authority.
        assert!(harness
            .responses
            .recv_timeout(Duration::from_millis(300))
            .is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wrong_password_asks_again_in_the_same_call() {
        let harness = Harness::start().await;
        let call = harness.begin("cookie-retry");
        answer(harness.next_prompt(), "wrong");
        let again = harness.next_prompt();
        assert!(again.wrong_password);
        answer(again, "correct horse");
        tokio::time::timeout(WAIT, call)
            .await
            .unwrap()
            .unwrap()
            .expect("authenticated on the second try");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn three_wrong_passwords_fail_the_request_and_say_so() {
        let harness = Harness::start().await;
        let call = harness.begin("cookie-wrong");
        for _ in 0..3 {
            answer(harness.next_prompt(), "wrong");
        }
        assert_eq!(
            refusal(call).await,
            "org.freedesktop.PolicyKit1.Error.Failed"
        );
        match harness.next_command() {
            UiCommand::Error(message) => assert_eq!(message, "Wrong password"),
            other => panic!("expected an error dialog, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_the_dialog_is_reported_as_cancelled() {
        let harness = Harness::start().await;
        let call = harness.begin("cookie-user-cancel");
        let PromptRequest { reply, .. } = harness.next_prompt();
        reply.send(PromptReply::Cancel).unwrap();
        assert_eq!(
            refusal(call).await,
            "org.freedesktop.PolicyKit1.Error.Cancelled"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn polkit_cancelling_closes_the_prompt_and_ends_the_call() {
        let harness = Harness::start().await;
        let call = harness.begin("cookie-cancel");
        let request = harness.next_prompt();
        assert_eq!(request.cookie, "cookie-cancel");

        // The call is still open, and the cancel has to get through anyway.
        harness.cancel("cookie-cancel").await;
        assert!(request.withdrawn.is_cancelled());
        match harness.next_command() {
            UiCommand::Cancel { cookie } => assert_eq!(cookie, "cookie-cancel"),
            other => panic!("expected a cancel, got {other:?}"),
        }
        // The UI drops its reply when it closes the dialog.
        drop(request);
        assert_eq!(
            refusal(call).await,
            "org.freedesktop.PolicyKit1.Error.Cancelled"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn polkit_cancelling_ends_the_call_while_the_ui_still_holds_the_prompt() {
        let harness = Harness::start().await;
        let call = harness.begin("cookie-queued");
        // As when it is queued behind another dialog: nothing answers it and
        // nothing drops it.
        let request = harness.next_prompt();
        harness.cancel("cookie-queued").await;
        let ended = tokio::time::timeout(std::time::Duration::from_secs(10), refusal(call));
        assert_eq!(
            ended.await.expect("the call ends without the UI"),
            "org.freedesktop.PolicyKit1.Error.Cancelled"
        );
        drop(request);
    }

    /// Stands in for logind's manager and one session.
    struct FakeLogin;

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl FakeLogin {
        #[zbus(name = "GetSessionByPID")]
        fn get_session_by_pid(&self, pid: u32) -> zbus::zvariant::OwnedObjectPath {
            let _ = pid;
            zbus::zvariant::OwnedObjectPath::try_from("/org/freedesktop/login1/session/_37")
                .unwrap()
        }
    }

    struct FakeSession;

    #[zbus::interface(name = "org.freedesktop.login1.Session")]
    impl FakeSession {
        #[zbus(property)]
        fn id(&self) -> String {
            "7".to_owned()
        }
    }

    fn session_id(subject: &Wire) -> String {
        assert_eq!(subject.0, "unix-session");
        String::try_from(subject.1["session-id"].try_clone().unwrap()).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_agent_serves_the_login_session() {
        let (_bus, address) = private_bus();
        let _logind = Builder::address(address.as_str())
            .unwrap()
            .name("org.freedesktop.login1")
            .unwrap()
            .serve_at("/org/freedesktop/login1", FakeLogin)
            .unwrap()
            .serve_at("/org/freedesktop/login1/session/_37", FakeSession)
            .unwrap()
            .build()
            .await
            .unwrap();
        let connection = Builder::address(address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        // The session the environment names, and otherwise logind's answer.
        let named = session_subject(&connection, Some("c2".to_owned())).await;
        assert_eq!(session_id(&named.unwrap()), "c2");
        for unset in [None, Some(String::new())] {
            let asked = session_subject(&connection, unset).await;
            assert_eq!(session_id(&asked.unwrap()), "7");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_begin_with_no_usable_identity_is_refused_without_a_prompt() {
        let harness = Harness::start().await;
        harness.registered.recv_timeout(WAIT).unwrap();
        let identities: Vec<Wire> = vec![("unix-group".to_owned(), HashMap::new())];
        let result = harness
            .authority
            .call_method(
                Some(harness.agent_name.as_str()),
                AGENT_OBJECT_PATH,
                Some(AGENT_INTERFACE),
                "BeginAuthentication",
                &(
                    "org.example.install",
                    "Install software.",
                    "",
                    HashMap::<String, String>::new(),
                    "cookie-group",
                    identities,
                ),
            )
            .await;
        assert!(result.is_err());
        assert!(harness
            .commands
            .recv_timeout(Duration::from_millis(300))
            .is_err());
    }
}
