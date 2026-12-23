//! SLOPOS shell: the menu bar and the Dock, in one program.
//!
//! Each surface has its own window, X connection and event loop, so a slow
//! moment in one never freezes the other. They share what would otherwise be
//! kept twice: the installed applications ([`apps`]), the open windows
//! ([`windows`]), the signals ([`signals`]) and the toolkit's fonts.
//!
//! The menu bar runs on the main thread and the program lives as long as it
//! does. The Dock runs on a thread of its own: if it fails, only the Dock is
//! started again. If the menu bar fails, the program ends and `slopos-session`
//! starts it again, Dock included.

mod apps;
mod bar;
mod dock;
mod signals;
mod wake;
mod windows;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use slopos_core::dock_prefs;

use bar::media_keys;
use wake::WakeSlot;
use windows::Feeds;

const USAGE: &str =
    "usage: slopos-shell [--media-key <action> | --autohide on|off | --pin-defaults]";

/// A Dock that ran this long was healthy; its next failure is a first one.
const HEALTHY: Duration = Duration::from_secs(30);
/// Quick failures in a row before the Dock is left alone for a while.
const MAX_QUICK_FAILURES: u32 = 5;
/// How long it is then left alone. Matches the session's own policy.
const COOLDOWN: Duration = Duration::from_secs(300);

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let arguments: Vec<String> = std::env::args().collect();
    if let Some(code) = run_command(&arguments) {
        std::process::exit(code);
    }
    if bar::another_is_running() {
        eprintln!("slopos-shell: Refusing to start a second SLOPOS shell on this session bus");
        return;
    }
    let (bar_slot, dock_slot) = (WakeSlot::default(), WakeSlot::default());
    signals::install(vec![bar_slot.clone(), dock_slot.clone()]);
    let feeds = Feeds::new(apps::installed());
    if let Err(error) = windows::watch(feeds.clone()) {
        log::warn!("the shell cannot follow windows: {error}");
    }
    if std::env::var_os("SLOPOS_NO_DOCK").is_none() {
        let feeds = feeds.clone();
        let spawned = std::thread::Builder::new()
            .name("dock".into())
            .spawn(move || keep_dock_running(|| dock::run(&feeds, &dock_slot)));
        if let Err(error) = spawned {
            log::error!("the Dock could not be started: {error}");
        }
    }
    if let Err(error) = bar::run(&feeds, bar_slot) {
        eprintln!("slopos-shell: {error}");
        std::process::exit(1);
    }
}

/// The one-off commands: each does its work and gives the exit code. `None`
/// means there was no command and the shell should start.
fn run_command(arguments: &[String]) -> Option<i32> {
    let fail = |message: String, code| {
        eprintln!("slopos-shell: {message}");
        Some(code)
    };
    match arguments.get(1).map(String::as_str) {
        None => None,
        Some("--autohide") => {
            let on = match arguments.get(2).map(String::as_str) {
                Some("on") => true,
                Some("off") => false,
                _ => return fail(USAGE.into(), 2),
            };
            if let Err(error) = dock_prefs::save_autohide(on) {
                return fail(format!("could not save the preference: {error}"), 1);
            }
            // The shell applies the value in its own time and does not answer,
            // so this reports what was sent, not what was applied.
            println!(
                "slopos-shell: Dock auto-hide {}; saved, and {} running shell(s) told",
                if on { "on" } else { "off" },
                signals::announce_dock_settings()
            );
            Some(0)
        }
        Some("--pin-defaults") => match dock::save_default_pins() {
            Ok(()) => Some(0),
            Err(error) => fail(format!("could not save the pins: {error}"), 1),
        },
        // The volume and brightness keys Openbox runs. The level changes here
        // and this exits; the running menu bar shows the overlay.
        Some(_) => match media_keys::parse_args(arguments.iter().cloned()) {
            media_keys::Request::None => fail(USAGE.into(), 2),
            media_keys::Request::Run(action) => match media_keys::run(action) {
                Ok(()) => Some(0),
                Err(error) => fail(error.to_string(), 1),
            },
            media_keys::Request::Invalid(message) => fail(message, 2),
        },
    }
}

/// Run the Dock for as long as the program lives, starting it again whenever it
/// ends: a lost X connection, a closed window or a panic.
fn keep_dock_running(run: impl Fn() -> Result<(), String>) {
    let mut failures = 0;
    loop {
        let started = Instant::now();
        // The Dock is dropped whole when it unwinds, and what it shares with the
        // menu bar is behind locks that tolerate a panic.
        let reason = match catch_unwind(AssertUnwindSafe(&run)) {
            Ok(Ok(())) => "was closed".to_owned(),
            Ok(Err(error)) => format!("stopped: {error}"),
            Err(_) => "crashed".to_owned(),
        };
        if started.elapsed() >= HEALTHY {
            failures = 0;
        }
        let delay = restart_delay(&mut failures);
        log::warn!("the Dock {reason}; starting it again in {delay:?}");
        std::thread::sleep(delay);
    }
}

/// How long to wait after one more failure. Quick failures wait longer each
/// time; after [`MAX_QUICK_FAILURES`] the Dock rests and the count starts over.
fn restart_delay(failures: &mut u32) -> Duration {
    *failures += 1;
    if *failures >= MAX_QUICK_FAILURES {
        *failures = 0;
        return COOLDOWN;
    }
    Duration::from_millis(250 << (*failures).min(4))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(rest: &[&str]) -> Vec<String> {
        std::iter::once("slopos-shell")
            .chain(rest.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn a_dock_that_keeps_failing_backs_off_then_rests_and_gets_new_attempts() {
        let mut failures = 0;
        let delays: Vec<Duration> = (0..6).map(|_| restart_delay(&mut failures)).collect();
        let millis = Duration::from_millis;
        assert_eq!(
            delays,
            [
                millis(500),
                millis(1000),
                millis(2000),
                millis(4000),
                COOLDOWN,
                millis(500)
            ]
        );
    }

    #[test]
    fn a_dock_that_panics_is_started_again_and_the_program_lives_on() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let (sender, receiver) = std::sync::mpsc::channel();
        let runs = AtomicU32::new(0);
        std::thread::spawn(move || {
            keep_dock_running(|| {
                let run = runs.fetch_add(1, Ordering::SeqCst);
                sender.send(run).unwrap();
                assert_ne!(run, 0, "the first Dock crashes on purpose");
                loop {
                    std::thread::park();
                }
            })
        });
        let wait = Duration::from_secs(10);
        assert_eq!(receiver.recv_timeout(wait), Ok(0));
        assert_eq!(receiver.recv_timeout(wait), Ok(1));
    }

    #[test]
    fn no_argument_starts_the_shell_and_a_bad_one_does_not() {
        assert_eq!(run_command(&arguments(&[])), None);
        assert_eq!(run_command(&arguments(&["--autohide"])), Some(2));
        assert_eq!(run_command(&arguments(&["--autohide", "maybe"])), Some(2));
        assert_eq!(run_command(&arguments(&["--nonsense"])), Some(2));
        assert_eq!(
            run_command(&arguments(&["--media-key", "nonsense"])),
            Some(2)
        );
    }
}
