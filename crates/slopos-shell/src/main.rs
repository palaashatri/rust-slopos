//! SLOPOS shell: the menu bar, the Dock and the desktop, in one program.
//!
//! Each surface has its own window, X connection and event loop, so a slow
//! moment in one never freezes the others. They share what would otherwise be
//! kept twice: the installed applications ([`apps`]), the open windows
//! ([`windows`]), the signals ([`signals`]) and the toolkit's fonts.
//!
//! The menu bar runs on the main thread and the program lives as long as it
//! does. The Dock and the desktop each run on a thread of their own: if one
//! fails, only that one is started again. If the menu bar fails, the program
//! ends and `slopos-session` starts it again, Dock and desktop included.

mod apps;
mod bar;
mod desktop;
mod dock;
mod restart;
mod signals;
mod wake;
mod windows;

use slopos_core::dock_prefs;

use bar::media_keys;
use wake::WakeSlot;
use windows::Feeds;

const USAGE: &str =
    "usage: slopos-shell [--media-key <action> | --autohide on|off | --pin-defaults]";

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
        beside_the_bar("dock", "the Dock", move || dock::run(&feeds, &dock_slot));
    }
    if std::env::var_os("SLOPOS_NO_DESKTOP").is_none() {
        beside_the_bar("desktop", "the desktop", desktop::run);
    }
    if let Err(error) = bar::run(&feeds, bar_slot) {
        eprintln!("slopos-shell: {error}");
        std::process::exit(1);
    }
}

/// Run a surface on a thread of its own, starting it again whenever it ends.
fn beside_the_bar(
    thread: &str,
    name: &'static str,
    run: impl Fn() -> Result<(), String> + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name(thread.into())
        .spawn(move || restart::keep_running(name, run));
    if let Err(error) = spawned {
        log::error!("{name} could not be started: {error}");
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
