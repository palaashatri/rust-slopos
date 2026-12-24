//! Waiting for the window manager before the shell maps its windows.
//!
//! Openbox claims the screen early in its start-up, and a window mapped before
//! its main loop runs can sit in its event queue until something else arrives.
//! In the live image nothing else did, so the shell stayed invisible.

use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, WindowClass,
};
use x11rb::protocol::Event;

/// How long to leave a request unanswered before sending it again. A request
/// sent before the manager is listening is lost, and one sent before its main
/// loop runs is only read when the next one arrives.
const RESEND: Duration = Duration::from_millis(100);

/// Wait until the window manager answers on `$DISPLAY`, at most `limit`.
/// `Ok(false)` means it did not.
///
/// The question is `_NET_REQUEST_FRAME_EXTENTS` for a window that is never
/// mapped. Openbox answers it from its main loop, after everything queued
/// ahead of it.
pub fn wait(limit: Duration) -> Result<bool, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + limit;
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let atom = |name: &[u8]| -> Result<u32, Box<dyn std::error::Error>> {
        Ok(conn.intern_atom(false, name)?.reply()?.atom)
    };
    let request = atom(b"_NET_REQUEST_FRAME_EXTENTS")?;
    let extents = atom(b"_NET_FRAME_EXTENTS")?;
    let probe = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        probe,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    let mut send_at = Instant::now();
    loop {
        while let Some(event) = conn.poll_for_event()? {
            if matches!(event, Event::PropertyNotify(change)
                if change.window == probe && change.atom == extents)
            {
                return Ok(true);
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        if now >= send_at {
            conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ClientMessageEvent::new(32, probe, request, [0_u32; 5]),
            )?;
            conn.flush()?;
            send_at = now + RESEND;
        }
        // Sleep until the server has something, or the next send is due.
        let mut fd = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = send_at
            .min(deadline)
            .saturating_duration_since(now)
            .as_millis();
        // SAFETY: one valid pollfd for the connection's open descriptor. An
        // interrupted or failed wait only brings the next look forward.
        unsafe { libc::poll(&mut fd, 1, millis as libc::c_int + 1) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
    use std::time::Instant;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ConnectionExt, EventMask, PropMode,
    };
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    /// The screen, for one test at a time: only one client may manage it.
    fn screen() -> MutexGuard<'static, ()> {
        static SCREEN: Mutex<()> = Mutex::new(());
        /// Never closed. A server resets when its last client leaves, and a
        /// client arriving just then, the next test's, is cut off.
        static KEEPER: OnceLock<RustConnection> = OnceLock::new();
        let guard = SCREEN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        KEEPER.get_or_init(|| {
            x11rb::connect(None)
                .expect("needs an X server in $DISPLAY")
                .0
        });
        guard
    }

    /// A stand-in window manager that owns the screen and, like Openbox while it
    /// starts, leaves the first `ignored` requests unanswered. The flag says
    /// whether it has answered one.
    fn manager(ignored: usize) -> Arc<AtomicBool> {
        let (conn, screen) = x11rb::connect(None).expect("needs an X server in $DISPLAY");
        let root = conn.setup().roots[screen].root;
        let atom = |name: &str| {
            conn.intern_atom(false, name.as_bytes())
                .unwrap()
                .reply()
                .unwrap()
                .atom
        };
        let request = atom("_NET_REQUEST_FRAME_EXTENTS");
        let extents = atom("_NET_FRAME_EXTENTS");
        let redirect =
            ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_REDIRECT);
        conn.change_window_attributes(root, &redirect)
            .unwrap()
            .check()
            .expect("another window manager is running");
        let answered = Arc::new(AtomicBool::new(false));
        let flag = answered.clone();
        // Ends with the X server; the screen is released when it is dropped.
        std::thread::spawn(move || {
            let mut seen = 0;
            while let Ok(event) = conn.wait_for_event() {
                let Event::ClientMessage(message) = event else {
                    continue;
                };
                if message.type_ != request {
                    continue;
                }
                seen += 1;
                if seen <= ignored {
                    continue;
                }
                flag.store(true, Ordering::SeqCst);
                // Checked, so the server has it before this connection goes.
                if let Ok(cookie) = conn.change_property32(
                    PropMode::REPLACE,
                    message.window,
                    extents,
                    AtomEnum::CARDINAL,
                    &[1, 1, 18, 1],
                ) {
                    let _ = cookie.check();
                }
                break;
            }
        });
        answered
    }

    #[test]
    #[ignore = "needs an X server with no window manager; CI runs it under xvfb-run"]
    fn a_manager_that_is_still_starting_is_asked_again() {
        let _screen = screen();
        let answered = manager(2);
        assert!(wait(Duration::from_secs(5)).unwrap());
        assert!(
            answered.load(Ordering::SeqCst),
            "it returned before an answer"
        );
    }

    #[test]
    #[ignore = "needs an X server with no window manager; CI runs it under xvfb-run"]
    fn with_no_window_manager_it_gives_up_at_the_limit() {
        let _screen = screen();
        let limit = Duration::from_millis(600);
        let start = Instant::now();
        assert!(!wait(limit).unwrap());
        assert!(start.elapsed() >= limit);
        assert!(start.elapsed() < limit + Duration::from_secs(2));
    }
}
