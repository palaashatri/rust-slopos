//! The open windows, read from the window manager over EWMH, for the whole
//! shell: the list the Dock shows and the focused window the menu bar follows.
//!
//! One thread with its own X connection blocks until a property that matters
//! changes on the root window or on an open window. It then reads the windows
//! once and publishes a [`Snapshot`] for the Dock and an [`Active`] for the
//! menu bar; each surface is woken only when its own part changed.
//!
//! Window actions (raise, close, minimise, zoom) are EWMH client messages to
//! the window manager.

use std::collections::HashSet;
use std::sync::Arc;
use std::thread;

use slopos_ui::platform::menu_import::MenuSource;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt, EventMask,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::apps::{Apps, Catalog};
use crate::bar::menu_registrar::{is_name, is_object_path, MenuRef};
use crate::restart;
use crate::wake::Topic;

type Failure = Box<dyn std::error::Error>;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST_STACKING,
        _NET_CLIENT_LIST,
        _NET_ACTIVE_WINDOW,
        _NET_WM_NAME,
        _NET_WM_STATE,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_STATE_DEMANDS_ATTENTION,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_MAXIMIZED_VERT,
        _NET_WM_STATE_MAXIMIZED_HORZ,
        _NET_CLOSE_WINDOW,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        WM_CHANGE_STATE,
        UTF8_STRING,
        _GTK_UNIQUE_BUS_NAME,
        _GTK_MENUBAR_OBJECT_PATH,
        _GTK_APP_MENU_OBJECT_PATH,
        _GTK_APPLICATION_OBJECT_PATH,
        _GTK_WINDOW_OBJECT_PATH,
        _KDE_NET_WM_APPMENU_SERVICE_NAME,
        _KDE_NET_WM_APPMENU_OBJECT_PATH,
    }
}

/// A top-level window the Dock may represent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub id: u32,
    /// `WM_CLASS` instance and class.
    pub instance: String,
    pub class: String,
    pub title: String,
    pub attention: bool,
}

/// What the Dock shows.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// Taskbar-worthy windows, bottom-most first.
    pub windows: Vec<Window>,
    pub active: Option<u32>,
    /// The installed applications the windows were matched against.
    pub apps: Apps,
}

impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.windows == other.windows
            && self.active == other.active
            && Arc::ptr_eq(&self.apps, &other.apps)
    }
}

/// The focused application window, as the menu bar needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Active {
    pub window: u32,
    pub title: String,
    /// `WM_CLASS` class, e.g. "slopos-files".
    pub class: String,
    /// The application's name from its desktop entry, e.g. "Files", or empty
    /// when no installed application claims the window.
    pub app_name: String,
    pub fullscreen: bool,
    pub menus: Option<MenuSource>,
    /// The `_KDE_NET_WM_APPMENU_*` pair a Qt or dbusmenu application sets.
    pub appmenu: Option<MenuRef>,
}

/// What the surfaces share. `focus` is `None` when the desktop has the focus:
/// no application window, or a dock or desktop surface.
#[derive(Clone)]
pub struct Feeds {
    /// The applications installed when the shell started, for a surface that
    /// draws before the first [`Snapshot`].
    pub installed: Apps,
    pub focus: Topic<Option<Active>>,
    pub windows: Topic<Snapshot>,
}

impl Feeds {
    pub fn new(installed: Apps) -> Self {
        Self {
            installed,
            focus: Topic::new(),
            windows: Topic::new(),
        }
    }
}

/// Start watching; `feeds` get every change from now on.
pub fn watch(feeds: Feeds) -> Result<(), String> {
    watch_with(feeds, connect_and_follow)
}

/// Run `run`, the watcher, on a thread of its own, and start it again whenever
/// it ends. Without it the surfaces would keep a window list that never changes.
fn watch_with(
    feeds: Feeds,
    run: impl Fn(&Feeds) -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    thread::Builder::new()
        .name("shell-windows".into())
        .spawn(move || restart::keep_running("window tracking", || run(&feeds)))
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Follow the windows over a new X connection until it fails.
fn connect_and_follow(feeds: &Feeds) -> Result<(), String> {
    let run = || -> Result<(), Failure> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)?.reply()?;
        follow(&conn, root, &atoms, feeds)
    };
    run().map_err(|error| error.to_string())
}

fn follow(conn: &RustConnection, root: u32, atoms: &Atoms, feeds: &Feeds) -> Result<(), Failure> {
    let property_mask = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
    conn.change_window_attributes(root, &property_mask)?
        .check()?;
    let mut catalog = Catalog::starting_from(feeds.installed.clone());
    let mut watched = HashSet::new();
    loop {
        let (windows, active) = read(conn, root, atoms)?;
        // Follow title, state and menu changes on every window shown, and on
        // the focused one even when it is not in the list (a dialog, say).
        let shown: HashSet<u32> = windows.iter().map(|w| w.id).chain(active).collect();
        for window in shown.difference(&watched) {
            let _ = conn.change_window_attributes(*window, &property_mask);
        }
        let newly_watched = !shown.is_subset(&watched);
        watched = shown;
        for window in &windows {
            catalog.find(&window.instance, &window.class);
        }
        let focus = active.and_then(|window| describe_active(conn, window, atoms, &mut catalog));
        let focused_class = focus
            .as_ref()
            .map(|(instance, active)| (instance.as_str(), active.class.as_str()));
        catalog.keep_only(
            windows
                .iter()
                .map(|w| (w.instance.as_str(), w.class.as_str()))
                .chain(focused_class),
        );
        let snapshot = Snapshot {
            windows,
            active,
            apps: catalog.apps(),
        };
        // A change made between reading a new window and following it sent no
        // event, so read once more before trusting the quiet.
        if newly_watched {
            conn.sync()?;
            let (windows, active) = read(conn, root, atoms)?;
            if (&windows, active) != (&snapshot.windows, snapshot.active) {
                continue;
            }
        }
        feeds.windows.publish(snapshot);
        feeds.focus.publish(focus.map(|(_, active)| active));
        // Sleep until something relevant changes, then take the whole burst.
        loop {
            let event = conn.wait_for_event()?;
            let mut relevant = is_relevant(&event, root, atoms);
            while let Some(event) = conn.poll_for_event()? {
                relevant |= is_relevant(&event, root, atoms);
            }
            if relevant {
                break;
            }
        }
    }
}

fn is_relevant(event: &Event, root: u32, atoms: &Atoms) -> bool {
    match event {
        Event::PropertyNotify(property) if property.window == root => [
            atoms._NET_CLIENT_LIST_STACKING,
            atoms._NET_CLIENT_LIST,
            atoms._NET_ACTIVE_WINDOW,
        ]
        .contains(&property.atom),
        Event::PropertyNotify(property) => [
            atoms._NET_WM_NAME,
            AtomEnum::WM_NAME.into(),
            AtomEnum::WM_CLASS.into(),
            AtomEnum::WM_HINTS.into(),
            atoms._NET_WM_STATE,
            atoms._GTK_MENUBAR_OBJECT_PATH,
            atoms._GTK_UNIQUE_BUS_NAME,
            atoms._KDE_NET_WM_APPMENU_SERVICE_NAME,
            atoms._KDE_NET_WM_APPMENU_OBJECT_PATH,
        ]
        .contains(&property.atom),
        _ => false,
    }
}

/// The windows the Dock shows, and the focused window.
fn read(
    conn: &RustConnection,
    root: u32,
    atoms: &Atoms,
) -> Result<(Vec<Window>, Option<u32>), Failure> {
    let mut ids = values(
        conn,
        root,
        atoms._NET_CLIENT_LIST_STACKING,
        AtomEnum::WINDOW,
    )?;
    if ids.is_empty() {
        ids = values(conn, root, atoms._NET_CLIENT_LIST, AtomEnum::WINDOW)?;
    }
    let active = values(conn, root, atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW)?
        .first()
        .copied()
        .filter(|id| *id != 0);
    let mut windows = Vec::new();
    for id in ids {
        // Windows can vanish between reading the list and reading them.
        if let Ok(Some(window)) = describe(conn, id, atoms) {
            windows.push(window);
        }
    }
    Ok((windows, active))
}

fn describe(conn: &RustConnection, id: u32, atoms: &Atoms) -> Result<Option<Window>, Failure> {
    let types = values(conn, id, atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM)?;
    let transient = !values(
        conn,
        id,
        AtomEnum::WM_TRANSIENT_FOR.into(),
        AtomEnum::WINDOW,
    )?
    .is_empty();
    // The shell's own windows are docks, so they never count as ordinary.
    let ordinary = if types.is_empty() {
        !transient
    } else {
        types.contains(&atoms._NET_WM_WINDOW_TYPE_NORMAL)
            || (types.contains(&atoms._NET_WM_WINDOW_TYPE_DIALOG) && !transient)
    };
    let state = values(conn, id, atoms._NET_WM_STATE, AtomEnum::ATOM)?;
    if !ordinary || state.contains(&atoms._NET_WM_STATE_SKIP_TASKBAR) {
        return Ok(None);
    }
    let (instance, class) = wm_class(conn, id)?;
    // WM_HINTS flags bit 8 is the ICCCM urgency hint.
    let hints = values(conn, id, AtomEnum::WM_HINTS.into(), AtomEnum::WM_HINTS)?;
    let urgent = hints.first().is_some_and(|flags| flags & (1 << 8) != 0);
    Ok(Some(Window {
        id,
        instance,
        class,
        title: title(conn, id, atoms)?,
        attention: urgent || state.contains(&atoms._NET_WM_STATE_DEMANDS_ATTENTION),
    }))
}

/// The focused window and its `WM_CLASS` instance, or `None` for a dock, the
/// desktop or a window that has just gone.
fn describe_active(
    conn: &RustConnection,
    window: u32,
    atoms: &Atoms,
    catalog: &mut Catalog,
) -> Option<(String, Active)> {
    let kinds = values(conn, window, atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM).ok()?;
    if kinds.contains(&atoms._NET_WM_WINDOW_TYPE_DOCK)
        || kinds.contains(&atoms._NET_WM_WINDOW_TYPE_DESKTOP)
    {
        return None;
    }
    let property = |atom: u32| {
        let value = text(conn, window, atom).ok()?;
        (!value.is_empty()).then_some(value)
    };
    let (instance, class) = wm_class(conn, window).ok()?;
    let app_name = catalog
        .find(&instance, &class)
        .map(|app| app.name.clone())
        .unwrap_or_default();
    let menus = property(atoms._GTK_UNIQUE_BUS_NAME).and_then(|bus_name| {
        let menu_path = property(atoms._GTK_MENUBAR_OBJECT_PATH)
            .or_else(|| property(atoms._GTK_APP_MENU_OBJECT_PATH))?;
        valid_source(MenuSource {
            bus_name,
            menu_path,
            app_path: property(atoms._GTK_APPLICATION_OBJECT_PATH),
            window_path: property(atoms._GTK_WINDOW_OBJECT_PATH),
        })
    });
    let active = Active {
        window,
        title: title(conn, window, atoms).ok()?,
        class,
        app_name,
        fullscreen: values(conn, window, atoms._NET_WM_STATE, AtomEnum::ATOM)
            .is_ok_and(|state| state.contains(&atoms._NET_WM_STATE_FULLSCREEN)),
        menus,
        appmenu: appmenu_source(
            property(atoms._KDE_NET_WM_APPMENU_SERVICE_NAME),
            property(atoms._KDE_NET_WM_APPMENU_OBJECT_PATH),
        ),
    };
    Some((instance, active))
}

fn values(
    conn: &RustConnection,
    window: u32,
    property: u32,
    kind: AtomEnum,
) -> Result<Vec<u32>, Failure> {
    let reply = conn
        .get_property(false, window, property, kind, 0, 4096)?
        .reply()?;
    Ok(reply.value32().map(Iterator::collect).unwrap_or_default())
}

fn text(conn: &RustConnection, window: u32, property: u32) -> Result<String, Failure> {
    let reply = conn
        .get_property(false, window, property, AtomEnum::ANY, 0, 1024)?
        .reply()?;
    Ok(String::from_utf8_lossy(&reply.value)
        .trim_matches('\0')
        .trim()
        .to_owned())
}

fn title(conn: &RustConnection, window: u32, atoms: &Atoms) -> Result<String, Failure> {
    let title = text(conn, window, atoms._NET_WM_NAME)?;
    if title.is_empty() {
        return text(conn, window, AtomEnum::WM_NAME.into());
    }
    Ok(title)
}

fn wm_class(conn: &RustConnection, window: u32) -> Result<(String, String), Failure> {
    let reply = conn
        .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 1024)?
        .reply()?;
    Ok(split_class(&String::from_utf8_lossy(&reply.value)))
}

/// `WM_CLASS` is "instance NUL class NUL". A client that sets only one name
/// means both.
fn split_class(value: &str) -> (String, String) {
    let mut parts = value.split('\0');
    let instance = parts.next().unwrap_or_default().to_owned();
    let class = match parts.next() {
        Some(class) if !class.is_empty() => class.to_owned(),
        _ => instance.clone(),
    };
    (instance, class)
}

/// The window's own menu address: both properties must be set and valid,
/// otherwise the window has none of its own.
pub fn appmenu_source(service: Option<String>, path: Option<String>) -> Option<MenuRef> {
    let menu = MenuRef {
        service: service?,
        path: path?,
    };
    (is_name(&menu.service) && is_object_path(&menu.path)).then_some(menu)
}

/// Reject malformed bus names and object paths a window could advertise.
pub fn valid_source(source: MenuSource) -> Option<MenuSource> {
    let valid_path = |path: &str| {
        path == "/"
            || (path.starts_with('/')
                && path.len() <= 1024
                && path[1..].split('/').all(|part| {
                    !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                }))
    };
    let valid_name = |name: &str| {
        let body = name.strip_prefix(':').unwrap_or(name);
        name.len() <= 255
            && body.split('.').count() >= 2
            && body.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
    };
    let paths_ok = valid_path(&source.menu_path)
        && source.app_path.as_deref().is_none_or(valid_path)
        && source.window_path.as_deref().is_none_or(valid_path);
    (valid_name(&source.bus_name) && paths_ok).then_some(source)
}

/// Something a surface asks the window manager to do with a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowAction {
    /// Raise and focus it.
    Activate,
    Close,
    Minimize,
    Zoom,
}

/// Ask the window manager for `action` on `window`.
pub fn request(window: u32, action: WindowAction) -> Result<(), String> {
    let run = || -> Result<(), Failure> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)?.reply()?;
        // Source indication 2: a pager or taskbar acting for the user.
        let (kind, data) = match action {
            WindowAction::Activate => (atoms._NET_ACTIVE_WINDOW, [2, 0, 0, 0, 0]),
            WindowAction::Close => (atoms._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]),
            WindowAction::Minimize => (atoms.WM_CHANGE_STATE, [3, 0, 0, 0, 0]),
            WindowAction::Zoom => (
                atoms._NET_WM_STATE,
                [
                    2,
                    atoms._NET_WM_STATE_MAXIMIZED_VERT,
                    atoms._NET_WM_STATE_MAXIMIZED_HORZ,
                    2,
                    0,
                ],
            ),
        };
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ClientMessageEvent::new(32, window, kind, data),
        )?;
        // A round trip, so the server has the request before this connection
        // closes.
        conn.sync()?;
        Ok(())
    };
    run().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wake::WakeSlot;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    #[test]
    fn a_watcher_that_fails_is_started_again_and_the_surfaces_hear_from_it() {
        let feeds = Feeds::new(Arc::new(Vec::new()));
        let windows = feeds.windows.subscribe(WakeSlot::default());
        let runs = AtomicU32::new(0);
        // It cannot start, then it crashes, then it works.
        watch_with(feeds, move |feeds| {
            match runs.fetch_add(1, Ordering::SeqCst) {
                0 => Err("no X connection".into()),
                1 => panic!("the second run crashes on purpose"),
                _ => {
                    feeds.windows.publish(Snapshot {
                        active: Some(7),
                        ..Snapshot::default()
                    });
                    loop {
                        std::thread::park();
                    }
                }
            }
        })
        .unwrap();
        let heard = windows.recv_timeout(Duration::from_secs(10));
        assert_eq!(heard.map(|snapshot| snapshot.active), Ok(Some(7)));
    }

    fn source(bus: &str, path: &str) -> MenuSource {
        MenuSource {
            bus_name: bus.into(),
            menu_path: path.into(),
            app_path: Some("/org/slopos/files".into()),
            window_path: None,
        }
    }

    #[test]
    fn kde_appmenu_properties_need_both_halves_and_valid_values() {
        let good = appmenu_source(Some(":1.42".into()), Some("/com/canonical/menu/1".into()))
            .expect("both halves present and valid");
        assert_eq!(good.service, ":1.42");
        assert_eq!(good.path, "/com/canonical/menu/1");
        assert!(appmenu_source(None, Some("/x".into())).is_none());
        assert!(appmenu_source(Some(":1.42".into()), None).is_none());
        assert!(appmenu_source(Some("not a name".into()), Some("/x".into())).is_none());
        assert!(appmenu_source(Some(":1.42".into()), Some("relative".into())).is_none());
        assert!(appmenu_source(Some(":1.42".into()), Some("/bad-dash".into())).is_none());
    }

    #[test]
    fn advertised_menu_addresses_are_validated() {
        assert!(valid_source(source(":1.42", "/org/slopos/files/menus/MenuBar")).is_some());
        assert!(
            valid_source(source("org.gnome.Gedit", "/org/gnome/Gedit/menus/menubar")).is_some()
        );
        assert!(valid_source(source("invalid", "/x")).is_none());
        assert!(valid_source(source(":1.4", "relative/path")).is_none());
        assert!(valid_source(source(":1.4", "/has-dash")).is_none());
        let mut bad_actions = source(":1.4", "/ok");
        bad_actions.app_path = Some("/bad path".into());
        assert!(valid_source(bad_actions).is_none());
    }

    #[test]
    fn a_window_class_is_split_and_a_single_name_stands_for_both() {
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            split_class("Navigator\0firefox\0"),
            pair("Navigator", "firefox")
        );
        assert_eq!(split_class("xterm\0"), pair("xterm", "xterm"));
        assert_eq!(split_class("xterm\0\0"), pair("xterm", "xterm"));
        assert_eq!(split_class(""), pair("", ""));
    }

    #[test]
    fn a_new_application_list_is_a_change_even_with_the_same_windows() {
        let snapshot = Snapshot::default();
        assert_eq!(snapshot, snapshot.clone());
        let reread = Snapshot {
            apps: Arc::new(Vec::new()),
            ..snapshot.clone()
        };
        assert_ne!(snapshot, reread);
    }
}
