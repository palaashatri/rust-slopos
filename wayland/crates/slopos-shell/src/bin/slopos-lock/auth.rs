//! Password checks for the Wayland lock screen (issue #216).
//!
//! The check is PAM, service `slopos-lock`, the same as the X11 lock in
//! `crates/slopos-session/src/lock/auth.rs`. There is no environment variable
//! and no plaintext setting that can supply a password. Without
//! `/etc/pam.d/slopos-lock` the lock refuses to start.

use std::ffi::{CStr, CString};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use pam::{Client, Conversation, PamError, PamReturnCode};
use zeroize::Zeroizing;

/// The PAM service the lock uses; `/etc/pam.d/slopos-lock` must exist.
pub const PAM_SERVICE: &str = "slopos-lock";
/// The file that must exist before the lock covers the screen.
pub const PAM_SERVICE_FILE: &str = "/etc/pam.d/slopos-lock";
/// How long one PAM check may take before the lock gives up on it.
pub const PAM_TIMEOUT: Duration = Duration::from_secs(30);

/// Failed attempts before the lock waits between attempts.
pub const FAILURES_BEFORE_DELAY: u32 = 3;
/// The longest wait between attempts.
pub const MAX_DELAY: Duration = Duration::from_secs(30);

/// The result of one password check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Accepted,
    /// Wrong credentials, or an account that may not log in.
    Rejected,
    /// The check could not run. The screen stays locked and the attempt is
    /// not counted as a wrong password.
    Unavailable,
}

/// Refuse to start unless the password service is installed.
pub fn require_password_service(path: &Path) -> Result<(), String> {
    if password_service_installed(path) {
        Ok(())
    } else {
        Err(format!(
            "refusing to lock: {} is missing (PAM service {PAM_SERVICE})",
            path.display()
        ))
    }
}

/// Whether the password service file exists.
pub fn password_service_installed(path: &Path) -> bool {
    path.is_file()
}

/// Map a PAM result to a verdict.
///
/// `New_Authtok_Reqd` comes from the account check, which runs only after the
/// password was accepted. The person is already logged in, so it unlocks; the
/// change is asked for at the next login.
pub fn verdict_for_code(code: PamReturnCode) -> Verdict {
    match code {
        PamReturnCode::Success | PamReturnCode::New_Authtok_Reqd => Verdict::Accepted,
        PamReturnCode::Auth_Err
        | PamReturnCode::User_Unknown
        | PamReturnCode::MaxTries
        | PamReturnCode::Acct_Expired => Verdict::Rejected,
        _ => Verdict::Unavailable,
    }
}

/// The wait after the `failures`-th consecutive wrong password.
///
/// Nothing is delayed for the first two failures. Then the wait starts at one
/// second and doubles for each further failure, up to [`MAX_DELAY`]. It never
/// locks the account; the wait only paces attempts.
pub fn failure_delay(failures: u32) -> Option<Duration> {
    if failures < FAILURES_BEFORE_DELAY {
        return None;
    }
    let doublings = (failures - FAILURES_BEFORE_DELAY).min(16);
    Some(Duration::from_secs(1u64 << doublings).min(MAX_DELAY))
}

/// Counts wrong passwords and says how long the next attempt must wait.
#[derive(Debug, Default)]
pub struct Attempts {
    failures: u32,
    blocked_until: Option<Instant>,
}

impl Attempts {
    pub fn new() -> Self {
        Self::default()
    }

    /// How long a new attempt must still wait at `now`, if at all.
    pub fn blocked_for(&self, now: Instant) -> Option<Duration> {
        let until = self.blocked_until?;
        until
            .checked_duration_since(now)
            .filter(|left| !left.is_zero())
    }

    /// Record one finished check that happened at `now`.
    pub fn record(&mut self, verdict: Verdict, now: Instant) {
        match verdict {
            Verdict::Accepted => {
                self.failures = 0;
                self.blocked_until = None;
            }
            Verdict::Unavailable => {}
            Verdict::Rejected => {
                self.failures = self.failures.saturating_add(1);
                self.blocked_until = failure_delay(self.failures).map(|wait| now + wait);
            }
        }
    }
}

/// Answers PAM's prompts with the user name and the password.
pub struct LoginConversation {
    user: Zeroizing<String>,
    password: Zeroizing<String>,
}

impl LoginConversation {
    pub fn new(user: &str, password: &str) -> Self {
        Self {
            user: Zeroizing::new(user.to_owned()),
            password: Zeroizing::new(password.to_owned()),
        }
    }
}

impl Conversation for LoginConversation {
    fn prompt_echo(&mut self, _msg: &CStr) -> Result<CString, ()> {
        CString::new(self.user.as_str()).map_err(|_| ())
    }

    fn prompt_blind(&mut self, _msg: &CStr) -> Result<CString, ()> {
        CString::new(self.password.as_str()).map_err(|_| ())
    }

    fn info(&mut self, msg: &CStr) {
        log::info!("pam: {}", msg.to_string_lossy());
    }

    fn error(&mut self, msg: &CStr) {
        log::warn!("pam: {}", msg.to_string_lossy());
    }
}

/// One password check: a user and a password in, a verdict out.
pub type Authenticator = dyn Fn(&str, &str) -> Verdict + Send + Sync;

/// The PAM check with a deadline, so a stuck stack cannot hang the lock.
pub struct PamCheck {
    authenticate: Arc<Authenticator>,
    timeout: Duration,
}

impl PamCheck {
    pub fn new() -> Self {
        Self::with_authenticator(Arc::new(authenticate_once), PAM_TIMEOUT)
    }

    pub fn with_authenticator(authenticate: Arc<Authenticator>, timeout: Duration) -> Self {
        Self {
            authenticate,
            timeout,
        }
    }

    /// Run the check on a helper thread and wait at most `timeout` for it. On
    /// timeout the helper is left to finish (libpam cannot be interrupted) and
    /// its late answer is discarded.
    /// Start the check and return at once. `deliver` runs on a helper thread
    /// with the verdict, or `Unavailable` at the deadline, so the event loop
    /// never waits for PAM (#233). The password is copied into zeroed memory
    /// for the helper.
    pub fn check_in_background(
        &self,
        user: &str,
        password: &str,
        deliver: impl FnOnce(Verdict) + Send + 'static,
    ) {
        let user = user.to_owned();
        let password = Zeroizing::new(password.to_owned());
        let authenticate = Arc::clone(&self.authenticate);
        let timeout = self.timeout;
        // Keep the callback where a failed spawn can still reach it.
        let slot: Arc<Mutex<Option<Callback>>> = Arc::new(Mutex::new(Some(Box::new(deliver))));
        let for_thread = Arc::clone(&slot);
        let spawned = thread::Builder::new()
            .name("slopos-pam".to_owned())
            .spawn(move || {
                let verdict = verdict_within(authenticate, user, password, timeout);
                if let Some(deliver) = take_callback(&for_thread) {
                    deliver(verdict);
                }
            });
        if let Err(error) = spawned {
            log::error!("cannot start the PAM check: {error}");
            if let Some(deliver) = take_callback(&slot) {
                deliver(Verdict::Unavailable);
            }
        }
    }

    /// Run the check and wait for its verdict.
    #[cfg(test)]
    pub fn check(&mut self, user: &str, password: &str) -> Verdict {
        let (sender, received) = mpsc::channel();
        self.check_in_background(user, password, move |verdict| {
            let _ = sender.send(verdict);
        });
        received.recv().unwrap_or(Verdict::Unavailable)
    }
}

fn take_callback(slot: &Mutex<Option<Callback>>) -> Option<Callback> {
    slot.lock().ok().and_then(|mut guard| guard.take())
}

/// Run one authentication and wait at most `timeout` for it. On timeout the
/// inner thread is left to finish (libpam cannot be interrupted) and its late
/// answer is dropped. A panic inside it is `Unavailable`.
fn verdict_within(
    authenticate: Arc<Authenticator>,
    user: String,
    password: Zeroizing<String>,
    timeout: Duration,
) -> Verdict {
    let (answer, received) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("slopos-pam-check".to_owned())
        .spawn(move || {
            let verdict = authenticate(user.as_str(), password.as_str());
            let _ = answer.send(verdict);
        });
    if let Err(error) = spawned {
        log::error!("cannot start the PAM check: {error}");
        return Verdict::Unavailable;
    }
    match received.recv_timeout(timeout) {
        Ok(verdict) => verdict,
        Err(RecvTimeoutError::Timeout) => {
            log::error!("PAM did not answer within {timeout:?}; the screen stays locked");
            Verdict::Unavailable
        }
        // The helper ended without answering (it panicked): no verdict.
        Err(RecvTimeoutError::Disconnected) => Verdict::Unavailable,
    }
}

/// The place a verdict is delivered to.
type Callback = Box<dyn FnOnce(Verdict) + Send>;

/// One PAM check on the calling thread: authenticate, then the account check.
fn authenticate_once(user: &str, password: &str) -> Verdict {
    let mut client =
        match Client::with_conversation(PAM_SERVICE, LoginConversation::new(user, password)) {
            Ok(client) => client,
            Err(PamError(code)) => {
                log::warn!("PAM check did not start (code {code:?})");
                return Verdict::Unavailable;
            }
        };
    match client.authenticate() {
        Ok(()) => Verdict::Accepted,
        Err(PamError(code)) => {
            let verdict = verdict_for_code(code);
            if verdict == Verdict::Unavailable {
                log::warn!("PAM check did not complete (code {code:?})");
            }
            verdict
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn temp_file(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("slopos-lock-{label}-{}", std::process::id()))
    }

    #[test]
    fn a_missing_password_service_file_refuses_to_start() {
        let missing = temp_file("no-such-service");
        let _ = std::fs::remove_file(&missing);
        let error = require_password_service(&missing).unwrap_err();
        assert!(error.contains(&missing.display().to_string()), "{error}");
        assert!(!password_service_installed(&missing));
    }

    #[test]
    fn a_present_password_service_file_lets_the_lock_start() {
        let file = temp_file("service");
        std::fs::write(&file, "auth required pam_deny.so\n").unwrap();
        let result = require_password_service(&file);
        std::fs::remove_file(&file).unwrap();
        assert!(result.is_ok());
    }

    #[test]
    fn the_password_service_file_is_the_one_pam_uses() {
        assert_eq!(PAM_SERVICE_FILE, format!("/etc/pam.d/{PAM_SERVICE}"));
    }

    #[test]
    fn pam_codes_map_to_verdicts() {
        assert_eq!(verdict_for_code(PamReturnCode::Success), Verdict::Accepted);
        // Only the account check says this, after the password was accepted.
        assert_eq!(
            verdict_for_code(PamReturnCode::New_Authtok_Reqd),
            Verdict::Accepted
        );
        assert_eq!(verdict_for_code(PamReturnCode::Auth_Err), Verdict::Rejected);
        assert_eq!(
            verdict_for_code(PamReturnCode::User_Unknown),
            Verdict::Rejected
        );
        assert_eq!(verdict_for_code(PamReturnCode::MaxTries), Verdict::Rejected);
        assert_eq!(
            verdict_for_code(PamReturnCode::Acct_Expired),
            Verdict::Rejected
        );
        assert_eq!(
            verdict_for_code(PamReturnCode::Service_Err),
            Verdict::Unavailable
        );
        assert_eq!(verdict_for_code(PamReturnCode::Abort), Verdict::Unavailable);
    }

    #[test]
    fn wrong_passwords_wait_only_after_the_third_failure_and_then_double_up_to_the_cap() {
        assert_eq!(failure_delay(1), None);
        assert_eq!(failure_delay(2), None);
        assert_eq!(failure_delay(3), Some(Duration::from_secs(1)));
        assert_eq!(failure_delay(4), Some(Duration::from_secs(2)));
        assert_eq!(failure_delay(5), Some(Duration::from_secs(4)));
        assert_eq!(failure_delay(50), Some(MAX_DELAY));
    }

    #[test]
    fn three_wrong_passwords_block_the_next_attempt_for_a_second() {
        let start = Instant::now();
        let mut attempts = Attempts::new();
        attempts.record(Verdict::Rejected, start);
        attempts.record(Verdict::Rejected, start);
        assert_eq!(attempts.blocked_for(start), None);
        attempts.record(Verdict::Rejected, start);
        assert_eq!(attempts.blocked_for(start), Some(Duration::from_secs(1)));
        assert_eq!(
            attempts.blocked_for(start + Duration::from_secs(1)),
            None,
            "the wait is over after one second"
        );
    }

    #[test]
    fn an_unavailable_check_is_not_counted_and_an_accepted_one_resets_the_count() {
        let start = Instant::now();
        let mut attempts = Attempts::new();
        attempts.record(Verdict::Rejected, start);
        attempts.record(Verdict::Rejected, start);
        attempts.record(Verdict::Unavailable, start);
        assert_eq!(attempts.blocked_for(start), None);
        attempts.record(Verdict::Rejected, start);
        attempts.record(Verdict::Accepted, start);
        attempts.record(Verdict::Rejected, start);
        attempts.record(Verdict::Rejected, start);
        assert_eq!(attempts.blocked_for(start), None);
    }

    #[test]
    fn the_check_gets_the_user_and_the_password_and_returns_the_verdict() {
        let fake: Arc<Authenticator> = Arc::new(|user: &str, password: &str| {
            if user == "alice" && password == "open sesame" {
                Verdict::Accepted
            } else {
                Verdict::Rejected
            }
        });
        let mut check = PamCheck::with_authenticator(fake, PAM_TIMEOUT);
        assert_eq!(check.check("alice", "open sesame"), Verdict::Accepted);
        assert_eq!(check.check("alice", "nope"), Verdict::Rejected);
        assert_eq!(check.check("bob", "open sesame"), Verdict::Rejected);
    }

    #[test]
    fn a_check_that_never_answers_is_unavailable_at_the_deadline() {
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let fake: Arc<Authenticator> = Arc::new(move |_: &str, _: &str| {
            let _ = gate.lock().unwrap().recv();
            Verdict::Accepted
        });
        let mut check = PamCheck::with_authenticator(fake, Duration::from_millis(50));
        let verdict = check.check("alice", "anything");
        let _ = release.send(());
        assert_eq!(verdict, Verdict::Unavailable);
    }

    #[test]
    fn a_check_in_the_background_returns_at_once_and_reports_the_verdict() {
        let fake: Arc<Authenticator> = Arc::new(|_: &str, _: &str| {
            thread::sleep(Duration::from_millis(300));
            Verdict::Accepted
        });
        let check = PamCheck::with_authenticator(fake, PAM_TIMEOUT);
        let (sender, received) = mpsc::channel();
        let started = Instant::now();
        check.check_in_background("alice", "pw", move |verdict| {
            let _ = sender.send(verdict);
        });
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "the caller waited for PAM"
        );
        let verdict = received
            .recv_timeout(Duration::from_secs(5))
            .expect("verdict delivered");
        assert_eq!(verdict, Verdict::Accepted);
    }

    #[test]
    fn a_helper_that_panics_is_unavailable_not_accepted() {
        let fake: Arc<Authenticator> = Arc::new(|_: &str, _: &str| -> Verdict {
            panic!("the stack broke");
        });
        let mut check = PamCheck::with_authenticator(fake, PAM_TIMEOUT);
        assert_eq!(check.check("alice", "pw"), Verdict::Unavailable);
    }

    #[test]
    fn a_real_pam_check_for_a_missing_user_is_never_accepted() {
        let started = Instant::now();
        let verdict = PamCheck::new().check("slopos-no-such-user", "not the password");
        assert_ne!(verdict, Verdict::Accepted);
        assert!(started.elapsed() < PAM_TIMEOUT);
    }

    #[test]
    fn the_conversation_answers_the_blind_prompt_with_the_password() {
        let mut conversation = LoginConversation::new("alice", "s3cret");
        let prompt = c"Password: ";
        assert_eq!(
            conversation.prompt_blind(prompt).unwrap().as_bytes(),
            b"s3cret"
        );
        assert_eq!(
            conversation.prompt_echo(prompt).unwrap().as_bytes(),
            b"alice"
        );
    }

    #[test]
    fn a_password_with_a_nul_byte_is_refused_not_truncated() {
        let mut conversation = LoginConversation::new("alice", "bad\0cut");
        assert!(conversation.prompt_blind(c"Password: ").is_err());
    }
}
