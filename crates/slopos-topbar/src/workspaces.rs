//! Workspaces (virtual desktops) as the top bar shows and switches them.
//!
//! The window manager owns the desktops. This module only reads what it
//! advertises (`_NET_NUMBER_OF_DESKTOPS`, `_NET_CURRENT_DESKTOP`,
//! `_NET_DESKTOP_NAMES`) and asks it, with EWMH client messages, to switch or
//! to move a window. A thread with its own X connection blocks on
//! `PropertyNotify` for the root window, so nothing runs while the desktop
//! does not change.

use std::sync::mpsc::{self, Receiver};
use std::thread;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt, EventMask, Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_NUMBER_OF_DESKTOPS,
        _NET_CURRENT_DESKTOP,
        _NET_DESKTOP_NAMES,
        _NET_WM_DESKTOP,
        UTF8_STRING,
    }
}

/// The most desktops the bar will show. A window manager that advertises more
/// is clamped, so a hostile or broken value cannot make the menu unbounded.
pub const MAX_DESKTOPS: u32 = 32;

/// The longest name kept for one desktop, in characters.
const MAX_NAME: usize = 40;

/// What the window manager advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desktops {
    /// How many desktops there are (1 to [`MAX_DESKTOPS`]).
    pub count: u32,
    /// The visible desktop, counted from 0 and always below `count`.
    pub current: u32,
    /// Names the window manager gave, in order; may be shorter than `count`.
    names: Vec<String>,
}

impl Desktops {
    /// Build from the raw property values. `count` is clamped to
    /// 1..=[`MAX_DESKTOPS`] and `current` to a desktop that exists.
    pub fn new(count: u32, current: u32, names: Vec<String>) -> Self {
        let count = count.clamp(1, MAX_DESKTOPS);
        Self {
            count,
            current: current.min(count - 1),
            names,
        }
    }

    /// The name of desktop `index` (from 0): the one the window manager gave,
    /// or "Desktop N" when it gave none or an empty one.
    pub fn name(&self, index: u32) -> String {
        match self.names.get(index as usize) {
            Some(name) if !name.trim().is_empty() => name.clone(),
            _ => format!("Desktop {}", index + 1),
        }
    }

    /// The text of the status item: the visible desktop's name.
    pub fn label(&self) -> String {
        self.name(self.current)
    }

    /// Whether switching is useful: with one desktop the bar shows nothing.
    pub fn is_plural(&self) -> bool {
        self.count > 1
    }
}

/// Split the `_NET_DESKTOP_NAMES` value: UTF-8 strings each ended by NUL. A
/// name that is not valid UTF-8 becomes empty (so it reads "Desktop N"), long
/// names are cut, and at most [`MAX_DESKTOPS`] are kept.
pub fn parse_names(bytes: &[u8]) -> Vec<String> {
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    if bytes.is_empty() {
        return Vec::new();
    }
    bytes
        .split(|byte| *byte == 0)
        .take(MAX_DESKTOPS as usize)
        .map(|part| {
            std::str::from_utf8(part)
                .map(|text| {
                    text.chars()
                        .filter(|c| !c.is_control())
                        .take(MAX_NAME)
                        .collect()
                })
                .unwrap_or_default()
        })
        .collect()
}

/// The data words of the EWMH `_NET_CURRENT_DESKTOP` request.
fn switch_data(index: u32) -> [u32; 5] {
    // Source indication 2: a pager.
    [index, 0, 2, 0, 0]
}

/// The data words of the EWMH `_NET_WM_DESKTOP` request.
fn move_data(index: u32) -> [u32; 5] {
    [index, 2, 0, 0, 0]
}

fn card(conn: &RustConnection, root: Window, atom: u32) -> Option<u32> {
    conn.get_property(false, root, atom, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()
}

fn read(conn: &RustConnection, root: Window, atoms: &Atoms) -> Option<Desktops> {
    let count = card(conn, root, atoms._NET_NUMBER_OF_DESKTOPS)?;
    let current = card(conn, root, atoms._NET_CURRENT_DESKTOP).unwrap_or(0);
    let names = conn
        .get_property(
            false,
            root,
            atoms._NET_DESKTOP_NAMES,
            atoms.UTF8_STRING,
            0,
            1024,
        )
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| parse_names(&reply.value))
        .unwrap_or_default();
    Some(Desktops::new(count, current, names))
}

/// Watch the desktops; the receiver gets the state at once when the window
/// manager already advertises it, and a new one whenever it changes. The
/// session starts the shell before Openbox may have published its desktops,
/// so the watcher keeps waiting and delivers the first state when it appears.
/// `wake` runs after each update. `None` only when there is no X connection.
pub fn watch(wake: impl Fn() + Send + 'static) -> Option<Receiver<Desktops>> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    let atoms = Atoms::new(&conn).ok()?.reply().ok()?;
    // Subscribe before the first read, so a change between the two is seen.
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .ok()?;
    conn.flush().ok()?;
    let first = read(&conn, root, &atoms);
    let (sender, receiver) = mpsc::channel();
    if let Some(first) = &first {
        sender.send(first.clone()).ok()?;
    }
    thread::Builder::new()
        .name("topbar-workspaces".into())
        .spawn(move || {
            let mut last = first;
            loop {
                match conn.wait_for_event() {
                    Ok(Event::PropertyNotify(event))
                        if event.atom == atoms._NET_NUMBER_OF_DESKTOPS
                            || event.atom == atoms._NET_CURRENT_DESKTOP
                            || event.atom == atoms._NET_DESKTOP_NAMES =>
                    {
                        if let Some(now) = read(&conn, root, &atoms) {
                            if last.as_ref() != Some(&now) {
                                last = Some(now.clone());
                                if sender.send(now).is_err() {
                                    return;
                                }
                                wake();
                            }
                        }
                    }
                    Ok(_) => {}
                    // The X connection is gone; the session is ending.
                    Err(_) => return,
                }
            }
        })
        .ok()?;
    Some(receiver)
}

fn send(kind: impl Fn(&Atoms) -> u32, window: impl Fn(Window) -> Window, data: [u32; 5]) {
    let Ok((conn, screen)) = x11rb::connect(None) else {
        return;
    };
    let root = conn.setup().roots[screen].root;
    let Some(atoms) = Atoms::new(&conn).ok().and_then(|c| c.reply().ok()) else {
        return;
    };
    let message = ClientMessageEvent::new(32, window(root), kind(&atoms), data);
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        message,
    );
    // A round trip: the server has handled the request before the connection
    // closes.
    let _ = conn.get_input_focus().map(|cookie| cookie.reply());
    let _ = conn.flush();
}

/// Ask the window manager to show desktop `index` (from 0).
pub fn switch_to(index: u32) {
    send(|a| a._NET_CURRENT_DESKTOP, |root| root, switch_data(index));
}

/// Ask the window manager to move `window` to desktop `index` (from 0).
pub fn move_window(window: Window, index: u32) {
    send(|a| a._NET_WM_DESKTOP, |_| window, move_data(index));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_read_from_nul_separated_utf8() {
        assert_eq!(
            parse_names(b"Mail\0Code\0\xC3\x9Cber\0"),
            vec!["Mail", "Code", "Über"]
        );
        assert!(parse_names(b"").is_empty());
        assert!(parse_names(b"\0").is_empty() || parse_names(b"\0") == vec![String::new()]);
    }

    #[test]
    fn a_bad_name_reads_as_the_numbered_default() {
        let desktops = Desktops::new(3, 0, parse_names(b"Work\0\xFF\xFE\0\0"));
        assert_eq!(desktops.name(0), "Work");
        assert_eq!(desktops.name(1), "Desktop 2", "invalid UTF-8 is dropped");
        assert_eq!(desktops.name(2), "Desktop 3", "an empty name is replaced");
        assert_eq!(desktops.name(9), "Desktop 10", "a missing name is numbered");
    }

    #[test]
    fn names_are_bounded_and_stripped_of_control_characters() {
        let long = "x".repeat(500);
        let mut raw = long.into_bytes();
        raw.extend_from_slice(b"\0a\x07b\0");
        let names = parse_names(&raw);
        assert_eq!(names[0].chars().count(), MAX_NAME);
        assert_eq!(names[1], "ab");
        let many = [b'a', 0].repeat(200);
        assert_eq!(parse_names(&many).len(), MAX_DESKTOPS as usize);
    }

    #[test]
    fn the_current_desktop_is_always_one_that_exists() {
        let desktops = Desktops::new(4, 99, Vec::new());
        assert_eq!(desktops.current, 3);
        assert_eq!(Desktops::new(0, 0, Vec::new()).count, 1);
        assert_eq!(Desktops::new(u32::MAX, 0, Vec::new()).count, MAX_DESKTOPS);
    }

    #[test]
    fn the_item_is_shown_only_when_there_is_something_to_switch_to() {
        assert!(!Desktops::new(1, 0, Vec::new()).is_plural());
        assert!(Desktops::new(2, 0, Vec::new()).is_plural());
        assert_eq!(Desktops::new(4, 1, Vec::new()).label(), "Desktop 2");
    }

    #[test]
    fn requests_carry_the_index_and_a_pager_source() {
        assert_eq!(switch_data(2), [2, 0, 2, 0, 0]);
        assert_eq!(move_data(3), [3, 2, 0, 0, 0]);
    }

    /// Runs only under a real window manager: `scripts/qa/workspaces.sh`
    /// starts Xvfb and Openbox with the shipped `rc.xml`, then this test.
    #[test]
    #[ignore = "needs an X server running Openbox; see scripts/qa/workspaces.sh"]
    fn live_switch_and_move_through_the_window_manager() {
        use std::time::Duration;
        use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};
        use x11rb::COPY_DEPTH_FROM_PARENT;

        let updates = watch(|| {}).expect("the window manager advertises desktops");
        let first = updates.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first.count, 4, "the shipped rc.xml has four desktops");
        assert_eq!(first.name(1), "Desktop 2");

        switch_to(2);
        let now = updates.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(now.current, 2, "the window manager switched");

        // A window on the visible desktop, moved to desktop 3.
        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id().unwrap();
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            100,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .unwrap();
        conn.map_window(window).unwrap();
        conn.flush().unwrap();
        let atoms = Atoms::new(&conn).unwrap().reply().unwrap();
        let wait_for = |want: u32| {
            for _ in 0..100 {
                if card(&conn, window, atoms._NET_WM_DESKTOP) == Some(want) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        };
        assert!(wait_for(2), "a new window is put on the visible desktop");
        move_window(window, 3);
        assert!(wait_for(3), "the window manager moved the window");
    }
}
