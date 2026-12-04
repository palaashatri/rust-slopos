//! Drag and drop between windows of different programs: the X Drag-and-Drop
//! protocol (XDND version 5) for lists of files (`text/uri-list`).
//!
//! The wire format and the decisions are plain functions and a small state
//! machine here, tested without an X server; [`super::x11`] feeds it events
//! and sends what it asks for. Two roles:
//!
//! * **Target** — a window opted in with
//!   [`super::WindowOptions::accept_file_drops`] announces `XdndAware`, answers
//!   the source's position messages with "accept" for file lists, reads the
//!   list when the drop arrives and reports it as [`Event::FilesDropped`].
//! * **Source** — an app calls [`super::Control::start_file_drag`] while a
//!   pointer button is held. The host follows the pointer, offers the list to
//!   the XDND-aware window under it and, on release over one that accepted,
//!   sends the drop and serves the list. The app learns the outcome with
//!   [`Event::FileDragFinished`].
//!
//! Only plain `file://` URIs of this machine are accepted; anything else in a
//! list is dropped, and the list is bounded.

use std::path::{Path, PathBuf};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, PropMode, SelectionNotifyEvent,
    SelectionRequestEvent, Window, CLIENT_MESSAGE_EVENT, SELECTION_NOTIFY_EVENT,
};
use x11rb::wrapper::ConnectionExt as _;

use super::x11::PlatformError;
use crate::event::{DropAction, Event};

x11rb::atom_manager! {
    pub DndAtoms: DndAtomsCookie {
        XdndAware,
        XdndEnter,
        XdndPosition,
        XdndStatus,
        XdndLeave,
        XdndDrop,
        XdndFinished,
        XdndSelection,
        XdndTypeList,
        XdndActionCopy,
        XdndActionMove,
        TARGETS,
        UriList: b"text/uri-list",
        SLOPOS_DROP,
    }
}

/// The protocol version this host speaks.
pub const VERSION: u32 = 5;
/// The oldest source version a target takes (the one with `XdndTypeList`).
const MIN_VERSION: u32 = 3;
/// Most paths one drop may carry, and the largest list read from a source.
pub const MAX_PATHS: usize = 4096;
const MAX_LIST_BYTES: usize = 1024 * 1024;

// ----- the URI list ----------------------------------------------------------

/// A `text/uri-list` for `paths`: one percent-encoded `file://` URI per line,
/// CRLF terminated (RFC 2483). Relative paths are skipped.
pub fn build_uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths.iter().take(MAX_PATHS) {
        let bytes = path_bytes(path);
        if bytes.first() != Some(&b'/') {
            continue;
        }
        out.extend_from_slice(b"file://");
        for &byte in &bytes {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
                out.push(byte);
            } else {
                out.extend_from_slice(format!("%{byte:02X}").as_bytes());
            }
        }
        out.extend_from_slice(b"\r\n");
    }
    out
}

fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

/// The local paths in a `text/uri-list`. Comments, blank lines, other schemes,
/// other hosts, bad escapes and paths with NUL are skipped; at most
/// [`MAX_PATHS`] are returned and duplicates are kept out.
pub fn parse_uri_list(bytes: &[u8]) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut paths: Vec<PathBuf> = Vec::new();
    for line in bytes.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(rest) = line.strip_prefix(b"file://") else {
            continue;
        };
        // An empty host or "localhost" is this machine; anything else is not.
        let path = match rest.iter().position(|&b| b == b'/') {
            Some(0) => rest,
            Some(at) if &rest[..at] == b"localhost" => &rest[at..],
            _ => continue,
        };
        let Some(decoded) = percent_decode(path) else {
            continue;
        };
        if decoded.contains(&0) {
            continue;
        }
        let path = PathBuf::from(std::ffi::OsString::from_vec(decoded));
        if !paths.contains(&path) {
            paths.push(path);
        }
        if paths.len() >= MAX_PATHS {
            break;
        }
    }
    paths
}

fn percent_decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            let value = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
            out.push(value);
            i += 3;
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    Some(out)
}

// ----- message layouts -------------------------------------------------------

/// What an `XdndEnter` carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enter {
    pub source: Window,
    pub version: u32,
    /// The first three offered types; more are in the source's `XdndTypeList`.
    pub types: [Atom; 3],
    pub has_type_list: bool,
}

pub fn parse_enter(data: [u32; 5]) -> Enter {
    Enter {
        source: data[0],
        version: data[1] >> 24,
        types: [data[2], data[3], data[4]],
        has_type_list: data[1] & 1 != 0,
    }
}

pub fn enter_message(source: Window, version: u32, first_type: Atom) -> [u32; 5] {
    [source, version << 24, first_type, 0, 0]
}

/// What an `XdndPosition` carries: root coordinates, the time and the action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub source: Window,
    pub x: i16,
    pub y: i16,
    pub time: u32,
    pub action: Atom,
}

pub fn parse_position(data: [u32; 5]) -> Position {
    Position {
        source: data[0],
        x: (data[2] >> 16) as i16,
        y: (data[2] & 0xFFFF) as i16,
        time: data[3],
        action: data[4],
    }
}

pub fn position_message(source: Window, x: i16, y: i16, time: u32, action: Atom) -> [u32; 5] {
    [
        source,
        0,
        (u32::from(x as u16) << 16) | u32::from(y as u16),
        time,
        action,
    ]
}

/// `XdndStatus`: whether the target accepts at the last position, and what it
/// would do. The empty rectangle asks for a position message on every move.
pub fn status_message(target: Window, accept: bool, action: Atom) -> [u32; 5] {
    [
        target,
        u32::from(accept),
        0,
        0,
        if accept { action } else { 0 },
    ]
}

/// `XdndFinished` (version 5): whether the drop was used, and the action done.
pub fn finished_message(target: Window, accepted: bool, action: Atom) -> [u32; 5] {
    [
        target,
        u32::from(accepted),
        if accepted { action } else { 0 },
        0,
        0,
    ]
}

// ----- the host's state ---------------------------------------------------------

/// A drop being received.
struct Incoming {
    source: Window,
    version: u32,
    /// The source offers `text/uri-list`.
    offers_files: bool,
    /// The last position, in device pixels of this window.
    at: (i32, i32),
    action: DropAction,
    time: u32,
}

/// A drag this window started.
struct Outgoing {
    uris: Vec<u8>,
    action: DropAction,
    /// The aware window the pointer is over, and its version.
    over: Option<Over>,
    /// A drop was sent; waiting for `XdndFinished`.
    dropped: bool,
    /// The button went up while the target's answer was still on its way;
    /// the time of the release. The answer decides.
    released: Option<u32>,
}

struct Over {
    window: Window,
    accepted: bool,
    /// A position message is in flight; the next waits for its status.
    waiting: bool,
    /// The latest root position and its time, sent once the status arrives.
    latest: (i16, i16, u32),
    /// The position the last message carried.
    sent: (i16, i16),
}

/// Drag and drop state for one window.
pub struct Dnd {
    atoms: DndAtoms,
    window: Window,
    root: Window,
    accept_drops: bool,
    incoming: Option<Incoming>,
    outgoing: Option<Outgoing>,
}

impl Dnd {
    pub fn new(
        conn: &impl Connection,
        window: Window,
        root: Window,
        accept_drops: bool,
    ) -> Result<Self, PlatformError> {
        let atoms = DndAtoms::new(conn)?.reply()?;
        if accept_drops {
            conn.change_property32(
                PropMode::REPLACE,
                window,
                atoms.XdndAware,
                AtomEnum::ATOM,
                &[VERSION],
            )?;
        }
        Ok(Self {
            atoms,
            window,
            root,
            accept_drops,
            incoming: None,
            outgoing: None,
        })
    }

    /// True for the XDND message types this window handles.
    pub fn handles(&self, kind: Atom) -> bool {
        let a = &self.atoms;
        [
            a.XdndEnter,
            a.XdndPosition,
            a.XdndLeave,
            a.XdndDrop,
            a.XdndStatus,
            a.XdndFinished,
        ]
        .contains(&kind)
    }

    /// True when `notify` answers this window's request for a dropped list.
    pub fn is_drop_notify(&self, notify: &SelectionNotifyEvent) -> bool {
        notify.requestor == self.window && notify.property == self.atoms.SLOPOS_DROP
    }

    /// True while this window is dragging files out.
    pub fn dragging(&self) -> bool {
        self.outgoing.is_some()
    }

    fn send(
        &self,
        conn: &impl Connection,
        to: Window,
        kind: Atom,
        data: [u32; 5],
    ) -> Result<(), PlatformError> {
        let event = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: to,
            type_: kind,
            data: data.into(),
        };
        conn.send_event(false, to, EventMask::NO_EVENT, event)?;
        Ok(())
    }

    fn atom_of(&self, action: DropAction) -> Atom {
        match action {
            DropAction::Copy => self.atoms.XdndActionCopy,
            DropAction::Move => self.atoms.XdndActionMove,
        }
    }

    // ----- target ----------------------------------------------------------------

    /// Take an XDND client message addressed to this window. Returns an event
    /// for the app when one is due (an unrelated message returns `None`).
    pub fn client_message(
        &mut self,
        conn: &impl Connection,
        message: &ClientMessageEvent,
        factor: u32,
    ) -> Result<Option<Event>, PlatformError> {
        let kind = message.type_;
        let a = &self.atoms;
        if message.format != 32 {
            return Ok(None);
        }
        let data = message.data.as_data32();
        if self.accept_drops && kind == a.XdndEnter {
            let enter = parse_enter(data);
            if enter.version < MIN_VERSION || enter.version > VERSION + 1_000 {
                self.incoming = None;
                return Ok(None);
            }
            let mut offers = enter.types.contains(&a.UriList);
            if enter.has_type_list && !offers {
                offers = self.type_list(conn, enter.source)?.contains(&a.UriList);
            }
            self.incoming = Some(Incoming {
                source: enter.source,
                version: enter.version.min(VERSION),
                offers_files: offers,
                at: (0, 0),
                action: DropAction::Copy,
                time: x11rb::CURRENT_TIME,
            });
        } else if self.accept_drops && kind == a.XdndPosition {
            let position = parse_position(data);
            let accept_atom = self.atoms.XdndActionCopy;
            let Some(incoming) = self.incoming.as_mut() else {
                return Ok(None);
            };
            if incoming.source != position.source {
                return Ok(None);
            }
            let reply = conn
                .translate_coordinates(self.root, self.window, position.x, position.y)?
                .reply()?;
            incoming.at = (i32::from(reply.dst_x), i32::from(reply.dst_y));
            incoming.time = position.time;
            incoming.action = if position.action == self.atoms.XdndActionMove {
                DropAction::Move
            } else {
                DropAction::Copy
            };
            let (source, accept) = (incoming.source, incoming.offers_files);
            let action = match incoming.action {
                DropAction::Move => self.atoms.XdndActionMove,
                DropAction::Copy => accept_atom,
            };
            let status = self.atoms.XdndStatus;
            self.send(
                conn,
                source,
                status,
                status_message(self.window, accept, action),
            )?;
            let at = self.incoming.as_ref().map(|i| i.at).unwrap_or_default();
            return Ok(accept.then_some(Event::FileDragOver {
                x: at.0 / factor.max(1) as i32,
                y: at.1 / factor.max(1) as i32,
            }));
        } else if self.accept_drops && kind == a.XdndLeave {
            if self.incoming.take().is_some() {
                return Ok(Some(Event::FileDragLeft));
            }
        } else if self.accept_drops && kind == a.XdndDrop {
            let Some(incoming) = self.incoming.as_ref() else {
                return Ok(None);
            };
            if incoming.source != data[0] {
                return Ok(None);
            }
            if !incoming.offers_files {
                self.refuse_drop(conn)?;
                return Ok(Some(Event::FileDragLeft));
            }
            let time = if incoming.version >= 1 && data[2] != 0 {
                data[2]
            } else {
                incoming.time
            };
            conn.convert_selection(
                self.window,
                self.atoms.XdndSelection,
                self.atoms.UriList,
                self.atoms.SLOPOS_DROP,
                time,
            )?;
        } else if kind == a.XdndStatus {
            return Ok(self
                .status(conn, data)?
                .map(|delivered| Event::FileDragFinished { delivered }));
        } else if kind == a.XdndFinished && self.outgoing.as_ref().is_some_and(|o| o.dropped) {
            self.outgoing = None;
        }
        Ok(None)
    }

    fn type_list(
        &self,
        conn: &impl Connection,
        source: Window,
    ) -> Result<Vec<Atom>, PlatformError> {
        let reply = conn
            .get_property(
                false,
                source,
                self.atoms.XdndTypeList,
                AtomEnum::ATOM,
                0,
                256,
            )?
            .reply()?;
        Ok(reply.value32().map(Iterator::collect).unwrap_or_default())
    }

    fn refuse_drop(&mut self, conn: &impl Connection) -> Result<(), PlatformError> {
        if let Some(incoming) = self.incoming.take() {
            if incoming.version >= 2 {
                self.send(
                    conn,
                    incoming.source,
                    self.atoms.XdndFinished,
                    finished_message(self.window, false, 0),
                )?;
            }
        }
        Ok(())
    }

    /// The dropped list arrived (`SelectionNotify` for the drop property).
    pub fn drop_data(
        &mut self,
        conn: &impl Connection,
        notify: &SelectionNotifyEvent,
        factor: u32,
    ) -> Result<Option<Event>, PlatformError> {
        if notify.requestor != self.window || notify.property != self.atoms.SLOPOS_DROP {
            return Ok(None);
        }
        let Some(incoming) = self.incoming.take() else {
            return Ok(None);
        };
        let reply = conn
            .get_property(
                true,
                self.window,
                self.atoms.SLOPOS_DROP,
                AtomEnum::ANY,
                0,
                (MAX_LIST_BYTES / 4) as u32,
            )?
            .reply()?;
        let paths = if reply.format == 8 && reply.bytes_after == 0 {
            parse_uri_list(&reply.value)
        } else {
            Vec::new()
        };
        let accepted = !paths.is_empty();
        if incoming.version >= 2 {
            self.send(
                conn,
                incoming.source,
                self.atoms.XdndFinished,
                finished_message(self.window, accepted, self.atom_of(incoming.action)),
            )?;
        }
        Ok(accepted.then(|| Event::FilesDropped {
            paths,
            x: incoming.at.0 / factor.max(1) as i32,
            y: incoming.at.1 / factor.max(1) as i32,
            action: incoming.action,
        }))
    }

    // ----- source ----------------------------------------------------------------

    /// Start offering `paths`. The pointer is already held by this window
    /// (a button is down), so its motion keeps arriving here.
    pub fn start(
        &mut self,
        conn: &impl Connection,
        paths: &[PathBuf],
        action: DropAction,
    ) -> Result<(), PlatformError> {
        let uris = build_uri_list(paths);
        if uris.is_empty() || self.outgoing.is_some() {
            return Ok(());
        }
        conn.set_selection_owner(self.window, self.atoms.XdndSelection, x11rb::CURRENT_TIME)?;
        self.outgoing = Some(Outgoing {
            uris,
            action,
            over: None,
            dropped: false,
            released: None,
        });
        Ok(())
    }

    /// The pointer moved to root position (`x`, `y`) with `time`.
    pub fn motion(
        &mut self,
        conn: &impl Connection,
        x: i16,
        y: i16,
        time: u32,
    ) -> Result<(), PlatformError> {
        let Some(outgoing) = self.outgoing.as_ref() else {
            return Ok(());
        };
        if outgoing.dropped || outgoing.released.is_some() {
            return Ok(());
        }
        let found = self.aware_window_at(conn, x, y)?;
        let current = outgoing.over.as_ref().map(|over| over.window);
        if current != found.map(|(window, _)| window) {
            self.leave(conn)?;
            if let Some((window, version)) = found {
                self.send(
                    conn,
                    window,
                    self.atoms.XdndEnter,
                    enter_message(self.window, version, self.atoms.UriList),
                )?;
                if let Some(outgoing) = self.outgoing.as_mut() {
                    outgoing.over = Some(Over {
                        window,
                        accepted: false,
                        waiting: false,
                        latest: (x, y, time),
                        sent: (i16::MIN, i16::MIN),
                    });
                }
            }
        }
        if let Some(over) = self.outgoing.as_mut().and_then(|o| o.over.as_mut()) {
            over.latest = (x, y, time);
        }
        self.send_position(conn)
    }

    /// Send the latest position unless one is still unanswered.
    fn send_position(&mut self, conn: &impl Connection) -> Result<(), PlatformError> {
        let Some(action) = self.outgoing.as_ref().map(|o| self.atom_of(o.action)) else {
            return Ok(());
        };
        let Some(over) = self.outgoing.as_mut().and_then(|o| o.over.as_mut()) else {
            return Ok(());
        };
        let (x, y, time) = over.latest;
        if over.waiting || over.sent == (x, y) {
            return Ok(());
        }
        over.waiting = true;
        over.sent = (x, y);
        let target = over.window;
        self.send(
            conn,
            target,
            self.atoms.XdndPosition,
            position_message(self.window, x, y, time, action),
        )
    }

    /// The target answered a position message. `Some(delivered)` when that
    /// answer settled a release that was waiting for it.
    fn status(
        &mut self,
        conn: &impl Connection,
        data: [u32; 5],
    ) -> Result<Option<bool>, PlatformError> {
        let Some(over) = self.outgoing.as_mut().and_then(|o| o.over.as_mut()) else {
            return Ok(None);
        };
        if data[0] != over.window {
            return Ok(None);
        }
        over.accepted = data[1] & 1 != 0;
        over.waiting = false;
        if let Some(time) = self.outgoing.as_ref().and_then(|o| o.released) {
            return self.finish_release(conn, time).map(Some);
        }
        // The pointer may have moved on while the answer was on its way.
        self.send_position(conn)?;
        Ok(None)
    }

    /// Tell the window the pointer left, if one was entered.
    fn leave(&mut self, conn: &impl Connection) -> Result<(), PlatformError> {
        if let Some(over) = self.outgoing.as_mut().and_then(|o| o.over.take()) {
            self.send(
                conn,
                over.window,
                self.atoms.XdndLeave,
                [self.window, 0, 0, 0, 0],
            )?;
        }
        Ok(())
    }

    /// The button was released. A window that accepted gets the drop; with no
    /// answer yet the release waits for it (see [`Self::abandon`] for the
    /// bound). Returns `Some(delivered)` when the drag is settled now.
    pub fn release(
        &mut self,
        conn: &impl Connection,
        time: u32,
    ) -> Result<Option<bool>, PlatformError> {
        let Some(outgoing) = self.outgoing.as_mut() else {
            return Ok(None);
        };
        if outgoing.dropped || outgoing.released.is_some() {
            return Ok(None);
        }
        if outgoing.over.as_ref().is_some_and(|over| over.waiting) {
            outgoing.released = Some(time);
            return Ok(None);
        }
        self.finish_release(conn, time).map(Some)
    }

    fn finish_release(&mut self, conn: &impl Connection, time: u32) -> Result<bool, PlatformError> {
        let accepted = self
            .outgoing
            .as_ref()
            .and_then(|o| o.over.as_ref())
            .filter(|over| over.accepted)
            .map(|over| over.window);
        match accepted {
            Some(window) => {
                self.send(
                    conn,
                    window,
                    self.atoms.XdndDrop,
                    [self.window, 0, time, 0, 0],
                )?;
                if let Some(outgoing) = self.outgoing.as_mut() {
                    outgoing.dropped = true;
                    outgoing.released = None;
                }
                Ok(true)
            }
            None => {
                self.leave(conn)?;
                self.outgoing = None;
                conn.set_selection_owner(
                    x11rb::NONE,
                    self.atoms.XdndSelection,
                    x11rb::CURRENT_TIME,
                )?;
                Ok(false)
            }
        }
    }

    /// True while a release waits for the target's answer.
    pub fn release_pending(&self) -> bool {
        self.outgoing.as_ref().is_some_and(|o| o.released.is_some())
    }

    /// True once the drop was sent and the source waits for `XdndFinished`.
    pub fn awaiting_finish(&self) -> bool {
        self.outgoing.as_ref().is_some_and(|o| o.dropped)
    }

    /// The target never answered in time: cancel what is waiting. Returns
    /// whether a drag was ended by it.
    pub fn abandon(&mut self, conn: &impl Connection) -> Result<bool, PlatformError> {
        let was_waiting = self.release_pending();
        if was_waiting {
            self.leave(conn)?;
        }
        let ended = self.outgoing.take().is_some();
        if ended {
            conn.set_selection_owner(x11rb::NONE, self.atoms.XdndSelection, x11rb::CURRENT_TIME)?;
        }
        Ok(was_waiting)
    }

    /// Another client asked for the dragged list.
    pub fn selection_request(
        &self,
        conn: &impl Connection,
        request: &SelectionRequestEvent,
    ) -> Result<bool, PlatformError> {
        if request.selection != self.atoms.XdndSelection {
            return Ok(false);
        }
        let property = if request.property == x11rb::NONE {
            request.target
        } else {
            request.property
        };
        let answered = match self.outgoing.as_ref() {
            Some(outgoing) if request.target == self.atoms.UriList => {
                conn.change_property8(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    self.atoms.UriList,
                    &outgoing.uris,
                )?;
                true
            }
            Some(_) if request.target == self.atoms.TARGETS => {
                conn.change_property32(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    AtomEnum::ATOM,
                    &[self.atoms.TARGETS, self.atoms.UriList],
                )?;
                true
            }
            _ => false,
        };
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if answered { property } else { x11rb::NONE },
        };
        conn.send_event(false, request.requestor, EventMask::NO_EVENT, notify)?;
        Ok(true)
    }

    /// The deepest XDND-aware window under root position (`x`, `y`) that is not
    /// this one, with the version to speak to it.
    fn aware_window_at(
        &self,
        conn: &impl Connection,
        x: i16,
        y: i16,
    ) -> Result<Option<(Window, u32)>, PlatformError> {
        let mut at = self.root;
        let mut found = None;
        for _ in 0..16 {
            let reply = conn.translate_coordinates(self.root, at, x, y)?.reply()?;
            let child = reply.child;
            if child == x11rb::NONE {
                break;
            }
            if child == self.window {
                return Ok(None);
            }
            at = child;
            let property = conn
                .get_property(false, child, self.atoms.XdndAware, AtomEnum::ATOM, 0, 1)?
                .reply()?;
            if let Some(version) = property.value32().and_then(|mut v| v.next()) {
                if version >= MIN_VERSION {
                    found = Some((child, version.min(VERSION)));
                }
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(list: &[&str]) -> Vec<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn a_uri_list_round_trips_awkward_names() {
        let original = paths(&[
            "/home/u/Desktop/a.txt",
            "/home/u/Desktop/with space.txt",
            "/home/u/Desktop/100% #1 (copy).txt",
            "/home/u/Desktop/é ü.png",
        ]);
        let list = build_uri_list(&original);
        let text = String::from_utf8(list.clone()).unwrap();
        assert!(
            text.contains("file:///home/u/Desktop/with%20space.txt\r\n"),
            "{text}"
        );
        assert!(text.contains("100%25%20%231%20%28copy%29.txt"), "{text}");
        assert_eq!(parse_uri_list(&list), original);
    }

    #[test]
    fn a_non_utf8_name_survives() {
        use std::os::unix::ffi::OsStringExt;
        let odd = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/\xff\xfe.bin".to_vec()));
        assert_eq!(
            parse_uri_list(&build_uri_list(std::slice::from_ref(&odd))),
            vec![odd]
        );
    }

    #[test]
    fn foreign_hosts_schemes_and_bad_lines_are_dropped() {
        let text = b"# a comment\r\n\
            file:///ok/one\r\n\
            file://localhost/ok/two\r\n\
            file://other-host/not/here\r\n\
            http://example.org/x\r\n\
            file:///bad%zzescape\r\n\
            file:///nul%00byte\r\n\
            file:///ok/one\r\n\
            \r\n\
            not a uri\r\n";
        assert_eq!(parse_uri_list(text), paths(&["/ok/one", "/ok/two"]));
        // Relative and empty inputs give nothing.
        assert!(build_uri_list(&paths(&["relative/path"])).is_empty());
        assert!(parse_uri_list(b"").is_empty());
    }

    #[test]
    fn the_list_is_bounded() {
        let many: Vec<PathBuf> = (0..MAX_PATHS + 50)
            .map(|i| PathBuf::from(format!("/d/{i}")))
            .collect();
        assert_eq!(parse_uri_list(&build_uri_list(&many)).len(), MAX_PATHS);
    }

    #[test]
    fn messages_carry_the_documented_fields() {
        let enter = parse_enter(enter_message(0x42, 5, 0x99));
        assert_eq!(
            (enter.source, enter.version, enter.types[0]),
            (0x42, 5, 0x99)
        );
        assert!(!enter.has_type_list);
        // Bit 0 of the flags says more than three types are offered.
        let mut data = enter_message(0x42, 5, 0x99);
        data[1] |= 1;
        assert!(parse_enter(data).has_type_list);

        let position = parse_position(position_message(7, 1500, 33, 1234, 0x55));
        assert_eq!(
            position,
            Position {
                source: 7,
                x: 1500,
                y: 33,
                time: 1234,
                action: 0x55
            }
        );
        // Negative coordinates (a second monitor to the left) round-trip.
        let position = parse_position(position_message(7, -20, -5, 1, 0x55));
        assert_eq!((position.x, position.y), (-20, -5));

        assert_eq!(status_message(9, true, 0x77), [9, 1, 0, 0, 0x77]);
        assert_eq!(status_message(9, false, 0x77), [9, 0, 0, 0, 0]);
        assert_eq!(finished_message(9, true, 0x77), [9, 1, 0x77, 0, 0]);
        assert_eq!(finished_message(9, false, 0x77), [9, 0, 0, 0, 0]);
    }
}
