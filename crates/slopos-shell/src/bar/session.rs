//! Session power and state actions via standards-compliant APIs (D-Bus / logind) and verified command fallbacks.

use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// SLOPOS's own locker. It is the first choice, and only counts when its PAM
/// service file is installed: without that file it refuses to cover the
/// screen (exit status 3), so offering it would be a Lock Screen that does
/// nothing.
const OWN_LOCKER: &str = "slopos-lock";
const OWN_LOCKER_PAM_FILE: &str = "/etc/pam.d/slopos-lock";

/// The own locker's program when it can really lock: found, and its PAM
/// service file present.
fn own_locker(found: Option<PathBuf>, pam_file: &Path) -> Option<PathBuf> {
    found.filter(|_| pam_file.is_file())
}

fn own_locker_available() -> Option<PathBuf> {
    own_locker(resolve_program(OWN_LOCKER), Path::new(OWN_LOCKER_PAM_FILE))
}

/// Verified concrete locker binaries that directly lock X11 displays.
const CONCRETE_LOCKER_COMMANDS: &[(&str, &[&str])] = &[
    ("light-locker-command", &["-l"]),
    ("i3lock", &["-c", "758090"]),
    ("slock", &[]),
    ("xscreensaver-command", &["-lock"]),
    ("xlock", &[]),
    ("xflock4", &[]),
];

const SWITCH_USER_COMMANDS: &[(&str, &[&str])] = &[
    ("gdmflexiserver", &[]),
    ("dm-tool", &["switch-to-greeter"]),
    ("kdmctl", &["reserve"]),
];

const REBOOT_COMMANDS: &[(&str, &[&str])] = &[
    ("systemctl", &["reboot"]),
    ("loginctl", &["reboot"]),
    ("reboot", &[]),
];

const POWEROFF_COMMANDS: &[(&str, &[&str])] = &[
    ("systemctl", &["poweroff"]),
    ("loginctl", &["poweroff"]),
    ("poweroff", &[]),
];

/// How long to wait for SLOPOS's locker to say it covers the screen.
const LOCKER_READY_MS: libc::c_int = 2000;

/// Start `slopos-lock` and report whether it is covering the screen, or still
/// starting after `LOCKER_READY_MS`. A locker that ends first, for example
/// because its X grab was refused, returns false so the caller falls back. One
/// that is merely slow stays supervised: if it then ends without ever covering
/// the screen, the other lockers are tried then (`lock_fallbacks`).
fn start_own_locker(path: &std::path::Path) -> bool {
    start_locker(
        path,
        LOCKER_READY_MS,
        Box::new(|| {
            lock_fallbacks();
        }),
    )
}

/// `start_own_locker` with the deadline and the late-failure action injected,
/// so both can be tested.
fn start_locker(
    path: &std::path::Path,
    ready_ms: libc::c_int,
    on_late_failure: Box<dyn FnOnce() + Send>,
) -> bool {
    use std::io::Read;
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe2 writes two descriptors into `fds`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return false;
    }
    // SAFETY: both descriptors were just created and are owned here.
    let (read, write) = unsafe {
        (
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        )
    };
    // SAFETY: clear close-on-exec on the write end so the locker inherits it.
    if unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFD, 0) } != 0 {
        return false;
    }
    // The shared launcher detaches the locker and reaps it when it ends.
    let spawned = slopos_core::process::spawn_detached(
        path,
        ["--ready-fd".to_owned(), write.as_raw_fd().to_string()],
    );
    // Only the locker keeps the write end: EOF on the read end means it ended.
    drop(write);
    if spawned.is_err() {
        return false;
    }
    let mut poll = libc::pollfd {
        fd: read.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd for the duration of the call.
    let ready = unsafe { libc::poll(&mut poll, 1, ready_ms) };
    if ready > 0 {
        let mut byte = [0u8; 1];
        // SAFETY: reads at most one byte into a one-byte buffer.
        let n = unsafe { libc::read(read.as_raw_fd(), byte.as_mut_ptr().cast(), 1) };
        return n == 1;
    }
    // Still starting. It is alive, so do not start a second locker beside it,
    // but do not take its word for it either: wait (blocked, not polling) for
    // either the readiness byte or the end of the process, and fall back if
    // it ends without having covered the screen.
    let monitor = std::thread::Builder::new()
        .name("slopos-locker-ready".into())
        .spawn(move || {
            let mut file = std::fs::File::from(read);
            let mut byte = [0u8; 1];
            let ready = loop {
                match file.read(&mut byte) {
                    Ok(1) => break true,
                    Ok(_) => break false,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break false,
                }
            };
            if !ready {
                log::error!("the screen locker ended before it covered the screen; trying another");
                on_late_failure();
            }
        });
    monitor.is_ok()
}

/// Lock the session using SLOPOS's own locker, then the freedesktop/GNOME
/// screensaver D-Bus APIs, then verified system lockers.
/// Returns true if an active locking mechanism was successfully invoked.
pub fn lock_screen() -> bool {
    lock_in_order(
        || own_locker_available().is_some_and(|path| start_own_locker(&path)),
        |name, path, interface| lock_via_dbus(name, path, interface, "Lock"),
        || try_commands(CONCRETE_LOCKER_COMMANDS),
    )
}

/// The order of the locking steps, with each step a parameter so that a test
/// can record which ran: the own locker first, an accepted start stops there,
/// then the D-Bus screensavers, then the standalone programs.
fn lock_in_order(
    own: impl FnOnce() -> bool,
    mut dbus: impl FnMut(&str, &str, &str) -> bool,
    concrete: impl FnOnce() -> bool,
) -> bool {
    if own() {
        return true;
    }
    if dbus(
        "org.freedesktop.ScreenSaver",
        "/org/freedesktop/ScreenSaver",
        "org.freedesktop.ScreenSaver",
    ) {
        return true;
    }
    if dbus(
        "org.gnome.ScreenSaver",
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
    ) {
        return true;
    }
    concrete()
}

/// The lockers other than SLOPOS's own: the D-Bus screensaver interfaces, then
/// verified standalone programs.
fn lock_fallbacks() -> bool {
    lock_in_order(
        || false,
        |name, path, interface| lock_via_dbus(name, path, interface, "Lock"),
        || try_commands(CONCRETE_LOCKER_COMMANDS),
    )
}

/// How long the top bar waits for a screen saver to answer `GetActive`. A
/// provider that owns its name but never answers must not keep the bar from
/// appearing: past this the probe counts as no answer and the other lockers
/// are considered.
const SAVER_PROBE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether `probe` says yes within `wait`. The probe runs on its own thread,
/// which is left to finish (or to fail on the bus's own timeout) past the wait.
fn answers_within(
    wait: std::time::Duration,
    probe: impl FnOnce() -> bool + Send + 'static,
) -> bool {
    let (sender, receiver) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("screensaver-probe".into())
        .spawn(move || {
            let _ = sender.send(probe());
        });
    spawned.is_ok() && receiver.recv_timeout(wait) == Ok(true)
}

/// Determine whether a functional screen locker is actually present and callable.
/// Does not report true on generic logind presence alone if no locker daemon or binary exists.
pub fn can_lock_screen() -> bool {
    if own_locker_available().is_some() {
        return true;
    }

    // Check if session bus has an active ScreenSaver provider
    let saver_answers = answers_within(SAVER_PROBE_WAIT, || {
        zbus::blocking::Connection::session().is_ok_and(|bus| has_dbus_screensaver(&bus))
    });
    if saver_answers {
        return true;
    }

    // Check if any verified concrete locker binary is installed in PATH
    resolve_first_command(CONCRETE_LOCKER_COMMANDS).is_some()
}

/// The screen saver bus names that can lock, with their object paths.
const SAVER_SERVICES: [(&str, &str); 2] = [
    (
        "org.freedesktop.ScreenSaver",
        "/org/freedesktop/ScreenSaver",
    ),
    ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver"),
];

/// Whether any screen saver on the bus answers. Each name is asked on a thread
/// of its own, so one that never answers does not hold back the other; the
/// first yes is enough, and the rest finish on their own.
fn has_dbus_screensaver(connection: &zbus::blocking::Connection) -> bool {
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut asked = 0;
    for (name, path) in SAVER_SERVICES {
        let connection = connection.clone();
        let sender = sender.clone();
        let spawned = std::thread::Builder::new()
            .name("screensaver-check".into())
            .spawn(move || {
                let _ = sender.send(screensaver_answers(&connection, name, path));
            });
        asked += usize::from(spawned.is_ok());
    }
    drop(sender);
    (0..asked).any(|_| receiver.recv() == Ok(true))
}

/// Whether `name` is owned on the bus and answers `GetActive` at `path`.
/// Owning the name is not enough: the idle watcher owns it to let videos hold
/// off the lock, and cannot lock. A screen saver answers `GetActive`.
fn screensaver_answers(connection: &zbus::blocking::Connection, name: &str, path: &str) -> bool {
    let Ok(dbus_proxy) = zbus::blocking::fdo::DBusProxy::new(connection) else {
        return false;
    };
    let owned = name
        .try_into()
        .is_ok_and(|name| dbus_proxy.name_has_owner(name).unwrap_or(false));
    owned
        && zbus::blocking::Proxy::new(connection, name, path, name)
            .and_then(|proxy| proxy.call::<_, _, bool>("GetActive", &()))
            .is_ok()
}

fn lock_via_dbus(service: &str, path: &str, interface: &str, method: &str) -> bool {
    let Ok(connection) = zbus::blocking::Connection::session() else {
        return false;
    };

    let proxy = match zbus::blocking::Proxy::new(&connection, service, path, interface) {
        Ok(proxy) => proxy,
        Err(_) => return false,
    };

    let result: zbus::Result<()> = proxy.call(method, &());
    result.is_ok()
}

pub fn switch_user() -> bool {
    try_commands(SWITCH_USER_COMMANDS)
}

/// Reboot through logind (which handles polkit authorization and inhibitors),
/// falling back to the classic commands.
pub fn reboot_system() -> Result<(), String> {
    logind_call("Reboot").or_else(|error| {
        if run_commands(REBOOT_COMMANDS) {
            Ok(())
        } else {
            Err(error)
        }
    })
}

pub fn poweroff_system() -> Result<(), String> {
    logind_call("PowerOff").or_else(|error| {
        if run_commands(POWEROFF_COMMANDS) {
            Ok(())
        } else {
            Err(error)
        }
    })
}

fn logind_proxy(
    connection: &zbus::blocking::Connection,
) -> zbus::Result<zbus::blocking::Proxy<'_>> {
    zbus::blocking::Proxy::new(
        connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
}

fn logind_call(method: &str) -> Result<(), String> {
    let connection = zbus::blocking::Connection::system()
        .map_err(|error| format!("the system bus is unavailable: {error}"))?;
    let proxy = logind_proxy(&connection).map_err(|error| error.to_string())?;
    // `true` lets polkit ask for a password when one is required.
    proxy
        .call::<_, _, ()>(method, &(true,))
        .map_err(|error| format!("logind refused {method}: {error}"))
}

/// `Can*` answers are "yes", "challenge" (needs authentication), "no" or "na".
fn logind_can(method: &str) -> bool {
    let Ok(connection) = zbus::blocking::Connection::system() else {
        return false;
    };
    let Ok(proxy) = logind_proxy(&connection) else {
        return false;
    };
    proxy
        .call::<_, _, String>(method, &())
        .map(|answer| matches!(answer.as_str(), "yes" | "challenge"))
        .unwrap_or(false)
}

pub fn can_switch_user() -> bool {
    resolve_first_command(SWITCH_USER_COMMANDS).is_some()
}

// Menus are rebuilt on focus changes, so ask logind once per shell lifetime.
pub fn can_reboot() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    *CAN.get_or_init(|| logind_can("CanReboot") || resolve_first_command(REBOOT_COMMANDS).is_some())
}

pub fn can_poweroff() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    *CAN.get_or_init(|| {
        logind_can("CanPowerOff") || resolve_first_command(POWEROFF_COMMANDS).is_some()
    })
}

fn try_commands(candidates: &[(&str, &[&str])]) -> bool {
    candidates.iter().any(|&(program, args)| {
        resolve_program(program)
            .map(|path| slopos_core::process::spawn_detached(&path, args).is_ok())
            .unwrap_or(false)
    })
}

/// Run fallback commands to completion and succeed only when one exits 0.
/// A helper that starts but fails (`systemctl` without permission, say) must
/// not hide the original logind error.
fn run_commands(candidates: &[(&str, &[&str])]) -> bool {
    candidates.iter().any(|&(program, args)| {
        resolve_program(program)
            .and_then(|path| std::process::Command::new(path).args(args).status().ok())
            .is_some_and(|status| status.success())
    })
}

pub fn resolve_first_command(
    candidates: &[(&'static str, &'static [&'static str])],
) -> Option<(&'static str, &'static [&'static str])> {
    for &(program, args) in candidates {
        if resolve_program(program).is_some() {
            return Some((program, args));
        }
    }
    None
}

pub fn resolve_program(program: &str) -> Option<PathBuf> {
    slopos_core::process::resolve_program(program)
}

#[cfg(test)]
mod tests {
    fn script(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("locker");
        std::fs::write(&path, format!("#!/bin/bash\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_locker_that_ends_before_it_is_ready_is_not_reported_as_locked() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!start_own_locker(&script(dir.path(), "exit 1")));
    }

    #[test]
    fn a_locker_that_signals_ready_counts_as_locked() {
        let dir = tempfile::tempdir().unwrap();
        let ready = script(dir.path(), "eval \"echo ok >&$2\"\nsleep 1");
        // Executing a file another test thread's fork may still hold open for
        // writing fails with ETXTBSY; that is the test's race, not the
        // locker's, so give it a few tries.
        let started = (0..20).any(|_| {
            let up = start_own_locker(&ready);
            if !up {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            up
        });
        assert!(started, "the locker never reported ready");
    }

    #[test]
    fn a_slow_locker_that_then_fails_starts_the_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let slow = script(dir.path(), "sleep 1\nexit 1");
        let (sender, receiver) = std::sync::mpsc::channel();
        let started = (0..20).any(|_| {
            let up = start_locker(
                &slow,
                100,
                Box::new({
                    let sender = sender.clone();
                    move || {
                        let _ = sender.send(());
                    }
                }),
            );
            if !up {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            up
        });
        assert!(started, "a locker still starting counts as locking for now");
        assert!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok(),
            "its failure must start the fallbacks"
        );
    }

    #[test]
    fn a_slow_locker_that_then_signals_ready_starts_no_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let slow = script(dir.path(), "sleep 0.5\neval \"echo ok >&$2\"\nsleep 1");
        let (sender, receiver) = std::sync::mpsc::channel();
        let started = (0..20).any(|_| {
            let up = start_locker(
                &slow,
                100,
                Box::new({
                    let sender = sender.clone();
                    move || {
                        let _ = sender.send(());
                    }
                }),
            );
            if !up {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            up
        });
        assert!(started);
        assert!(
            receiver
                .recv_timeout(std::time::Duration::from_millis(2500))
                .is_err(),
            "a locker that did cover the screen must not be replaced"
        );
    }

    use super::*;

    #[test]
    fn a_screen_saver_that_never_answers_does_not_hold_up_the_bar() {
        use std::time::{Duration, Instant};
        let started = Instant::now();
        let silent = answers_within(Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_secs(3));
            true
        });
        assert!(!silent, "no answer in time is no locker");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(answers_within(Duration::from_secs(5), || true));
        assert!(!answers_within(Duration::from_secs(5), || false));
    }

    #[test]
    fn the_locking_steps_run_in_order_and_stop_at_the_first_that_works() {
        use std::cell::RefCell;
        let calls = RefCell::new(Vec::new());
        let run = |own: bool, bus: &[&str], concrete: bool| {
            calls.borrow_mut().clear();
            let result = lock_in_order(
                || {
                    calls.borrow_mut().push("own".to_string());
                    own
                },
                |name, _, _| {
                    calls.borrow_mut().push(name.to_string());
                    bus.contains(&name)
                },
                || {
                    calls.borrow_mut().push("concrete".to_string());
                    concrete
                },
            );
            (result, calls.borrow().clone())
        };
        assert_eq!(run(true, &[], false), (true, vec!["own".into()]));
        assert_eq!(
            run(false, &["org.freedesktop.ScreenSaver"], false),
            (
                true,
                vec!["own".into(), "org.freedesktop.ScreenSaver".into()]
            )
        );
        assert_eq!(
            run(false, &[], true),
            (
                true,
                vec![
                    "own".into(),
                    "org.freedesktop.ScreenSaver".into(),
                    "org.gnome.ScreenSaver".into(),
                    "concrete".into()
                ]
            )
        );
        assert!(!run(false, &[], false).0);
    }

    #[test]
    fn the_own_locker_counts_only_with_its_pam_file() {
        let dir = tempfile::tempdir().unwrap();
        let pam = dir.path().join("slopos-lock");
        let program = Some(PathBuf::from("/usr/bin/slopos-lock"));
        assert_eq!(own_locker(program.clone(), &pam), None, "no PAM file");
        std::fs::write(&pam, "auth required pam_deny.so\n").unwrap();
        assert_eq!(
            own_locker(program, &pam),
            Some(PathBuf::from("/usr/bin/slopos-lock"))
        );
        assert_eq!(own_locker(None, &pam), None, "no program");
    }

    struct ScreenSaver;

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl ScreenSaver {
        fn get_active(&self) -> bool {
            false
        }
    }

    /// The name alone, as the idle watcher's inhibit service holds it.
    struct InhibitOnly;

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl InhibitOnly {
        fn inhibit(&self, _application: String, _reason: String) -> u32 {
            1
        }
    }

    #[test]
    fn only_a_service_that_is_a_screen_saver_counts_as_a_locker() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let mut daemon = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon is installed");
        let mut address = String::new();
        BufReader::new(daemon.stdout.as_mut().unwrap())
            .read_line(&mut address)
            .unwrap();
        let connect = || zbus::blocking::connection::Builder::address(address.trim()).unwrap();
        let bar = connect().build().unwrap();
        let serve = |builder: zbus::blocking::connection::Builder<'static>| {
            builder
                .name("org.freedesktop.ScreenSaver")
                .unwrap()
                .build()
                .unwrap()
        };

        assert!(!has_dbus_screensaver(&bar), "nothing owns the name");
        let inhibit_only = serve(
            connect()
                .serve_at("/org/freedesktop/ScreenSaver", InhibitOnly)
                .unwrap(),
        );
        assert!(!has_dbus_screensaver(&bar), "it cannot lock anything");
        drop(inhibit_only);
        let _saver = serve(
            connect()
                .serve_at("/org/freedesktop/ScreenSaver", ScreenSaver)
                .unwrap(),
        );
        assert!(has_dbus_screensaver(&bar));
        let _ = daemon.kill();
        let _ = daemon.wait();
    }

    #[test]
    fn a_silent_freedesktop_saver_does_not_keep_gnome_from_being_asked() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        /// Owns the freedesktop name but answers only after a long pause.
        struct SilentFreedesktop;

        #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
        impl SilentFreedesktop {
            fn get_active(&self) -> bool {
                std::thread::sleep(Duration::from_secs(4));
                false
            }
        }

        struct GnomeScreenSaver;

        #[zbus::interface(name = "org.gnome.ScreenSaver")]
        impl GnomeScreenSaver {
            fn get_active(&self) -> bool {
                false
            }
        }

        let mut daemon = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon is installed");
        let mut address = String::new();
        BufReader::new(daemon.stdout.as_mut().unwrap())
            .read_line(&mut address)
            .unwrap();
        let connect = || zbus::blocking::connection::Builder::address(address.trim()).unwrap();
        let bar = connect().build().unwrap();
        let _silent = connect()
            .serve_at("/org/freedesktop/ScreenSaver", SilentFreedesktop)
            .unwrap()
            .name("org.freedesktop.ScreenSaver")
            .unwrap()
            .build()
            .unwrap();
        let _gnome = connect()
            .serve_at("/org/gnome/ScreenSaver", GnomeScreenSaver)
            .unwrap()
            .name("org.gnome.ScreenSaver")
            .unwrap()
            .build()
            .unwrap();

        let started = Instant::now();
        assert!(has_dbus_screensaver(&bar));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "GNOME answers at once; the silent freedesktop owner must not delay it"
        );
        let _ = daemon.kill();
        let _ = daemon.wait();
    }

    #[test]
    fn a_fallback_only_counts_when_it_exits_successfully() {
        assert!(!run_commands(&[("false", &[])]));
        assert!(run_commands(&[("false", &[]), ("true", &[])]));
        assert!(!run_commands(&[("definitely-not-a-command-3f5a", &[])]));
    }
}
