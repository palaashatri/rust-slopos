//! `slopos-lock --watch`: the long-running part of the lock. It starts the
//! locker when the user has been idle for the timeout, when logind asks for a
//! lock, or before the system sleeps.
//!
//! Nothing polls. The loop blocks on one channel with a deadline: the next
//! idle check, the end of a quiet period, or a message from a signal thread,
//! a locker's exit or a locker's readiness.

use std::collections::VecDeque;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::dpms::ConnectionExt as _;
use x11rb::protocol::screensaver::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use super::idle::{next_idle_action, IdleAction};
use super::inhibit;
use super::logind::{self, EventSink, LogindEvent};

/// How long a locker has to show its window before sleep goes ahead.
pub const READY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait before trying to start a locker again after a failure.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(10);
/// How often to re-read the idle time when the X server could not say.
const IDLE_UNKNOWN_RECHECK: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct WatchOptions {
    /// Idle time before the automatic lock; `None` turns it off.
    pub idle_timeout: Option<Duration>,
    /// The locker to start (`slopos-lock`).
    pub locker: PathBuf,
}

/// Something the watcher loop reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    Logind(LogindEvent),
    /// The locker process ended. `clean` is a normal exit (an unlock);
    /// `lived` is how long it ran.
    LockerExited {
        clean: bool,
        lived: Duration,
    },
    /// The locker shows its window, or it ended, or it did not answer in time.
    LockerReady,
    /// Something took or let go of a hold on the idle lock: see
    /// [`inhibit::Holds`].
    HoldsChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Lock,
    Nothing,
}

/// What a logind signal asks for, given whether a locker already runs.
pub fn decide(event: LogindEvent, locker_running: bool) -> Decision {
    match event {
        LogindEvent::Lock | LogindEvent::PrepareForSleep(true) if !locker_running => Decision::Lock,
        _ => Decision::Nothing,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inhibitor {
    /// Hold a sleep delay (taking one if none is held).
    Take,
    Release,
    Keep,
}

/// What a message means for the delay inhibitor. It must be held whenever the
/// screen is uncovered, so that suspend waits for the next lock.
pub fn inhibitor_after(message: Message, locker_running: bool) -> Inhibitor {
    match message {
        Message::Logind(LogindEvent::PrepareForSleep(false)) | Message::LockerExited { .. } => {
            Inhibitor::Take
        }
        // The screen is covered: suspend may go ahead. A "ready" that arrives
        // after the locker already ended covers nothing.
        Message::LockerReady if locker_running => Inhibitor::Release,
        _ => Inhibitor::Keep,
    }
}

/// The time since the last user input, from the X screensaver extension.
pub struct IdleSource {
    conn: RustConnection,
    root: u32,
}

impl IdleSource {
    pub fn connect() -> Result<Self, String> {
        let (conn, screen_number) =
            x11rb::connect(None).map_err(|error| format!("no X server: {error}"))?;
        let root = conn.setup().roots[screen_number].root;
        conn.screensaver_query_version(1, 1)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| format!("screensaver extension: {error}"))?;
        Ok(Self { conn, root })
    }

    pub fn idle_for(&self) -> Result<Duration, String> {
        let reply = screensaver::query_info(&self.conn, self.root)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        Ok(Duration::from_millis(u64::from(reply.ms_since_user_input)))
    }
}

/// Where the idle time comes from.
pub trait IdleClock {
    fn idle_for(&self) -> Result<Duration, String>;
}

impl IdleClock for IdleSource {
    fn idle_for(&self) -> Result<Duration, String> {
        IdleSource::idle_for(self)
    }
}

/// The display's own power saving (DPMS), which would blank a video that
/// holds off the lock.
pub trait DisplayPower {
    fn sleeps(&self) -> Result<bool, String>;
    fn set_sleeps(&self, on: bool) -> Result<(), String>;
}

/// Turns display sleep off while something holds off the lock, and back on
/// only if this turned it off.
///
/// Display sleep belongs to the X server, not to this process, so turning it
/// off outlives a watcher that is terminated or crashes. The obligation to
/// turn it back on is therefore written to `record` before the display is
/// changed, and removed only once it is on again. A watcher that dies leaves
/// the record behind, and its successor settles it in [`KeepAwake::recover`].
#[derive(Debug)]
pub struct KeepAwake {
    record: PathBuf,
}

impl KeepAwake {
    pub fn new(record: PathBuf) -> Self {
        Self { record }
    }

    /// Turn back on what an earlier watcher turned off and did not restore.
    pub fn recover(&self, display: &dyn DisplayPower) {
        if self.record.exists() {
            log::warn!("restoring display sleep that an earlier watcher turned off");
            self.restore(display);
        }
    }

    pub fn set(&self, awake: bool, display: &dyn DisplayPower) {
        if awake {
            self.hold(display);
        } else if self.record.exists() {
            self.restore(display);
        }
    }

    fn hold(&self, display: &dyn DisplayPower) {
        if self.record.exists() {
            // Already owed. If the display still sleeps, an earlier disable
            // did not reach the server, so it is sent again.
            match display.sleeps() {
                Ok(true) => {
                    if let Err(error) = display.set_sleeps(false) {
                        log::warn!("cannot turn display sleep off: {error}");
                    }
                }
                Ok(false) => {}
                Err(error) => log::warn!("cannot read display sleep: {error}"),
            }
            return;
        }
        match display.sleeps() {
            Ok(true) => {}
            // Already off, or not known to be on: not this watcher's to change.
            Ok(false) => return,
            Err(error) => {
                log::warn!("cannot read display sleep: {error}");
                return;
            }
        }
        // ~/.cache may not be there yet.
        if let Some(parent) = self.record.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // The record comes first: a crash after the change must leave it.
        // A new file only: a link planted under the name is not followed.
        if let Err(error) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.record)
        {
            log::warn!("cannot record display sleep for recovery: {error}");
            return;
        }
        // A failed change may still have reached the server before the
        // connection broke, so the record stays: the restore is owed either
        // way. A later hold sends the change again if the display still reads
        // as sleeping; a restore that finds it already on does no harm.
        if let Err(error) = display.set_sleeps(false) {
            log::warn!("cannot turn display sleep off, will retry on the next hold: {error}");
        }
    }

    /// Turn display sleep back on. The obligation stays until that succeeds,
    /// and the next change of the hold tries again.
    fn restore(&self, display: &dyn DisplayPower) {
        match display.set_sleeps(true) {
            Ok(()) => {
                let _ = fs::remove_file(&self.record);
            }
            Err(error) => log::warn!("cannot turn display sleep back on, will retry: {error}"),
        }
    }
}

/// Where the obligation to restore display sleep is recorded: the session's
/// runtime directory, which belongs to the login and goes with it, or else
/// under the user's home. One record
/// per X display, because sessions on different displays of one user share
/// that directory and must not restore each other's display.
pub fn display_sleep_record() -> PathBuf {
    let path = |name| std::env::var_os(name).map(PathBuf::from);
    let dir = record_dir(path("XDG_RUNTIME_DIR"), path("HOME"));
    // SAFETY: getuid(2) takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    let display = std::env::var("DISPLAY").unwrap_or_default();
    display_sleep_record_in(&dir, uid, &display)
}

/// The directory for the record: `runtime`, or else a directory under `home`.
/// Never a shared one, where another account could plant a record.
fn record_dir(runtime: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    runtime
        .or_else(|| home.map(|home| home.join(".cache")))
        // Nowhere private: nothing can be recorded, so display sleep is left
        // alone.
        .unwrap_or_else(|| PathBuf::from("/nonexistent"))
}

/// The record file for `display` of user `uid`, inside `dir`.
pub fn display_sleep_record_in(dir: &Path, uid: u32, display: &str) -> PathBuf {
    dir.join(format!(
        "slopos-display-sleep-{uid}-{}",
        display_key(display)
    ))
}

/// A file-name-safe name for an X display's server. The screen number is
/// dropped, and the local transport (`unix:N`) counts as the local host, so
/// `:0`, `:0.0` and `unix:0` name the same server. Every other character is
/// replaced, so no display name can reach another directory.
pub fn display_key(display: &str) -> String {
    if display.is_empty() {
        return "unset".into();
    }
    let rest = display
        .strip_prefix("unix")
        .filter(|rest| rest.starts_with(':'))
        .unwrap_or(display);
    let (host, number) = rest.rsplit_once(':').unwrap_or(("", rest));
    let number = number.split('.').next().unwrap_or("");
    // Anything but a letter, digit or '-' is written as its code, so two
    // different names cannot fold into one.
    let safe = |text: &str| -> String {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c.to_string()
                } else {
                    format!("_{:x}_", u32::from(c))
                }
            })
            .collect()
    };
    // A named host is marked as one, so no host name can stand for the local
    // display.
    let key = if host.is_empty() {
        format!("local-{}", safe(number))
    } else {
        format!("host-{}-{}", safe(host), safe(number))
    };
    bounded(key)
}

/// Keep a key within a file name's room. One cut short ends in a hash of the
/// whole, so that the display number at its end still counts. The key is ASCII.
fn bounded(key: String) -> String {
    if key.len() <= 128 {
        return key;
    }
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{}-{hash:016x}", &key[..111])
}

/// Settle what a watcher that died left behind, but only as the watcher that
/// owns the screen saver name. Without it, the record may be that of a running
/// watcher whose hold is still on.
fn settle_left_over(owns_name: bool, keep_awake: &KeepAwake, display: &dyn DisplayPower) {
    if owns_name {
        keep_awake.recover(display);
    }
}

/// Apply the watcher's hold to the display until the channel closes.
/// Where the watcher says whether the display is to be kept awake. Only the
/// latest value waits, so that an X server which stops answering the
/// display-power thread cannot grow a queue in the watcher.
struct Wakefulness {
    latest: Arc<AtomicBool>,
    wake: SyncSender<()>,
}

impl Wakefulness {
    fn send(&self, awake: bool) {
        self.latest.store(awake, Ordering::SeqCst);
        // A wake already waiting reads this value too.
        let _ = self.wake.try_send(());
    }
}

fn latest_value() -> (Wakefulness, impl Iterator<Item = bool>) {
    let latest = Arc::new(AtomicBool::new(false));
    let (wake, woken) = mpsc::sync_channel(1);
    let sender = Wakefulness {
        latest: Arc::clone(&latest),
        wake,
    };
    let changes = woken
        .into_iter()
        .map(move |()| latest.load(Ordering::SeqCst));
    (sender, changes)
}

fn serve_display_power(
    owns_name: bool,
    keep_awake: &KeepAwake,
    display: &dyn DisplayPower,
    changes: impl IntoIterator<Item = bool>,
) {
    settle_left_over(owns_name, keep_awake, display);
    for awake in changes {
        // Without the screen saver name there are no holds of this watcher's
        // own, and the record may belong to the watcher that has it.
        if owns_name {
            keep_awake.set(awake, display);
        }
    }
}

/// Serve the screen saver name and apply its holds to the display, both on a
/// thread of their own. Setting up the name talks to the session bus and each
/// display change to the X server, either of which can be slow, and the watcher
/// loop must stay free to start the locker when logind asks for it. The
/// returned sender takes whether something holds the lock off.
fn spawn_idle_hold(
    serve: impl FnOnce() -> zbus::Result<inhibit::Service> + Send + 'static,
    record: PathBuf,
) -> Wakefulness {
    let (sender, receiver) = latest_value();
    let spawned = thread::Builder::new()
        .name("display-power".into())
        .spawn(move || {
            // Served for as long as this thread runs.
            let screen_saver = serve()
                .map_err(|error| log::warn!("videos cannot hold off the idle lock: {error}"))
                .ok();
            // A server without DPMS answers with an error on each change,
            // which is logged and otherwise harmless.
            match XDisplayPower::connect() {
                Ok(display) => serve_display_power(
                    screen_saver.is_some(),
                    &KeepAwake::new(record),
                    &display,
                    receiver,
                ),
                Err(error) => {
                    log::warn!("display sleep is not changed: {error}");
                    receiver.for_each(drop);
                }
            }
        });
    if let Err(error) = spawned {
        log::warn!("videos cannot hold off the idle lock: {error}");
    }
    sender
}

/// DPMS on the X server this process talks to.
pub struct XDisplayPower(RustConnection);

impl XDisplayPower {
    pub fn connect() -> Result<Self, String> {
        let (conn, _) = x11rb::connect(None).map_err(|error| error.to_string())?;
        Ok(Self(conn))
    }
}

impl DisplayPower for XDisplayPower {
    fn sleeps(&self) -> Result<bool, String> {
        let reply = self
            .0
            .dpms_info()
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        Ok(reply.state)
    }

    fn set_sleeps(&self, on: bool) -> Result<(), String> {
        let sent = if on {
            self.0.dpms_enable()
        } else {
            self.0.dpms_disable()
        };
        sent.map_err(|error| error.to_string())?
            .check()
            .map_err(|error| error.to_string())
    }
}

/// Run until the channel machinery fails. Returns an error only when the
/// watcher cannot run at all.
pub fn run(options: WatchOptions) -> Result<(), String> {
    let (sender, receiver) = mpsc::channel::<Message>();
    let bus = match zbus::blocking::Connection::system() {
        Ok(bus) => Some(bus),
        Err(error) => {
            log::warn!("no system bus; logind requests are not watched: {error}");
            None
        }
    };
    let mut inhibitor = None;
    if let Some(bus) = &bus {
        subscribe(bus, &sender);
        inhibitor = take_inhibitor(bus);
    }
    let idle = match (options.idle_timeout, IdleSource::connect()) {
        (None, _) => None,
        (Some(_), Ok(source)) => Some(source),
        (Some(_), Err(error)) => {
            log::warn!("automatic lock disabled: {error}");
            None
        }
    };
    let mut watcher = Watcher {
        locker: options.locker,
        idle_timeout: options.idle_timeout,
        locker_running: false,
        must_lock: false,
        inhibited: false,
        quiet_until: None,
        sender: sender.clone(),
    };
    // Players and browsers hold the idle lock off through this. It is left to
    // another screen saver that already owns the name.
    let holds = Arc::<inhibit::Holds>::default();
    let reports = Arc::clone(&holds);
    let display_power = spawn_idle_hold(
        move || inhibit::serve(None, sender, reports),
        display_sleep_record(),
    );
    let mut inbox = Inbox::new(receiver);
    loop {
        let wait = if watcher.locker_running {
            None
        } else {
            watcher.idle_wait(
                idle.as_ref().map(|source| source as &dyn IdleClock),
                &mut inbox,
            )
        };
        let message = inbox.next(wait)?;
        let Some(message) = message else {
            continue;
        };
        match inhibitor_after(message, watcher.locker_running) {
            Inhibitor::Take if inhibitor.is_none() => {
                inhibitor = bus.as_ref().and_then(take_inhibitor);
            }
            Inhibitor::Release => inhibitor = None,
            Inhibitor::Take | Inhibitor::Keep => {}
        }
        match message {
            Message::Logind(event) => {
                if decide(event, watcher.locker_running) == Decision::Lock {
                    log::info!("locking the screen for {event:?}");
                    watcher.start_locker();
                }
            }
            Message::LockerExited { clean, lived } => watcher.locker_ended(clean, lived),
            Message::LockerReady => {}
            Message::HoldsChanged => {
                let report = holds.take();
                watcher.hear(report);
                display_power.send(report.held);
            }
        }
    }
}

/// The watcher loop's messages. Messages read ahead while the idle decision
/// was made wait here, in arrival order, ahead of the channel.
struct Inbox {
    receiver: Receiver<Message>,
    read_ahead: VecDeque<Message>,
    /// How many hold reports stand at the front of `read_ahead`.
    leading: usize,
}

impl Inbox {
    fn new(receiver: Receiver<Message>) -> Self {
        Self {
            receiver,
            read_ahead: VecDeque::new(),
            leading: 0,
        }
    }

    /// The next message, waiting at most `wait` (for ever when `None`). Messages
    /// read ahead come first, except that a logind event, and the locker
    /// showing, go before hold reports: session bus callers must not delay the
    /// lock before sleep.
    /// `Err` when the channel is closed.
    fn next(&mut self, wait: Option<Duration>) -> Result<Option<Message>, String> {
        self.read_waiting();
        let first = match self.read_ahead.get(self.leading) {
            Some(Message::Logind(_) | Message::LockerReady) => self.leading,
            _ => 0,
        };
        if let Some(message) = self.take(first) {
            return Ok(Some(message));
        }
        match wait {
            None => Ok(self.receiver.recv().ok()),
            Some(wait) => match self.receiver.recv_timeout(wait) {
                Ok(message) => Ok(Some(message)),
                Err(RecvTimeoutError::Timeout) => Ok(None),
                Err(RecvTimeoutError::Disconnected) => Err("watcher channel closed".into()),
            },
        }
    }

    /// Reads what has already arrived, without waiting.
    fn read_waiting(&mut self) {
        while let Ok(message) = self.receiver.try_recv() {
            self.read_ahead.push_back(message);
        }
        self.count_leading();
    }

    fn take(&mut self, at: usize) -> Option<Message> {
        let message = self.read_ahead.remove(at)?;
        if at < self.leading {
            self.leading -= 1;
        }
        self.count_leading();
        Some(message)
    }

    /// Counts on from where it got to, so a long backlog is read once.
    fn count_leading(&mut self) {
        while matches!(
            self.read_ahead.get(self.leading),
            Some(Message::HoldsChanged)
        ) {
            self.leading += 1;
        }
    }

    /// Reads what has already arrived, without waiting. Says whether a hold or
    /// release is among the messages not yet handled.
    fn hold_pending(&mut self) -> bool {
        self.read_waiting();
        self.read_ahead
            .iter()
            .any(|message| matches!(message, Message::HoldsChanged))
    }
}

struct Watcher {
    locker: PathBuf,
    idle_timeout: Option<Duration>,
    locker_running: bool,
    /// The session is covered by a lock that has not been unlocked, but no
    /// locker runs: the last one died. Set until a clean unlock.
    must_lock: bool,
    /// Something is holding off the idle lock.
    inhibited: bool,
    /// No idle lock before this time (after an unlock or a failed start).
    quiet_until: Option<Instant>,
    sender: Sender<Message>,
}

impl Watcher {
    /// The locker ended. A clean end is an unlock. Any other end would leave
    /// the session uncovered, so the lock comes back: at once when the locker
    /// ran for a while, otherwise after a pause, so that a locker which dies
    /// on start is not respawned in a tight loop.
    fn locker_ended(&mut self, clean: bool, lived: Duration) {
        self.locker_running = false;
        if clean {
            self.must_lock = false;
            // An unlock without input (loginctl unlock-session) must not lock
            // again at once: the idle time is still past the timeout.
            self.quiet_until = self.idle_timeout.map(|t| Instant::now() + t);
            return;
        }
        log::error!("the screen locker ended without an unlock; locking again");
        self.must_lock = true;
        if lived >= READY_TIMEOUT {
            self.quiet_until = None;
            self.start_locker();
        } else {
            self.quiet_until = Some(Instant::now() + RETRY_AFTER_FAILURE);
        }
    }

    /// Apply a report, which may stand for several changes.
    fn hear(&mut self, report: inhibit::Report) {
        if report.released {
            self.inhibited = true;
            self.set_inhibited(false);
        }
        self.set_inhibited(report.held);
    }

    /// The idle lock is held off, or no longer. Someone who was watching was
    /// not typing, so the timeout starts again when the last holder lets go.
    fn set_inhibited(&mut self, inhibited: bool) {
        if self.inhibited && !inhibited && !self.must_lock {
            self.quiet_until = self.idle_timeout.map(|t| Instant::now() + t);
        }
        self.inhibited = inhibited;
    }

    /// How long the loop may block before it must look at the idle time
    /// again; `None` when the idle lock is off.
    fn idle_wait(&mut self, idle: Option<&dyn IdleClock>, inbox: &mut Inbox) -> Option<Duration> {
        let now = Instant::now();
        if let Some(until) = self.quiet_until {
            if now < until {
                return Some(until - now);
            }
            self.quiet_until = None;
        }
        if self.must_lock {
            // Do not wait for input: the session must not stay open.
            self.start_locker();
            return if self.locker_running {
                None
            } else {
                Some(RETRY_AFTER_FAILURE)
            };
        }
        if self.inhibited {
            return None;
        }
        let (Some(source), Some(timeout)) = (idle, self.idle_timeout) else {
            return None;
        };
        match source.idle_for() {
            Ok(idle_for) => match next_idle_action(idle_for, timeout) {
                IdleAction::Lock => {
                    // A hold sent before this decision was made must count.
                    // The loop handles the queued messages first, and the idle
                    // time is read again then.
                    if inbox.hold_pending() {
                        return None;
                    }
                    log::info!("idle for {}s; locking the screen", idle_for.as_secs());
                    self.start_locker();
                    // Running: block until the locker ends. Failed: retry
                    // after the pause that start_locker set.
                    if self.locker_running {
                        None
                    } else {
                        Some(RETRY_AFTER_FAILURE)
                    }
                }
                IdleAction::Wait(wait) => Some(wait),
            },
            Err(error) => {
                log::warn!("cannot read the idle time: {error}");
                Some(IDLE_UNKNOWN_RECHECK)
            }
        }
    }

    fn start_locker(&mut self) {
        match spawn_locker(&self.locker, self.sender.clone()) {
            Ok(()) => self.locker_running = true,
            Err(error) => {
                log::error!("cannot start the screen locker: {error}");
                self.quiet_until = Some(Instant::now() + RETRY_AFTER_FAILURE);
            }
        }
    }
}

fn subscribe(bus: &zbus::blocking::Connection, sender: &Sender<Message>) {
    let to_loop = sender.clone();
    let sink: EventSink = Arc::new(move |event| {
        let _ = to_loop.send(Message::Logind(event));
    });
    if let Err(error) = logind::watch_manager(bus, sink.clone()) {
        log::warn!("cannot watch PrepareForSleep: {error}");
    }
    match logind::session_path(bus) {
        Ok(path) => {
            if let Err(error) = logind::watch_session(bus, path.as_str(), sink) {
                log::warn!("cannot watch the session's Lock signal: {error}");
            }
        }
        Err(error) => log::warn!("no logind session for this process: {error}"),
    }
}

fn take_inhibitor(bus: &zbus::blocking::Connection) -> Option<OwnedFd> {
    match logind::inhibit_sleep(bus) {
        Ok(fd) => Some(fd),
        Err(error) => {
            log::warn!("cannot delay sleep for the lock: {error}");
            None
        }
    }
}

/// Start `locker` with a ready pipe. Its write end is inherited as
/// `--ready-fd N`; the locker writes a byte once it covers the screen, and
/// the pipe reaching end-of-file means it is gone. Two threads report back
/// through `sender`: one when the process ends, one when it is ready or has
/// had [`READY_TIMEOUT`] to become ready.
/// What to tell the user when the locker refused to start because its PAM
/// service file is missing (exit status 3); nothing for any other status.
fn not_configured_notice(code: Option<i32>) -> Option<&'static str> {
    (code == Some(i32::from(super::EXIT_NOT_CONFIGURED))).then_some(
        "The screen was not locked: /etc/pam.d/slopos-lock is missing, so no password could unlock it. Idle and sleep locking are off until it is installed.",
    )
}

/// How long the missing-lock notice stays up, in milliseconds.
const NOTICE_MS: i32 = 15_000;
/// The last notice's id, so a repeat replaces it instead of piling up.
static LAST_NOTICE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A desktop notification, best effort: the session may have no bar yet.
fn tell_the_user(text: &str) {
    let Ok(connection) = zbus::blocking::Connection::session() else {
        return;
    };
    let Ok(proxy) = zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    ) else {
        return;
    };
    let actions: Vec<&str> = Vec::new();
    let hints: std::collections::HashMap<&str, zbus::zvariant::Value<'_>> =
        std::collections::HashMap::new();
    let id: zbus::Result<u32> = proxy.call(
        "Notify",
        &(
            "Screen lock",
            LAST_NOTICE.load(std::sync::atomic::Ordering::Relaxed),
            "",
            "Screen lock is off",
            text,
            actions,
            hints,
            NOTICE_MS,
        ),
    );
    if let Ok(id) = id {
        LAST_NOTICE.store(id, std::sync::atomic::Ordering::Relaxed);
    }
}

fn spawn_locker(locker: &Path, sender: Sender<Message>) -> Result<(), String> {
    let (read, write) = pipe()?;
    let started = Instant::now();
    let child = Command::new(locker)
        .arg("--ready-fd")
        .arg(write.as_raw_fd().to_string())
        .spawn();
    // The parent keeps no write end: EOF on the read end means the locker ended.
    drop(write);
    let mut child = child.map_err(|error| format!("{}: {error}", locker.display()))?;

    let exit_sender = sender.clone();
    thread::Builder::new()
        .name("slopos-locker-wait".into())
        .spawn(move || {
            let (clean, notice) = match child.wait() {
                Ok(status) => {
                    log::info!("screen locker ended ({status})");
                    // A refused start never covered the screen, so it is not
                    // an unlock to undo, and it must not be retried in a loop.
                    let clean = status.success()
                        || status.code() == Some(i32::from(super::EXIT_NOT_CONFIGURED));
                    (clean, not_configured_notice(status.code()))
                }
                Err(error) => {
                    log::error!("waiting for the screen locker failed: {error}");
                    (false, None)
                }
            };
            let lived = started.elapsed();
            // Report the exit first: the notice below talks to the session bus
            // and can block, and the watcher must not wait for it to learn the
            // locker is gone.
            let _ = exit_sender.send(Message::LockerExited { clean, lived });
            if let Some(notice) = notice {
                // Idle and suspend locks would otherwise do nothing with only
                // a log line to say so.
                log::error!("{notice}");
                tell_the_user(notice);
            }
        })
        .map_err(|error| error.to_string())?;

    thread::Builder::new()
        .name("slopos-locker-ready".into())
        .spawn(move || {
            wait_readable(read.as_raw_fd(), READY_TIMEOUT);
            drop(read);
            let _ = sender.send(Message::LockerReady);
        })
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Block until `fd` is readable, hung up, or `timeout` has passed.
fn wait_readable(fd: i32, timeout: Duration) {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: one valid pollfd for the duration of the call.
    unsafe { libc::poll(&mut poll, 1, millis) };
}

/// A pipe whose read end is close-on-exec and whose write end is inherited.
fn pipe() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe2 writes two descriptors into `fds`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: both descriptors were just created and are owned here.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // SAFETY: clear FD_CLOEXEC on the write end we own, so the locker gets it.
    if unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFD, 0) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok((read, write))
}

/// Tell the watcher the locker covers the screen. `fd` is the inherited
/// write end; it is closed afterwards.
pub fn signal_ready(fd: i32) {
    // SAFETY: `fd` came from `--ready-fd`; writing one byte and closing it
    // hands it back to the watcher's pipe.
    unsafe {
        libc::write(fd, b"1".as_ptr() as *const libc::c_void, 1);
        libc::close(fd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_requests_start_a_locker_only_when_none_runs() {
        assert_eq!(decide(LogindEvent::Lock, false), Decision::Lock);
        assert_eq!(decide(LogindEvent::Lock, true), Decision::Nothing);
        assert_eq!(
            decide(LogindEvent::PrepareForSleep(true), false),
            Decision::Lock
        );
        assert_eq!(
            decide(LogindEvent::PrepareForSleep(true), true),
            Decision::Nothing
        );
    }

    #[test]
    fn waking_up_and_unlocking_never_start_a_locker() {
        assert_eq!(
            decide(LogindEvent::PrepareForSleep(false), false),
            Decision::Nothing
        );
        assert_eq!(decide(LogindEvent::Unlock, false), Decision::Nothing);
    }

    #[test]
    fn the_sleep_delay_is_held_again_after_every_unlock() {
        let exited = Message::LockerExited {
            clean: true,
            lived: Duration::from_secs(60),
        };
        assert_eq!(
            inhibitor_after(Message::LockerReady, true),
            Inhibitor::Release
        );
        assert_eq!(inhibitor_after(exited, true), Inhibitor::Take);
        assert_eq!(
            inhibitor_after(Message::LockerReady, false),
            Inhibitor::Keep,
            "a late ready must not drop the delay"
        );
    }

    #[test]
    fn a_quiet_period_delays_the_idle_check() {
        let (sender, _receiver) = mpsc::channel();
        let mut watcher = Watcher {
            locker: PathBuf::from("/nonexistent/slopos-lock"),
            idle_timeout: Some(Duration::from_secs(300)),
            locker_running: false,
            must_lock: false,
            inhibited: false,
            quiet_until: Some(Instant::now() + Duration::from_secs(120)),
            sender,
        };
        let wait = watcher
            .idle_wait(None, &mut empty_inbox())
            .expect("waits out the quiet period");
        assert!(wait > Duration::from_secs(100) && wait <= Duration::from_secs(120));
    }

    #[test]
    fn with_no_idle_source_the_loop_blocks_on_messages() {
        let (sender, _receiver) = mpsc::channel();
        let mut watcher = Watcher {
            locker: PathBuf::from("/nonexistent/slopos-lock"),
            idle_timeout: Some(Duration::from_secs(300)),
            locker_running: false,
            must_lock: false,
            inhibited: false,
            quiet_until: None,
            sender,
        };
        assert_eq!(watcher.idle_wait(None, &mut empty_inbox()), None);
    }

    #[test]
    fn a_failed_locker_start_is_retried_after_a_pause_not_at_once() {
        let (sender, _receiver) = mpsc::channel();
        let mut watcher = Watcher {
            locker: PathBuf::from("/nonexistent/slopos-lock"),
            idle_timeout: Some(Duration::from_secs(300)),
            locker_running: false,
            must_lock: false,
            inhibited: false,
            quiet_until: None,
            sender,
        };
        watcher.start_locker();
        assert!(!watcher.locker_running);
        let wait = watcher
            .idle_wait(None, &mut empty_inbox())
            .expect("paused before retrying");
        assert!(wait > Duration::from_secs(8) && wait <= RETRY_AFTER_FAILURE);
    }

    #[test]
    fn the_ready_pipe_reports_ready_on_a_byte_and_on_hangup() {
        let (read, write) = pipe().unwrap();
        // SAFETY: the write end is ours; a byte is written and the fd closed.
        let raw = write.as_raw_fd();
        std::mem::forget(write);
        signal_ready(raw);
        wait_readable(read.as_raw_fd(), Duration::from_secs(5));

        let (read, write) = pipe().unwrap();
        drop(write);
        // A hangup (locker gone) also counts as readable.
        wait_readable(read.as_raw_fd(), Duration::from_secs(5));
    }

    #[test]
    fn a_missing_pam_service_is_reported_to_the_user() {
        let notice = not_configured_notice(Some(i32::from(super::super::EXIT_NOT_CONFIGURED)))
            .expect("exit status 3 is the missing PAM file");
        assert!(notice.contains("/etc/pam.d/slopos-lock"));
        assert!(notice.contains("Idle and sleep locking are off"));
        assert_eq!(not_configured_notice(Some(0)), None);
        assert_eq!(not_configured_notice(Some(1)), None);
        assert_eq!(not_configured_notice(None), None, "killed by a signal");
    }

    fn watcher_with(locker: &str) -> (Watcher, mpsc::Receiver<Message>) {
        let (sender, receiver) = mpsc::channel();
        let watcher = Watcher {
            locker: PathBuf::from(locker),
            idle_timeout: Some(Duration::from_secs(300)),
            locker_running: false,
            must_lock: false,
            inhibited: false,
            quiet_until: None,
            sender,
        };
        (watcher, receiver)
    }

    /// An inbox with nothing in it, for tests that send no messages.
    fn empty_inbox() -> Inbox {
        Inbox::new(mpsc::channel().1)
    }

    /// An idle time long past any timeout.
    struct LongIdle;

    impl IdleClock for LongIdle {
        fn idle_for(&self) -> Result<Duration, String> {
            Ok(Duration::from_secs(3600))
        }
    }

    #[test]
    fn nothing_locks_for_idleness_while_something_holds_it_off() {
        let (mut watcher, _receiver) = watcher_with("/bin/true");
        watcher.set_inhibited(true);
        assert_eq!(watcher.idle_wait(Some(&LongIdle), &mut empty_inbox()), None);
        assert!(!watcher.locker_running);
        // The last holder lets go: the whole timeout again, not at once.
        watcher.set_inhibited(false);
        let wait = watcher
            .idle_wait(Some(&LongIdle), &mut empty_inbox())
            .expect("waits");
        assert!(wait > Duration::from_secs(290) && !watcher.locker_running);
        // Without a holder the same idle time locks.
        watcher.quiet_until = None;
        watcher.idle_wait(Some(&LongIdle), &mut empty_inbox());
        assert!(watcher.locker_running);
    }

    #[test]
    fn a_hold_sent_just_before_the_idle_decision_stops_the_lock() {
        let (mut watcher, receiver) = watcher_with("/bin/true");
        let mut inbox = Inbox::new(receiver);
        // The hold is on the channel, not yet read by the loop, when the idle
        // time is read.
        watcher.sender.send(Message::HoldsChanged).unwrap();
        assert_eq!(watcher.idle_wait(Some(&LongIdle), &mut inbox), None);
        assert!(!watcher.locker_running, "the hold was already sent");
        // Nothing is lost: the loop reads the hold next.
        assert_eq!(
            inbox.next(Some(Duration::ZERO)),
            Ok(Some(Message::HoldsChanged))
        );
    }

    #[test]
    fn a_release_heard_late_still_restarts_the_idle_timeout() {
        let (mut watcher, _receiver) = watcher_with("/bin/true");
        watcher.hear(inhibit::Report {
            held: false,
            released: true,
        });
        assert!(watcher.quiet_until.is_some());
    }

    #[test]
    fn a_logind_event_is_not_queued_behind_hold_reports() {
        let (watcher, receiver) = watcher_with("/bin/true");
        let mut inbox = Inbox::new(receiver);
        let lock = Message::Logind(LogindEvent::PrepareForSleep(true));
        for _ in 0..3 {
            watcher.sender.send(Message::HoldsChanged).unwrap();
        }
        watcher.sender.send(lock).unwrap();
        assert_eq!(inbox.next(Some(Duration::ZERO)), Ok(Some(lock)));
        // The reports are all still there, in order.
        for _ in 0..3 {
            assert_eq!(
                inbox.next(Some(Duration::ZERO)),
                Ok(Some(Message::HoldsChanged))
            );
        }
    }

    #[test]
    fn the_locker_showing_and_the_logind_event_go_before_hold_reports() {
        let (watcher, receiver) = watcher_with("/bin/true");
        let mut inbox = Inbox::new(receiver);
        let report = Message::HoldsChanged;
        let lock = Message::Logind(LogindEvent::PrepareForSleep(true));
        for message in [report, Message::LockerReady, report, lock] {
            watcher.sender.send(message).unwrap();
        }
        for expected in [Message::LockerReady, lock, report, report] {
            assert_eq!(inbox.next(Some(Duration::ZERO)), Ok(Some(expected)));
        }
        assert_eq!(inbox.next(Some(Duration::ZERO)), Ok(None));
    }

    #[test]
    fn a_logind_event_does_not_pass_the_end_of_the_locker() {
        let (watcher, receiver) = watcher_with("/bin/true");
        let mut inbox = Inbox::new(receiver);
        let exited = Message::LockerExited {
            clean: true,
            lived: Duration::ZERO,
        };
        let lock = Message::Logind(LogindEvent::Lock);
        for message in [Message::HoldsChanged, exited, lock] {
            watcher.sender.send(message).unwrap();
        }
        assert_eq!(
            inbox.next(Some(Duration::ZERO)),
            Ok(Some(Message::HoldsChanged))
        );
        assert_eq!(inbox.next(Some(Duration::ZERO)), Ok(Some(exited)));
        assert_eq!(inbox.next(Some(Duration::ZERO)), Ok(Some(lock)));
    }

    #[test]
    fn messages_read_ahead_keep_their_order_and_none_is_lost() {
        let (mut watcher, receiver) = watcher_with("/bin/true");
        let mut inbox = Inbox::new(receiver);
        let lock = Message::Logind(LogindEvent::Lock);
        watcher.sender.send(lock).unwrap();
        watcher.sender.send(Message::HoldsChanged).unwrap();
        assert_eq!(watcher.idle_wait(Some(&LongIdle), &mut inbox), None);
        assert!(!watcher.locker_running);
        assert_eq!(inbox.next(Some(Duration::ZERO)), Ok(Some(lock)));
        assert_eq!(
            inbox.next(Some(Duration::ZERO)),
            Ok(Some(Message::HoldsChanged))
        );
        assert_eq!(inbox.next(Some(Duration::ZERO)), Ok(None));
    }

    #[test]
    fn a_message_that_is_not_a_hold_does_not_stop_the_lock() {
        let (mut watcher, receiver) = watcher_with("/bin/true");
        let mut inbox = Inbox::new(receiver);
        watcher.sender.send(Message::LockerReady).unwrap();
        watcher.idle_wait(Some(&LongIdle), &mut inbox);
        assert!(watcher.locker_running, "only a hold holds the lock off");
        assert_eq!(
            inbox.next(Some(Duration::ZERO)),
            Ok(Some(Message::LockerReady))
        );
    }

    #[test]
    fn holding_off_idleness_does_not_delay_a_lock_that_is_owed() {
        let (mut watcher, _receiver) = watcher_with("/bin/true");
        watcher.set_inhibited(true);
        watcher.must_lock = true;
        watcher.idle_wait(Some(&LongIdle), &mut empty_inbox());
        assert!(watcher.locker_running);
    }

    #[derive(Default)]
    struct FakeDisplay {
        sleeps: std::cell::Cell<bool>,
        refuse_on: std::cell::Cell<bool>,
        /// Turning sleep off fails with a connection error.
        refuse_off: std::cell::Cell<bool>,
        /// The failing change reached the server anyway.
        applied_before_error: std::cell::Cell<bool>,
    }

    impl DisplayPower for FakeDisplay {
        fn sleeps(&self) -> Result<bool, String> {
            Ok(self.sleeps.get())
        }
        fn set_sleeps(&self, on: bool) -> Result<(), String> {
            if on && self.refuse_on.get() {
                return Err("the X server refused".into());
            }
            if !on && self.refuse_off.get() {
                if self.applied_before_error.get() {
                    self.sleeps.set(false);
                }
                return Err("the connection to the X server broke".into());
            }
            self.sleeps.set(on);
            Ok(())
        }
    }

    /// A record file of one test, removed when the test ends.
    struct Record(PathBuf);

    impl Record {
        fn new(name: &str) -> Self {
            Self::at(std::env::temp_dir().join(format!("slopos-{}-{name}", std::process::id())))
        }

        fn at(path: PathBuf) -> Self {
            let _ = fs::remove_file(&path);
            Self(path)
        }
    }

    impl Drop for Record {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn display_sleep_is_off_while_held_and_restored_only_if_it_was_on() {
        for was_on in [true, false] {
            let record = Record::new("held");
            let display = FakeDisplay::default();
            display.sleeps.set(was_on);
            let awake = KeepAwake::new(record.0.clone());
            awake.set(true, &display);
            assert!(!display.sleeps.get());
            // A second holder changes nothing to restore.
            awake.set(true, &display);
            awake.set(false, &display);
            assert_eq!(display.sleeps.get(), was_on);
            assert!(!record.0.exists(), "nothing is owed once restored");
        }
    }

    #[test]
    fn a_failed_disable_that_reached_the_server_keeps_the_restore_owed() {
        let record = Record::new("off-applied");
        let display = FakeDisplay::default();
        display.sleeps.set(true);
        display.refuse_off.set(true);
        display.applied_before_error.set(true);
        let awake = KeepAwake::new(record.0.clone());
        awake.set(true, &display);
        assert!(!display.sleeps.get(), "the server did turn it off");
        assert!(
            record.0.exists(),
            "the change may have happened: the restore stays owed"
        );
        // Held again: it already reads as off, and the restore still runs.
        awake.set(true, &display);
        awake.set(false, &display);
        assert!(display.sleeps.get());
        assert!(!record.0.exists());
    }

    #[test]
    fn a_failed_disable_that_did_not_reach_the_server_is_tried_on_the_next_hold() {
        let record = Record::new("off-missed");
        let display = FakeDisplay::default();
        display.sleeps.set(true);
        display.refuse_off.set(true);
        let awake = KeepAwake::new(record.0.clone());
        awake.set(true, &display);
        assert!(display.sleeps.get(), "still on: the change did not happen");
        assert!(
            record.0.exists(),
            "the record is kept after a failed disable"
        );
        // The next hold finds the display still sleeping and turns it off.
        display.refuse_off.set(false);
        awake.set(true, &display);
        assert!(!display.sleeps.get(), "the retry turned display sleep off");
        awake.set(false, &display);
        assert!(display.sleeps.get());
        assert!(!record.0.exists());
    }

    #[test]
    fn a_watcher_without_the_screen_saver_name_leaves_the_record_alone() {
        let record = Record::new("not-owner");
        let display = FakeDisplay::default();
        display.sleeps.set(true);
        // The running watcher holds display sleep off.
        KeepAwake::new(record.0.clone()).set(true, &display);
        settle_left_over(false, &KeepAwake::new(record.0.clone()), &display);
        assert!(!display.sleeps.get(), "its hold is still on");
        assert!(record.0.exists());
        settle_left_over(true, &KeepAwake::new(record.0.clone()), &display);
        assert!(display.sleeps.get());
        assert!(!record.0.exists());
    }

    #[test]
    fn a_later_release_from_a_watcher_without_the_name_changes_nothing() {
        let record = Record::new("not-owner-release");
        let display = FakeDisplay::default();
        display.sleeps.set(true);
        KeepAwake::new(record.0.clone()).set(true, &display);
        let (changes, received) = mpsc::channel();
        changes.send(false).unwrap();
        drop(changes);
        serve_display_power(false, &KeepAwake::new(record.0.clone()), &display, received);
        assert!(!display.sleeps.get(), "the owner's hold is still on");
        assert!(record.0.exists());
    }

    #[test]
    fn a_display_thread_that_stalls_is_left_only_the_latest_state() {
        let (sender, changes) = latest_value();
        for _ in 0..1000 {
            sender.send(true);
            sender.send(false);
        }
        drop(sender);
        assert_eq!(changes.collect::<Vec<_>>(), [false]);
    }

    #[test]
    fn a_very_long_host_name_keeps_its_displays_apart() {
        let host = "h".repeat(200);
        let zero = display_key(&format!("{host}:0"));
        let one = display_key(&format!("{host}:1"));
        assert_ne!(zero, one);
        assert!(zero.len() <= 128 && one.len() <= 128);
        assert_eq!(zero, display_key(&format!("{host}:0.1")));
    }

    #[test]
    fn the_watcher_does_not_wait_for_the_screen_saver_name() {
        let record = Record::new("slow-bus");
        let started = std::time::Instant::now();
        let _holds = spawn_idle_hold(
            || {
                std::thread::sleep(Duration::from_secs(3));
                Err(zbus::Error::Failure("no session bus".into()))
            },
            record.0.clone(),
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn the_record_is_never_kept_in_a_shared_directory() {
        let runtime = PathBuf::from("/run/user/1000");
        let home = PathBuf::from("/home/u");
        assert_eq!(
            record_dir(Some(runtime.clone()), Some(home.clone())),
            runtime
        );
        assert_eq!(
            record_dir(None, Some(home)),
            PathBuf::from("/home/u/.cache")
        );
        assert!(!record_dir(None, None).starts_with(std::env::temp_dir()));
    }

    #[test]
    fn a_watcher_that_dies_with_display_sleep_off_leaves_it_to_its_successor() {
        let record = Record::new("crash");
        let display = FakeDisplay::default();
        display.sleeps.set(true);
        // The watcher is terminated while the hold is on: no restore runs.
        KeepAwake::new(record.0.clone()).set(true, &display);
        assert!(!display.sleeps.get());
        KeepAwake::new(record.0.clone()).recover(&display);
        assert!(display.sleeps.get(), "display sleep is back on");
        assert!(!record.0.exists());
    }

    #[test]
    fn different_x_servers_never_share_a_record() {
        // A host that happens to be called "local" is not the local display,
        // and hosts that differ only in punctuation are different machines.
        assert_ne!(display_key(":0"), display_key("local:0"));
        assert_ne!(display_key("a.b:0"), display_key("a_b:0"));
    }

    #[test]
    fn the_same_x_server_names_the_same_record() {
        let key = |display: &str| display_sleep_record_in(Path::new("/run/u"), 1000, display);
        assert_eq!(key(":0"), key(":0.0"), "a screen suffix is the same server");
        assert_eq!(
            key(":0"),
            key("unix:0"),
            "the local transport is the same server"
        );
        assert_ne!(key(":0"), key(":1"), "another display has its own record");
        assert_ne!(
            key(":0"),
            key("other-host:0"),
            "another host has its own record"
        );
        assert_ne!(
            key(":0"),
            display_sleep_record_in(Path::new("/run/u"), 1001, ":0")
        );
    }

    #[test]
    fn a_display_name_cannot_leave_the_record_directory() {
        for hostile in ["../../etc:0", "/tmp/x:0", "a/b:0.1", "..:0", "", "x\0y:0"] {
            let path = display_sleep_record_in(Path::new("/run/u"), 1000, hostile);
            assert_eq!(path.parent(), Some(Path::new("/run/u")), "{hostile:?}");
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(!name.contains(['/', '\0']), "{hostile:?} gave {name:?}");
        }
    }

    #[test]
    fn each_display_recovers_only_its_own_record() {
        let dir = std::env::temp_dir().join(format!("slopos-displays-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let zero = Record::at(display_sleep_record_in(&dir, 4242, ":0"));
        let one = Record::at(display_sleep_record_in(&dir, 4242, ":1"));
        let zero_display = FakeDisplay::default();
        zero_display.sleeps.set(true);
        let one_display = FakeDisplay::default();
        one_display.sleeps.set(true);

        // Two watchers on two displays of the same user both turn sleep off,
        // then the display 1 watcher dies and its successor starts.
        KeepAwake::new(zero.0.clone()).set(true, &zero_display);
        KeepAwake::new(one.0.clone()).set(true, &one_display);
        KeepAwake::new(one.0.clone()).recover(&one_display);
        assert!(one_display.sleeps.get(), "display 1 is restored");
        assert!(!one.0.exists());
        assert!(!zero_display.sleeps.get(), "display 0 is not touched");
        assert!(zero.0.exists(), "display 0's obligation survives");

        // A successor on display 0 finds and settles its own record.
        KeepAwake::new(zero.0.clone()).recover(&zero_display);
        assert!(zero_display.sleeps.get());
        assert!(!zero.0.exists());
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn a_planted_link_at_the_record_path_is_never_written_through() {
        // Without XDG_RUNTIME_DIR the record is in a shared directory, where
        // another user can plant a link under its predictable name.
        let record = Record::new("link");
        let target = Record::new("link-target");
        std::os::unix::fs::symlink(&target.0, &record.0).unwrap();
        let display = FakeDisplay::default();
        display.sleeps.set(true);
        KeepAwake::new(record.0.clone()).set(true, &display);
        assert!(!target.0.exists(), "nothing is created through the link");
        assert!(
            display.sleeps.get(),
            "nothing is changed that cannot be recorded"
        );
    }

    #[test]
    fn a_failed_restore_is_tried_again_until_it_succeeds() {
        let record = Record::new("retry");
        let display = FakeDisplay::default();
        display.sleeps.set(true);
        let awake = KeepAwake::new(record.0.clone());
        awake.set(true, &display);
        display.refuse_on.set(true);
        awake.set(false, &display);
        assert!(record.0.exists(), "the restore is still owed");
        assert!(!display.sleeps.get());
        display.refuse_on.set(false);
        awake.set(false, &display);
        assert!(display.sleeps.get());
        assert!(!record.0.exists());
    }

    #[test]
    fn a_clean_unlock_ends_the_obligation_to_lock() {
        let (mut watcher, _receiver) = watcher_with("/nonexistent/slopos-lock");
        watcher.must_lock = true;
        watcher.locker_ended(true, Duration::from_secs(60));
        assert!(!watcher.must_lock);
        assert!(!watcher.locker_running);
        // As after any unlock, the idle check waits out the quiet period.
        let wait = watcher
            .idle_wait(None, &mut empty_inbox())
            .expect("quiet period");
        assert!(wait > Duration::from_secs(290));
    }

    #[test]
    fn a_locker_that_dies_young_is_started_again_after_a_pause() {
        let (mut watcher, _receiver) = watcher_with("/nonexistent/slopos-lock");
        watcher.locker_running = true;
        watcher.locker_ended(false, Duration::from_millis(200));
        assert!(watcher.must_lock);
        assert!(!watcher.locker_running, "not respawned at once");
        let wait = watcher
            .idle_wait(None, &mut empty_inbox())
            .expect("paused before retrying");
        assert!(wait > Duration::from_secs(8) && wait <= RETRY_AFTER_FAILURE);
    }

    #[test]
    fn a_locker_that_dies_after_a_while_is_started_again_at_once() {
        // /bin/true ignores its arguments and exits, so the start succeeds.
        let (mut watcher, receiver) = watcher_with("/bin/true");
        watcher.locker_running = true;
        watcher.locker_ended(false, READY_TIMEOUT);
        assert!(watcher.must_lock);
        assert!(watcher.locker_running, "the lock came back at once");
        // The new locker's own clean exit is reported like any other.
        let exited = std::iter::from_fn(|| receiver.recv_timeout(Duration::from_secs(10)).ok())
            .take(2)
            .any(|message| matches!(message, Message::LockerExited { clean: true, .. }));
        assert!(exited, "the replacement locker's exit was reported");
    }

    #[test]
    fn a_failed_relock_is_retried_after_a_pause() {
        let (mut watcher, _receiver) = watcher_with("/nonexistent/slopos-lock");
        watcher.locker_running = true;
        watcher.locker_ended(false, READY_TIMEOUT);
        assert!(watcher.must_lock);
        assert!(!watcher.locker_running);
        // The start failed; the session stays marked as locked and the
        // watcher waits before trying again rather than spinning.
        let wait = watcher
            .idle_wait(None, &mut empty_inbox())
            .expect("paused before retrying");
        assert!(wait > Duration::from_secs(8) && wait <= RETRY_AFTER_FAILURE);
        assert!(watcher.must_lock);
    }
}
