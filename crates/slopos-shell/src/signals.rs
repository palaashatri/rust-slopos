//! Signals other programs send the shell.
//!
//! - `SIGUSR1`: open Find Applications (Openbox sends it for Super+Space).
//! - `SIGUSR2`: open the System menu.
//! - `SIGHUP`: read the Dock's saved settings again (`slopos-shell --autohide`).
//!
//! A handler only sets a flag and writes a byte to a pipe. A thread blocked on
//! the pipe wakes both surfaces, and each takes the flags that are its own.

use std::io::Read;
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use slopos_core::dock_prefs::CHANGED_SIGNAL as DOCK_SETTINGS;

use crate::wake::WakeSlot;

static WANT_LAUNCHER: AtomicBool = AtomicBool::new(false);
static WANT_SYSTEM_MENU: AtomicBool = AtomicBool::new(false);
static WANT_DOCK_SETTINGS: AtomicBool = AtomicBool::new(false);
static PIPE: AtomicI32 = AtomicI32::new(-1);

/// Whether Find Applications was asked for since the last call.
pub fn take_launcher() -> bool {
    WANT_LAUNCHER.swap(false, Ordering::SeqCst)
}

/// Whether the System menu was asked for since the last call.
pub fn take_system_menu() -> bool {
    WANT_SYSTEM_MENU.swap(false, Ordering::SeqCst)
}

/// Whether the Dock's settings were saved by another process since the last call.
pub fn take_dock_settings() -> bool {
    WANT_DOCK_SETTINGS.swap(false, Ordering::SeqCst)
}

extern "C" fn on_signal(signal: libc::c_int) {
    match signal {
        libc::SIGUSR1 => WANT_LAUNCHER.store(true, Ordering::SeqCst),
        libc::SIGUSR2 => WANT_SYSTEM_MENU.store(true, Ordering::SeqCst),
        DOCK_SETTINGS => WANT_DOCK_SETTINGS.store(true, Ordering::SeqCst),
        _ => {}
    }
    let fd = PIPE.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; the buffer is static.
        unsafe {
            libc::write(fd, [1u8].as_ptr().cast(), 1);
        }
    }
}

/// Handle the signals above for the rest of the process's life.
pub fn install(surfaces: Vec<WakeSlot>) {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills two descriptors on success.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        log::warn!("signals are not handled: no pipe");
        return;
    }
    // Non-blocking on the writing side, so a full pipe makes the handler drop
    // the byte instead of blocking inside the signal.
    // SAFETY: fcntl(2) on a descriptor we just created.
    unsafe {
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    PIPE.store(fds[1], Ordering::SeqCst);
    // SAFETY: we own fds[0] from here on.
    let mut reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let spawned = std::thread::Builder::new()
        .name("shell-signals".into())
        .spawn(move || {
            let mut byte = [0u8; 1];
            while reader.read(&mut byte).is_ok_and(|n| n > 0) {
                surfaces.iter().for_each(WakeSlot::wake);
            }
        });
    if let Err(error) = spawned {
        log::warn!("signals are noticed late: {error}");
    }
    for signal in [libc::SIGUSR1, libc::SIGUSR2, DOCK_SETTINGS] {
        // SAFETY: installing a handler that only touches atomics and write(2).
        unsafe {
            libc::signal(
                signal,
                on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_request_is_taken_once_and_by_its_own_surface() {
        on_signal(DOCK_SETTINGS);
        assert!(!take_launcher() && !take_system_menu());
        assert!(take_dock_settings());
        assert!(!take_dock_settings());
        on_signal(libc::SIGUSR1);
        assert!(take_launcher() && !take_launcher());
        on_signal(libc::SIGUSR2);
        assert!(take_system_menu() && !take_system_menu());
    }
}
