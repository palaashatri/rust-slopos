//! SLOPOS Files: a native file manager on the SLOPOS toolkit.
//!
//! Folder reads, file operations and folder watching run on worker threads
//! (`worker.rs`) and wake the event loop when they finish; the UI thread
//! never touches the disk for listing or copying. Operations are the
//! transactional ones in `ops.rs` and `trash.rs`.

mod archive;
mod devices;
mod dnd;
mod model;
mod network;
mod properties;
mod thumbs;
mod volumes;
mod worker;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use model::{DirectoryState, Entry, Kind, Navigation};
use network::Location;
use ops::{Conflict, Job, OpError};
use slopos_core::mime;
use slopos_fileops::{ops, trash};
use slopos_ui::accessibility::window_tree;
use slopos_ui::controls::button::{Button, ButtonOutcome};
use slopos_ui::controls::dialog::{Dialog, DialogOutcome};
use slopos_ui::controls::focus::FocusChain;
use slopos_ui::controls::list::{ListOutcome, ListView};
use slopos_ui::controls::menu::{Menu, MenuBar, MenuBarOutcome, MenuItem, MenuOutcome};
use slopos_ui::controls::range::ProgressBar;
use slopos_ui::controls::text_field::{TextField, TextFieldOutcome};
use slopos_ui::event::{AccessibilityRequest, DropAction, Event, Key, Modifiers, PointerButton};
use slopos_ui::foundation::geometry::Rect;
use slopos_ui::icons::IconLookup;
use slopos_ui::image::Image;
use slopos_ui::platform::{self, App, Control, WindowOptions};
use slopos_ui::primitives::button_plate::ButtonPlateVariant;
use slopos_ui::render::{RasterSurface, RenderError};
use slopos_ui::text::{fit_with_ellipsis, measure, Font};
use slopos_ui::theme::palette;
use thumbs::Lookup;
use trash::TrashItem;
use worker::{Finished, Operation, Scanner, WakeSlot, Watcher};

const WIDTH: u32 = 880;
const HEIGHT: u32 = 560;
const SIDEBAR_WIDTH: u32 = 160;
const TOOLBAR_HEIGHT: i32 = 34;
const HEADER_HEIGHT: i32 = 18;
const STATUS_HEIGHT: u32 = 24;
const ROW_HEIGHT: u32 = 20;
/// Icon view: a cell is this many pixels; the image box is `THUMB_BOX` square.
const ICON_CELL_WIDTH: u32 = 112;
const ICON_CELL_HEIGHT: u32 = 72;
const THUMB_BOX: u32 = 48;
const ICON_SIZE: u32 = 32;
/// A press must move this far before it becomes a drag.
const DRAG_THRESHOLD: i32 = 6;

const STATUS_ID: u64 = 2;
const BACK_ID: u64 = 10;
const FORWARD_ID: u64 = 11;
const UP_ID: u64 = 12;
const HOME_ID: u64 = 13;
const LOCATION_ID: u64 = 20;
const CANCEL_ID: u64 = 30;
const PROGRESS_ID: u64 = 31;
const LIST_ID: u64 = 50;
const PLACES_ID: u64 = 60;
const MENU_ID: u64 = 100;
const CONTEXT_ID: u64 = 300;
const DIALOG_ID: u64 = 400;

/// Everything a menu item, shortcut or button can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    NewFolder,
    Open,
    Rename,
    Trash,
    DeletePermanently,
    Close,
    Cut,
    Copy,
    Paste,
    SelectAll,
    ToggleHidden,
    Refresh,
    Back,
    Forward,
    Up,
    Home,
    GoTrash,
    MountVolume,
    UnmountVolume,
    EjectVolume,
    Restore,
    EmptyTrash,
    Compress,
    CompressTarGz,
    Extract,
    Properties,
    ToggleIcons,
}

/// (label, shortcut text, command); no command is a separator.
type MenuSpec = &'static [(&'static str, Option<&'static str>, Option<Command>)];

const FILE_MENU: MenuSpec = &[
    ("New Folder", Some("Ctrl+Shift+N"), Some(Command::NewFolder)),
    ("Open", Some("Ctrl+O"), Some(Command::Open)),
    ("Rename…", Some("F2"), Some(Command::Rename)),
    ("", None, None),
    ("Compress", None, Some(Command::Compress)),
    ("Compress as .tar.gz", None, Some(Command::CompressTarGz)),
    ("Extract Here", None, Some(Command::Extract)),
    ("", None, None),
    ("Move to Trash", Some("Delete"), Some(Command::Trash)),
    (
        "Delete Permanently…",
        Some("Shift+Delete"),
        Some(Command::DeletePermanently),
    ),
    ("Properties…", Some("Alt+Enter"), Some(Command::Properties)),
    ("", None, None),
    ("Mount", None, Some(Command::MountVolume)),
    ("Unmount", None, Some(Command::UnmountVolume)),
    ("Eject", None, Some(Command::EjectVolume)),
    ("", None, None),
    ("Close Window", Some("Ctrl+W"), Some(Command::Close)),
];
const EDIT_MENU: MenuSpec = &[
    ("Cut", Some("Ctrl+X"), Some(Command::Cut)),
    ("Copy", Some("Ctrl+C"), Some(Command::Copy)),
    ("Paste", Some("Ctrl+V"), Some(Command::Paste)),
    ("", None, None),
    ("Select All", Some("Ctrl+A"), Some(Command::SelectAll)),
];
const VIEW_MENU: MenuSpec = &[
    ("Icon View", Some("Ctrl+I"), Some(Command::ToggleIcons)),
    ("", None, None),
    (
        "Show Hidden Files",
        Some("Ctrl+H"),
        Some(Command::ToggleHidden),
    ),
    ("Refresh", Some("F5"), Some(Command::Refresh)),
];
const GO_MENU: MenuSpec = &[
    ("Back", Some("Alt+Left"), Some(Command::Back)),
    ("Forward", Some("Alt+Right"), Some(Command::Forward)),
    ("Enclosing Folder", Some("Alt+Up"), Some(Command::Up)),
    ("Home", Some("Alt+Home"), Some(Command::Home)),
    ("", None, None),
    ("Trash", None, Some(Command::GoTrash)),
    ("Empty Trash…", None, Some(Command::EmptyTrash)),
];
const MENUS: [MenuSpec; 4] = [FILE_MENU, EDIT_MENU, VIEW_MENU, GO_MENU];

fn menu_items(spec: MenuSpec) -> Vec<MenuItem> {
    spec.iter()
        .map(|(label, shortcut, command)| match command {
            None => MenuItem::separator(),
            Some(_) => {
                let item = MenuItem::new(label);
                match shortcut {
                    Some(text) => item.shortcut(text),
                    None => item,
                }
            }
        })
        .collect()
}

/// One displayed row (folder entry or Trash item).
#[derive(Debug, Clone)]
struct Row {
    name: String,
    path: PathBuf,
    kind: Kind,
    size: String,
    modified: String,
    kind_text: String,
    /// Modification time and file identity, the thumbnail cache's freshness key.
    modified_at: Option<std::time::SystemTime>,
    identity: Option<model::Identity>,
    /// Theme icon names, most specific first.
    icons: Vec<String>,
    trash: Option<TrashItem>,
}

/// A network location's listing, shown read-only.
struct RemoteView {
    location: Location,
    names: Vec<String>,
}

/// Row for a network listing name. The provider does not say whether it is a
/// folder, so these rows are read-only and never opened.
fn remote_row(name: &str) -> Row {
    Row {
        name: name.to_owned(),
        path: PathBuf::new(),
        kind: Kind::Other,
        size: "—".into(),
        modified: "—".into(),
        kind_text: "Network item".into(),
        modified_at: None,
        identity: None,
        icons: vec!["folder".into()],
        trash: None,
    }
}

/// A sidebar destination.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    name: String,
    icon: &'static str,
    /// `None` is the Trash (or an unavailable entry, see `unavailable`).
    path: Option<PathBuf>,
    /// A status row that says removable volumes can't be listed.
    unavailable: bool,
    /// The removable device this row stands for (it may not be mounted, in
    /// which case `path` is `None`).
    device: Option<devices::Device>,
}

/// Home, the standard folders that exist, the whole computer, the removable
/// volumes (or a row saying they are unavailable) and the Trash.
///
/// `devices` is UDisks2's list (mounted or not, with actions); when it is not
/// available the mounted volumes from the mount table are listed instead.
fn places(
    home: Option<&Path>,
    removable: Option<&[volumes::Volume]>,
    devices: Option<&[devices::Device]>,
) -> Vec<Place> {
    let mut places = Vec::new();
    // Places are compared with the (normalized) current folder, so the home
    // place must be normalized the same way.
    if let Some(home) = home.map(|path| model::normalize_startup(path.to_path_buf())) {
        places.push(Place {
            name: "Home".into(),
            icon: "user-home",
            path: Some(home.to_path_buf()),
            unavailable: false,
            device: None,
        });
        for (folder, icon) in [
            ("Desktop", "user-desktop"),
            ("Documents", "folder-documents"),
            ("Downloads", "folder-download"),
            ("Music", "folder-music"),
            ("Pictures", "folder-pictures"),
            ("Videos", "folder-videos"),
        ] {
            let path = home.join(folder);
            if path.is_dir() {
                places.push(Place {
                    name: folder.into(),
                    icon,
                    path: Some(path),
                    unavailable: false,
                    device: None,
                });
            }
        }
    }
    places.push(Place {
        name: "Computer".into(),
        icon: "computer",
        path: Some(PathBuf::from("/")),
        unavailable: false,
        device: None,
    });
    match removable {
        _ if devices.is_some_and(|list| !list.is_empty()) => {
            for device in devices.unwrap_or_default() {
                places.push(Place {
                    name: device.label.clone(),
                    icon: "drive-removable-media",
                    path: device.mount.clone(),
                    unavailable: false,
                    device: Some(device.clone()),
                });
            }
        }
        Some(volumes) if !volumes.is_empty() => {
            for volume in volumes {
                places.push(Place {
                    name: volume.label.clone(),
                    icon: "drive-removable-media",
                    path: Some(volume.mount.clone()),
                    unavailable: false,
                    device: None,
                });
            }
        }
        // UDisks2 answered and nothing is plugged in: nothing to show. The
        // mount table alone can't say that, as a drive may not be mounted.
        _ if devices.is_some() => {}
        _ => places.push(Place {
            name: "Can't read drives".into(),
            icon: "drive-removable-media",
            path: None,
            unavailable: true,
            device: None,
        }),
    }
    places.push(Place {
        name: "Trash".into(),
        icon: "user-trash",
        path: None,
        unavailable: false,
        device: None,
    });
    places
}

/// The icon for a standard folder in Home, if `path` is one. Compares paths
/// only: no filesystem access, since this runs for every row of a listing.
fn folder_icons(path: &Path, home: Option<&Path>) -> Vec<String> {
    let special = home.and_then(|home| {
        [
            ("Desktop", "user-desktop"),
            ("Documents", "folder-documents"),
            ("Downloads", "folder-download"),
            ("Music", "folder-music"),
            ("Pictures", "folder-pictures"),
            ("Videos", "folder-videos"),
        ]
        .into_iter()
        .find(|(folder, _)| home.join(folder) == path)
        .map(|(_, icon)| icon.to_owned())
    });
    special.into_iter().chain(["folder".to_owned()]).collect()
}

/// Icon names for a file of MIME type `mime`: "image-png", then
/// "image-x-generic", then the generic document.
fn file_icons(mime: &str) -> Vec<String> {
    let mut icons = vec![mime.replace('/', "-")];
    if let Some((media, _)) = mime.split_once('/') {
        let generic = match media {
            "image" | "audio" | "video" | "text" => format!("{media}-x-generic"),
            _ => "application-x-generic".into(),
        };
        icons.push(generic);
    }
    icons.push("text-x-generic".into());
    icons
}

/// A folder read in progress. `started` is set once its first page has
/// changed the current folder and the navigation history.
#[derive(Debug, Clone)]
struct PendingScan {
    seq: u64,
    path: PathBuf,
    mode: Navigation,
    started: bool,
}

/// Sign-in dialogs shown for one typed address before Files gives up.
const MAX_SIGN_IN_ATTEMPTS: u8 = 3;

/// What an open dialog is asking about.
#[derive(Debug, Clone)]
enum Pending {
    Rename(PathBuf),
    Conflict(Operation),
    ConfirmDelete(Vec<PathBuf>),
    ConfirmErase(Vec<TrashItem>),
    ConfirmEmpty,
    Message,
    /// Asking which user to sign in as at this network location.
    SignInUser(Location),
    /// Asking for the password of `user` (empty: the address's own) there.
    SignInPassword(Location, String),
}

/// A pointer press on a row that may become a drag. The sources are taken at
/// the press, so the drop moves what the user pressed on, even if the selection
/// changes during the gesture.
#[derive(Debug, Clone)]
struct Drag {
    start: (i32, i32),
    active: bool,
    sources: Vec<PathBuf>,
    /// Set when the press was on one row of a multi-selection. The press is
    /// held back so the selection survives; a release without a drag then
    /// selects just that row, as a click does. Kept as a path, because pages
    /// arriving during the gesture can shift row indices.
    press_row: Option<PathBuf>,
}

struct Running {
    job: Arc<Job>,
    results: mpsc::Receiver<Finished>,
    label: String,
}

pub struct FilesApp {
    window: (u32, u32),
    state: DirectoryState,
    in_trash: bool,
    rows: Vec<Row>,
    show_hidden: bool,
    menu: MenuBar,
    context: Menu,
    context_commands: Vec<Option<Command>>,
    back: Button,
    forward: Button,
    up: Button,
    home: Button,
    cancel: Button,
    progress: ProgressBar,
    location: TextField,
    list: ListView,
    places: Vec<Place>,
    sidebar: ListView,
    icon_lookup: IconLookup,
    icon_cache: HashMap<(String, u32, u32), Option<Image>>,
    icon_view: bool,
    drag: Option<Drag>,
    volumes: Option<Vec<volumes::Volume>>,
    /// UDisks2's removable devices, or `None` when it can't be reached.
    devices: Option<Vec<devices::Device>>,
    device_service: Option<devices::Service>,
    /// The device a sidebar context menu was opened for, while it is open.
    menu_device: Option<devices::Device>,
    thumbs: thumbs::Cache,
    thumb_worker: Option<thumbs::ThumbWorker>,
    /// Thumbnails requested and not yet back, with the file's modification time.
    thumb_inflight: HashMap<PathBuf, thumbs::Version>,
    /// Versions a worker found already replaced. They are not asked for again; the
    /// listing is refreshed, and its new version is.
    thumb_rejected: HashMap<PathBuf, thumbs::Version>,
    focus: FocusChain,
    dialog: Option<(Dialog, Pending)>,
    slot: WakeSlot,
    scanner: Scanner,
    /// Lists network locations on its own worker.
    lister: network::Lister,
    /// The network request in flight, by sequence number.
    pending_remote: Option<(u64, Location)>,
    /// Sign-in dialogs shown for the address being opened; reset when a new
    /// address is typed, so a wrong password can't be retried forever.
    sign_in_attempts: u8,
    /// Set while a network location is shown instead of a local folder.
    remote: Option<RemoteView>,
    watcher: Option<Arc<Watcher>>,
    pending_scan: Option<PendingScan>,
    /// A refresh was asked for while a folder read was still running (a watcher
    /// event, a finished operation, a replaced thumbnail source). It runs when
    /// that read completes, so a change that happened mid-read is not lost.
    refresh_after_scan: bool,
    /// Entries the visible rows were last rebuilt from.
    rows_built_from: usize,
    serial: u64,
    running: Option<Running>,
    clipboard: Option<(Vec<PathBuf>, bool)>,
    select_after: Vec<PathBuf>,
    status: String,
    font: Font,
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return if bytes == 1 {
            "1 byte".into()
        } else {
            format!("{bytes} bytes")
        };
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn format_time(time: Option<std::time::SystemTime>) -> String {
    let Some(seconds) = time
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|elapsed| libc::time_t::try_from(elapsed.as_secs()).ok())
    else {
        return "—".into();
    };
    // SAFETY: localtime_r with valid pointers.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&seconds, &mut tm);
        tm
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// The lines of the Properties dialog for `props`.
fn properties_text(props: &properties::Properties) -> String {
    let kind = match &props.kind {
        properties::Kind::Folder => "Folder".to_owned(),
        properties::Kind::File => mime::describe(&mime::guess_for_name(&props.name)),
        properties::Kind::Link {
            target: Some(target),
        } => format!("Link to {}", target.display()),
        properties::Kind::Link { target: None } => "Link (target unreadable)".to_owned(),
        properties::Kind::Other => "Special file".to_owned(),
    };
    let size = match (props.size, &props.kind) {
        (Some(bytes), _) => format_size(bytes),
        (None, properties::Kind::Folder) => "Not counted".to_owned(),
        (None, _) => "—".to_owned(),
    };
    format!(
        "Name: {}\nLocation: {}\nType: {kind}\nSize: {size}\nModified: {}\nPermissions: {} ({:o})",
        props.name,
        props.location.display(),
        format_time(props.modified),
        properties::permission_text(props.mode),
        props.mode,
    )
}

fn row_for(entry: &Entry) -> Row {
    let name = entry.display_name();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let (size, kind_text, icons) = match entry.kind {
        Kind::Directory => (
            "—".into(),
            entry.kind_label().into(),
            folder_icons(&entry.path, home.as_deref()),
        ),
        Kind::Symlink | Kind::Other => (
            "—".into(),
            entry.kind_label().into(),
            vec!["emblem-symbolic-link".into(), "text-x-generic".into()],
        ),
        Kind::File => {
            let mime = mime::guess_for_name(&name);
            (
                format_size(entry.bytes),
                mime::describe(&mime),
                file_icons(&mime),
            )
        }
    };
    Row {
        name,
        path: entry.path.clone(),
        kind: entry.kind,
        size,
        modified: format_time(entry.modified),
        kind_text,
        modified_at: entry.modified,
        identity: Some(entry.identity),
        icons,
        trash: None,
    }
}

impl FilesApp {
    fn new(path: PathBuf) -> std::io::Result<Self> {
        let path = model::normalize_startup(path);
        let slot: WakeSlot = Arc::new(Mutex::new(None));
        let scanner = Scanner::new(slot.clone())?;
        let lister = network::Lister::new(slot.clone(), network::Provider::gio())?;
        let watcher = Watcher::new(slot.clone()).ok();
        let menu = MenuBar::new(
            MENU_ID,
            vec![
                ("File", menu_items(FILE_MENU)),
                ("Edit", menu_items(EDIT_MENU)),
                ("View", menu_items(VIEW_MENU)),
                ("Go", menu_items(GO_MENU)),
            ],
        );
        let button = |id, label| Button::new(id, label, ButtonPlateVariant::Regular);
        let mut list = ListView::new(LIST_ID, "Folder contents", ROW_HEIGHT);
        list.multiple = true;
        let volumes = volumes::current();
        // Tests drive the service by hand; a real one would race them.
        let device_service = if cfg!(test) {
            None
        } else {
            devices::Service::spawn(slot.clone()).ok()
        };
        // Waiting for UDisks2's first answer is not a failure to report, but
        // having nothing to ask it with is.
        let places = places(
            std::env::var_os("HOME").map(PathBuf::from).as_deref(),
            volumes.as_deref(),
            device_service.is_some().then_some(&[]),
        );
        let mut sidebar = ListView::new(PLACES_ID, "Places", 22);
        sidebar.set_len(places.len());
        let mut icon_lookup = IconLookup::from_environment();
        let scale = platform::scale_from_environment().factor();
        let mut toolbar_button = |id, label, icon: &str| {
            let mut button = button(id, label);
            button.icon = icon_lookup.load(icon, 16, scale);
            // The arrows are drawn in one colour and follow the button's ink.
            // Home is a coloured picture.
            button.icon_symbolic = icon != "go-home";
            button
        };
        let back = toolbar_button(BACK_ID, "Back", "go-previous");
        let forward = toolbar_button(FORWARD_ID, "Forward", "go-next");
        let up = toolbar_button(UP_ID, "Enclosing Folder", "go-up");
        let home = toolbar_button(HOME_ID, "Home", "go-home");
        let mut app = Self {
            window: (WIDTH, HEIGHT),
            state: DirectoryState::new(path.clone()),
            in_trash: false,
            rows: Vec::new(),
            show_hidden: false,
            menu,
            context: Menu::new(CONTEXT_ID, Vec::new()),
            context_commands: Vec::new(),
            back,
            forward,
            up,
            home,
            cancel: button(CANCEL_ID, "Cancel"),
            progress: ProgressBar::new(PROGRESS_ID, "Operation progress"),
            location: TextField::new(LOCATION_ID, "Location"),
            list,
            places,
            sidebar,
            icon_lookup,
            icon_cache: HashMap::new(),
            icon_view: false,
            drag: None,
            volumes,
            devices: None,
            device_service,
            menu_device: None,
            thumbs: thumbs::Cache::new(thumbs::CACHE_ENTRIES, thumbs::CACHE_BYTES),
            thumb_worker: thumbs::ThumbWorker::spawn(slot.clone()).ok(),
            thumb_inflight: HashMap::new(),
            thumb_rejected: HashMap::new(),
            focus: FocusChain::new(vec![
                LIST_ID,
                PLACES_ID,
                BACK_ID,
                FORWARD_ID,
                UP_ID,
                HOME_ID,
                LOCATION_ID,
            ]),
            dialog: None,
            slot,
            scanner,
            lister,
            pending_remote: None,
            sign_in_attempts: 0,
            remote: None,
            watcher,
            pending_scan: None,
            refresh_after_scan: false,
            rows_built_from: 0,
            serial: 0,
            running: None,
            clipboard: None,
            select_after: Vec::new(),
            status: String::new(),
            font: Font::system(12.0),
        };
        app.focus.focus(LIST_ID);
        app.sync_focus();
        app.layout();
        app.location.set_text(&path.to_string_lossy());
        app.request(path, Navigation::Refresh);
        Ok(app)
    }

    // ----- layout and state -------------------------------------------------

    /// The toolbar sits under the in-window menu bar, or at the top when the
    /// menus are in the desktop's global bar.
    fn toolbar_y(&self) -> i32 {
        self.menu.height() as i32
    }

    fn layout(&mut self) {
        let (width, height) = self.window;
        self.menu.bounds = Rect {
            x: 0,
            y: 0,
            width,
            height: self.menu.height(),
        };
        let toolbar_y = self.toolbar_y();
        let mut x = 8;
        for button in [
            &mut self.back,
            &mut self.forward,
            &mut self.up,
            &mut self.home,
        ] {
            // Icon buttons are compact; without an icon theme the words show.
            let width = if button.icon.is_some() {
                30
            } else {
                measure(&button.label, &self.font).width as u32 + 20
            };
            button.bounds = Rect {
                x,
                y: toolbar_y + 6,
                width,
                height: 22,
            };
            x += width as i32 + if button.id == FORWARD_ID { 10 } else { 4 };
        }
        self.location.bounds = Rect {
            x: x + 4,
            y: toolbar_y + 6,
            width: width.saturating_sub(x as u32 + 14),
            height: 22,
        };
        let pane_top = toolbar_y + TOOLBAR_HEIGHT;
        self.sidebar.set_bounds(Rect {
            x: 0,
            y: pane_top,
            width: SIDEBAR_WIDTH,
            height: height.saturating_sub(pane_top as u32 + STATUS_HEIGHT),
        });
        let list_top = pane_top + HEADER_HEIGHT;
        self.list.set_bounds(Rect {
            x: SIDEBAR_WIDTH as i32 + 1,
            y: list_top,
            width: width.saturating_sub(SIDEBAR_WIDTH + 2),
            height: height.saturating_sub(list_top as u32 + STATUS_HEIGHT + 1),
        });
        let status_y = height as i32 - STATUS_HEIGHT as i32;
        self.cancel.bounds = Rect {
            x: width as i32 - 78,
            y: status_y + 2,
            width: 70,
            height: 20,
        };
        self.progress.bounds = Rect {
            x: width as i32 - 250,
            y: status_y + 6,
            width: 160,
            height: 12,
        };
        if let Some((dialog, _)) = &mut self.dialog {
            dialog.layout(self.window);
        }
    }

    fn sync_focus(&mut self) {
        let focused = self.focus.focused();
        self.list.focused = focused == Some(LIST_ID);
        self.sidebar.focused = focused == Some(PLACES_ID);
        self.location.focused = focused == Some(LOCATION_ID);
        for button in [
            &mut self.back,
            &mut self.forward,
            &mut self.up,
            &mut self.home,
        ] {
            button.focused = focused == Some(button.id);
        }
    }

    fn toolbar_button(&self, id: u64) -> &Button {
        match id {
            BACK_ID => &self.back,
            FORWARD_ID => &self.forward,
            UP_ID => &self.up,
            _ => &self.home,
        }
    }

    fn selected_rows(&self) -> Vec<&Row> {
        self.list
            .selection()
            .into_iter()
            .filter_map(|index| self.rows.get(index))
            .collect()
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        self.selected_rows()
            .iter()
            .map(|row| row.path.clone())
            .collect()
    }

    fn enabled(&self, command: Command) -> bool {
        if self.remote.is_some()
            && !matches!(
                command,
                Command::Close
                    | Command::SelectAll
                    | Command::Refresh
                    | Command::ToggleHidden
                    | Command::ToggleIcons
                    | Command::Back
                    | Command::Forward
                    | Command::Up
                    | Command::Home
                    | Command::GoTrash
                    | Command::MountVolume
                    | Command::UnmountVolume
                    | Command::EjectVolume
            )
        {
            // A network listing is read-only: no file operations.
            return false;
        }
        let selected = !self.list.selection().is_empty();
        let busy = self.running.is_some();
        match command {
            Command::NewFolder | Command::Paste => {
                !self.in_trash
                    && !busy
                    && (command == Command::NewFolder || self.clipboard.is_some())
            }
            Command::Open => selected && !self.in_trash,
            Command::Rename => self.list.selection().len() == 1 && !self.in_trash && !busy,
            Command::Trash | Command::Cut => selected && !self.in_trash && !busy,
            Command::Copy => selected && !self.in_trash,
            Command::DeletePermanently => selected && !busy,
            Command::Restore => selected && self.in_trash && !busy,
            Command::Properties => selected,
            Command::Back => self.in_trash || self.state.back_target().is_some(),
            Command::Forward => !self.in_trash && self.state.forward_target().is_some(),
            Command::Up => !self.in_trash && self.state.parent().is_some(),
            Command::MountVolume => self
                .volume_target()
                .is_some_and(|device| device.mount.is_none()),
            Command::UnmountVolume => self
                .volume_target()
                .is_some_and(|device| device.mount.is_some() && !busy),
            Command::EjectVolume => self
                .volume_target()
                .is_some_and(|device| device.ejectable && !busy),
            Command::EmptyTrash => !busy,
            Command::SelectAll => !self.rows.is_empty(),
            Command::Compress | Command::CompressTarGz => selected && !self.in_trash && !busy,
            Command::Extract => {
                selected
                    && !self.in_trash
                    && !busy
                    && self.selected_rows().iter().all(|row| {
                        row.kind == Kind::File && archive::format_of(&row.name).is_some()
                    })
            }
            _ => true,
        }
    }

    fn refresh_controls(&mut self) {
        let flags: Vec<Vec<(bool, bool)>> = MENUS
            .iter()
            .map(|spec| {
                spec.iter()
                    .map(|(_, _, command)| match command {
                        Some(command) => (
                            self.enabled(*command),
                            *command == Command::ToggleHidden && self.show_hidden,
                        ),
                        None => (false, false),
                    })
                    .collect()
            })
            .collect();
        for (menu, flags) in self.menu.menus.iter_mut().zip(flags) {
            for (item, (enabled, checked)) in menu.items.iter_mut().zip(flags) {
                if !item.separator {
                    item.enabled = enabled;
                    item.checked = checked;
                }
            }
        }
        for (menu, spec) in self.menu.menus.iter_mut().zip(MENUS) {
            for (item, (_, _, command)) in menu.items.iter_mut().zip(spec.iter()) {
                item.checkable = *command == Some(Command::ToggleHidden);
            }
        }
        self.back.enabled = self.enabled(Command::Back);
        self.forward.enabled = self.enabled(Command::Forward);
        self.up.enabled = self.enabled(Command::Up);
        self.home.enabled = true;
        let here = (!self.in_trash).then(|| self.state.current.clone());
        // The unavailable row and Trash both have no path; only a real place can match.
        match self
            .places
            .iter()
            .position(|place| !place.unavailable && place.path == here)
        {
            Some(index)
                if self.sidebar.cursor() != Some(index) || self.sidebar.selection().len() != 1 =>
            {
                self.sidebar.select_only(index)
            }
            Some(_) => {}
            None => self.sidebar.clear_selection(),
        }
    }

    /// Rebuild rows from the model, keeping the selection by path.
    fn rebuild_rows(&mut self) {
        self.state.settle();
        // A requested selection (e.g. the child just left) is kept until its row
        // appears, or the listing completes, since it may arrive on a later page.
        let requested: Vec<PathBuf> = self.select_after.clone();
        let mut paths: Vec<PathBuf> = requested.clone();
        if paths.is_empty() {
            paths = self.selected_paths();
        }
        // A set, so each row is checked in constant time. A Vec here made
        // Select All on a large folder quadratic (rows × selected paths).
        let keep: HashSet<PathBuf> = paths.into_iter().collect();
        self.rows = if self.in_trash {
            trash::list()
                .into_iter()
                .map(|item| Row {
                    name: item.original.file_name().map_or_else(
                        || item.id.clone(),
                        |name| name.to_string_lossy().into_owned(),
                    ),
                    path: item.file(),
                    kind: if item.file().is_dir() {
                        Kind::Directory
                    } else {
                        Kind::File
                    },
                    size: String::new(),
                    modified: item.deleted.replace('T', " "),
                    modified_at: None,
                    identity: None,
                    kind_text: format!(
                        "from {}",
                        item.original
                            .parent()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default()
                    ),
                    icons: if item.file().is_dir() {
                        vec!["folder".into()]
                    } else {
                        file_icons(&mime::guess(&item.original))
                    },
                    trash: Some(item),
                })
                .collect()
        } else if let Some(remote) = &self.remote {
            remote.names.iter().map(|name| remote_row(name)).collect()
        } else {
            self.state
                .entries
                .iter()
                .filter(|entry| self.show_hidden || !entry.is_hidden())
                .map(row_for)
                .collect()
        };
        self.rows_built_from = self.state.entries.len();
        // The rows may now be different items; ids handed out before this
        // point must not select rows of the new listing.
        self.list.invalidate_rows();
        self.list.set_len(self.rows.len());
        let indices: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| keep.contains(&row.path))
            .map(|(index, _)| index)
            .collect();
        self.list.set_selection(&indices);
        if !requested.is_empty() {
            let row_paths: HashSet<&PathBuf> = self.rows.iter().map(|row| &row.path).collect();
            let found = requested
                .iter()
                .filter(|path| row_paths.contains(path))
                .count();
            if !self.state.more || found == requested.len() {
                self.select_after.clear();
            }
        }
        self.refresh_controls();
    }

    fn set_status(&mut self, text: impl Into<String>) {
        self.status = text.into();
    }

    fn item_count_status(&mut self) {
        if self.state.more && !self.in_trash {
            self.status = format!("Loading… {} items so far", self.state.entries.len());
            return;
        }
        let count = self.rows.len();
        let selected = self.list.selection().len();
        let place = if self.in_trash {
            "in the Trash"
        } else if self.remote.is_some() {
            "on the server"
        } else {
            ""
        };
        self.status = match (count, selected) {
            (0, _) if self.in_trash => "The Trash is empty".into(),
            (0, _) if self.remote.is_some() => "This location has no items".into(),
            (0, _) => "This folder is empty".into(),
            (_, 0) => format!("{count} item{} {place}", if count == 1 { "" } else { "s" }),
            (_, n) => format!("{n} of {count} selected"),
        };
    }

    // ----- navigation ----------------------------------------------------

    /// The location bar named a network address: list it on the network worker.
    fn request_network(&mut self, text: &str) {
        match Location::parse(text) {
            Ok(location) => {
                self.sign_in_attempts = 0;
                self.list_network(location);
            }
            Err(error) => self.set_status(error.to_string()),
        }
    }

    /// Start listing `location`. Local scans still in flight are dropped so they
    /// cannot replace this view when they finish.
    fn list_network(&mut self, location: Location) {
        self.list_network_with(location, None);
    }

    /// As [`Self::list_network`], signing in first when `credentials` are given.
    fn list_network_with(&mut self, location: Location, credentials: Option<network::Credentials>) {
        let seq = self.serial.wrapping_add(1);
        match self.lister.request_with(seq, location.clone(), credentials) {
            Ok(()) => {
                self.serial = seq;
                self.pending_scan = None;
                let shown = location.display();
                self.pending_remote = Some((seq, location));
                self.location.set_text(&shown);
                self.set_status(format!("Connecting to {shown}…"));
            }
            Err(message) => self.set_status(message),
        }
    }

    /// A network listing finished. Failures are shown as text and in a dialog;
    /// the folder on screen stays as it was.
    fn apply_network(&mut self, (seq, location, result): network::Answer) {
        if self.pending_remote.as_ref().map(|(pending, _)| *pending) != Some(seq) {
            return; // Stale: the user has already moved on.
        }
        self.pending_remote = None;
        match result {
            Ok(names) => {
                let shown = location.display();
                self.in_trash = false;
                self.remote = Some(RemoteView { location, names });
                self.list.reset(0);
                self.location.set_text(&shown);
                self.rebuild_rows();
                if !self.rows.is_empty() {
                    self.list.select_only(0);
                }
                self.item_count_status();
            }
            Err(
                error @ (network::NetError::SignInRequired | network::NetError::SignInRejected),
            ) if self.sign_in_attempts < MAX_SIGN_IN_ATTEMPTS => {
                self.set_status(error.to_string());
                self.ask_sign_in(location, &error);
            }
            Err(error) => {
                let text = error.to_string();
                self.set_status(text.clone());
                self.message("Can't open this location", &text);
            }
        }
        self.refresh_controls();
    }

    /// Ask for what the server wants: the user name first when the address has
    /// none, then the password. The password field is masked, never copied and
    /// not exposed to assistive technology; the answer goes to the network
    /// worker and nowhere else.
    fn ask_sign_in(&mut self, location: Location, error: &network::NetError) {
        self.sign_in_attempts += 1;
        let host = location.host.clone();
        let retry = matches!(error, network::NetError::SignInRejected);
        let (dialog, pending) = match location.user.clone() {
            Some(user) => (
                Dialog::new(
                    DIALOG_ID,
                    &format!("Sign in to {host}"),
                    &if retry {
                        format!("{error} Enter the password for {user} on {host} again.")
                    } else {
                        format!("{host} asks you to sign in. Enter the password for {user}.")
                    },
                    &["Cancel", "Sign In"],
                )
                .with_secret_field("Password"),
                Pending::SignInPassword(location, user),
            ),
            None => (
                Dialog::new(
                    DIALOG_ID,
                    &format!("Sign in to {host}"),
                    &if retry {
                        format!("{error} Enter the user name for {host}.")
                    } else {
                        format!("{host} asks you to sign in. Enter your user name.")
                    },
                    &["Cancel", "Next"],
                )
                .with_field("User name", ""),
                Pending::SignInUser(location),
            ),
        };
        let mut dialog = dialog;
        dialog.layout(self.window);
        self.dialog = Some((dialog, pending));
    }

    fn request(&mut self, path: PathBuf, mode: Navigation) {
        let seq = self.serial.wrapping_add(1);
        match self.scanner.request(seq, path.clone()) {
            Ok(()) => {
                self.serial = seq;
                // A read started now sees every change made so far.
                self.refresh_after_scan = false;
                self.pending_remote = None;
                self.pending_scan = Some(PendingScan {
                    seq,
                    path,
                    mode,
                    started: false,
                });
                self.set_status("Reading folder…");
            }
            Err(message) => self.set_status(message),
        }
    }

    /// Apply one page of a folder read. The first page changes folder and
    /// history; later pages merge in until the listing is complete.
    fn apply_scan(&mut self, (seq, path, page): worker::ScanResult) {
        let Some(pending) = self.pending_scan.clone() else {
            return;
        };
        if seq != pending.seq || path != pending.path {
            return; // A stale page must not rewrite navigation.
        }
        let page = match page {
            Ok(page) => page,
            Err(error) => return self.scan_failed(&pending, &error),
        };
        if !pending.started {
            let changed_folder =
                path != self.state.current || self.in_trash || self.remote.is_some();
            // A local folder replaces any network listing on screen.
            self.remote = None;
            if !self.state.begin(path.clone(), pending.mode) {
                self.pending_scan = None;
                self.set_status("Navigation changed while reading; try again.");
                self.refresh_controls();
                return;
            }
            // The rows describe the previous folder until they are rebuilt here.
            self.rows_built_from = 0;
            if changed_folder {
                self.in_trash = false;
                self.list.reset(0);
                if let Some(watcher) = &self.watcher {
                    watcher.watch(&path);
                }
            }
            self.location.set_text(&path.to_string_lossy());
            self.pending_scan = Some(PendingScan {
                started: true,
                ..pending
            });
        }
        self.state.extend(page.entries, page.more);
        let finished = !page.more;
        if finished {
            self.pending_scan = None;
        }
        let loaded = self.state.entries.len();
        if model::should_refresh_rows(loaded, self.rows_built_from, self.state.more) {
            self.rebuild_rows();
            if self.list.selection().is_empty() && !self.rows.is_empty() {
                self.list.select_only(0);
            }
        }
        self.item_count_status();
        self.refresh_controls();
        if finished && std::mem::take(&mut self.refresh_after_scan) && !self.in_trash {
            self.request(self.state.current.clone(), Navigation::Refresh);
        }
    }

    /// A read failed. Before the first page nothing changed; after it, the
    /// partial listing is dropped rather than shown as a complete folder.
    fn scan_failed(&mut self, pending: &PendingScan, error: &std::io::Error) {
        self.pending_scan = None;
        self.refresh_after_scan = false;
        if pending.started {
            self.state.abandon();
            self.rebuild_rows();
            self.set_status(format!("Cannot finish reading folder: {error}"));
        } else if self.state.more && !self.in_trash {
            // The folder on screen is still a partial listing whose worker was
            // stopped by this request. Read it again rather than show "Loading…"
            // with no pages coming.
            let current = self.state.current.clone();
            self.location.set_text(&current.to_string_lossy());
            self.request(current, Navigation::Refresh);
            self.set_status(format!("Cannot read folder: {error}"));
        } else {
            self.set_status(format!("Cannot read folder: {error}"));
            self.location
                .set_text(&self.state.current.to_string_lossy());
        }
        self.refresh_controls();
    }

    /// Open sidebar place `index`.
    fn go_place(&mut self, index: usize) {
        // An unmounted removable device is mounted; the folder opens when the
        // mount comes back.
        if let Some(device) = self
            .places
            .get(index)
            .filter(|place| place.path.is_none())
            .and_then(|place| place.device.clone())
        {
            return self.volume_action(devices::Action::Mount, device);
        }
        match self.places.get(index).map(|place| place.path.clone()) {
            Some(Some(path)) if self.in_trash || path != self.state.current => {
                self.request(path, Navigation::New)
            }
            Some(None) if !self.in_trash && !self.places[index].unavailable => self.go_trash(),
            _ => {}
        }
    }

    fn go_trash(&mut self) {
        self.in_trash = true;
        self.list.reset(0);
        self.location.set_text("Trash");
        self.rebuild_rows();
        if !self.rows.is_empty() {
            self.list.select_only(0);
        }
        self.item_count_status();
    }

    fn open_rows(&mut self) {
        let rows: Vec<Row> = self.selected_rows().into_iter().cloned().collect();
        if rows.is_empty() {
            self.set_status("Select something to open first.");
            return;
        }
        if self.in_trash {
            self.set_status("Restore items from the Trash to open them.");
            return;
        }
        // One folder navigates; files open in their applications.
        // Check the listed identity before navigating too: a folder replaced
        // since it was read must not be entered.
        if let Some(folder) = rows.iter().find(|row| row.kind == Kind::Directory) {
            if !self.listed_unchanged(&folder.path) {
                self.set_status(
                    "This item changed since the folder was read. Refresh and try again.",
                );
                return;
            }
            self.request(folder.path.clone(), Navigation::New);
            return;
        }
        for row in rows.iter().take(16) {
            // Only open the item that was listed: the name may since have been
            // replaced by another item (new device and inode).
            if !self.listed_unchanged(&row.path) {
                self.set_status(
                    "This item changed since the folder was read. Refresh and try again.",
                );
                return;
            }
            self.open_path(&row.path, row.kind);
        }
    }

    /// Whether the item at `path` still has the device and inode it had when
    /// its folder was read.
    fn listed_unchanged(&self, path: &Path) -> bool {
        self.state
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .is_some_and(|entry| model::identity_of(path).ok() == Some(entry.identity))
    }

    fn open_path(&mut self, path: &Path, kind: Kind) {
        if kind == Kind::Symlink {
            // An explicit open follows the link once, to its real location.
            match std::fs::canonicalize(path) {
                Ok(real) if real.is_dir() => return self.request(real, Navigation::New),
                Ok(real) => return self.open_path(&real, Kind::File),
                Err(error) => return self.set_status(format!("The link is broken: {error}")),
            }
        }
        if kind == Kind::Other {
            return self.set_status("Special files can't be opened.");
        }
        let content_type = mime::guess(path);
        match mime::open(path) {
            Some(name) => self.set_status(format!(
                "Opening “{}” with {name}",
                path.file_name().unwrap_or_default().to_string_lossy()
            )),
            None => self.set_status(format!(
                "No application is set to open {} files.",
                mime::describe(&content_type)
            )),
        }
    }

    // ----- operations ----------------------------------------------------

    fn start(&mut self, operation: Operation) {
        if self.running.is_some() {
            self.set_status("Wait for the current operation to finish.");
            return;
        }
        let label = operation.verb().to_owned();
        match worker::start(operation, self.slot.clone()) {
            Ok((job, results)) => {
                self.set_status(format!("{label}…"));
                self.running = Some(Running {
                    job,
                    results,
                    label,
                });
            }
            Err(error) => self.message("Can't start the operation", &error.to_string()),
        }
        self.refresh_controls();
    }

    fn finish(&mut self, done: Finished) {
        self.running = None;
        let completed = done.completed;
        // Said in a dialog: the listing that follows overwrites the status bar.
        let left_out = match done.skipped {
            0 => None,
            count => Some(format!(
                "{count} {} in the archive {} not extracted: unsafe paths, links that leave the folder, hard links, device files or repeated names.",
                if count == 1 { "item" } else { "items" },
                if count == 1 { "was" } else { "were" },
            )),
        };
        // A conflict after some entries committed: those are not asked about or
        // retried. Their cut items leave the clipboard, and the question covers
        // only the rest.
        let (result, operation) = match done.result {
            Err(OpError::ExistsAfter(path, committed)) => {
                if let Operation::Move { .. } = done.operation {
                    if let Some((clip, true)) = self.clipboard.clone() {
                        let remaining: Vec<PathBuf> = clip
                            .into_iter()
                            .filter(|p| !committed.contains(p))
                            .collect();
                        self.clipboard = (!remaining.is_empty()).then_some((remaining, true));
                    }
                }
                (
                    Err(OpError::Exists(path)),
                    done.operation.without_sources(&committed),
                )
            }
            other => (other, done.operation),
        };
        match result {
            Ok(paths) => {
                if let Operation::Move { .. } = &operation {
                    // Only the cut items this move reports as moved leave the file
                    // clipboard. Items it skipped stay on it, and a move of other
                    // items (a drag) leaves a pending cut alone. The move's own list
                    // is used, not the disk: another process may have re-created a
                    // source path since. One set lookup per entry keeps a
                    // 100,000-file cut linear.
                    if let Some((clip, true)) = self.clipboard.clone() {
                        let moved: HashSet<&PathBuf> = completed.iter().collect();
                        let remaining: Vec<PathBuf> = clip
                            .into_iter()
                            .filter(|path| !moved.contains(path))
                            .collect();
                        self.clipboard = (!remaining.is_empty()).then_some((remaining, true));
                    }
                }
                self.select_after = paths;
                self.set_status(format!("{} finished", operation.verb()));
            }
            Err(OpError::Exists(path))
                if matches!(operation, Operation::Copy { .. } | Operation::Move { .. }) =>
            {
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let mut dialog = Dialog::new(
                    DIALOG_ID,
                    "An item with this name already exists",
                    &format!("“{name}” already exists in “{}”. Replace it, keep both, or skip the items that conflict?", path.parent().map(|p| p.display().to_string()).unwrap_or_default()),
                    &["Cancel", "Skip", "Keep Both", "Replace"],
                );
                dialog.set_default(2);
                dialog.layout(self.window);
                self.dialog = Some((dialog, Pending::Conflict(operation)));
            }
            Err(OpError::Cancelled) => self.set_status(format!("{} cancelled", operation.verb())),
            Err(error) => self.message(&format!("{} failed", operation.verb()), &error.to_string()),
        }
        // A later archive can fail after an earlier one left entries out; the
        // error above then takes the dialog, and the count joins it.
        if let Some(text) = left_out {
            match &mut self.dialog {
                Some((dialog, Pending::Message)) => {
                    dialog.message = format!("{}\n{text}", dialog.message);
                    dialog.layout(self.window);
                }
                _ => self.message("Some items were not extracted", &text),
            }
        }
        self.refresh_listing();
    }

    fn refresh_listing(&mut self) {
        if self.in_trash {
            self.rebuild_rows();
            self.item_count_status();
        } else if self.pending_scan.is_none() {
            self.request(self.state.current.clone(), Navigation::Refresh);
        } else {
            self.refresh_after_scan = true;
        }
    }

    fn message(&mut self, title: &str, text: &str) {
        let mut dialog = Dialog::new(DIALOG_ID, title, text, &["OK"]);
        dialog.layout(self.window);
        self.dialog = Some((dialog, Pending::Message));
    }

    fn run(&mut self, command: Command, control: &mut Control) {
        if self.remote.is_some() && command == Command::Open {
            // Said even though Open is disabled, so the keyboard shortcut explains itself.
            self.set_status(
                "Network folders can't be opened yet. Type a deeper address in the location bar.",
            );
            return;
        }
        if !self.enabled(command) {
            return;
        }
        match command {
            Command::NewFolder => match ops::new_folder(&self.state.current) {
                Ok(path) => {
                    self.select_after = vec![path.clone()];
                    self.refresh_listing();
                    self.ask_rename(path);
                }
                Err(error) => self.message("Can't create a folder", &error.to_string()),
            },
            Command::Open => self.open_rows(),
            Command::Rename => {
                if let Some(path) = self.selected_paths().into_iter().next() {
                    self.ask_rename(path);
                }
            }
            Command::Trash => {
                let paths = self.selected_paths();
                self.start(Operation::Trash(paths));
            }
            Command::Compress | Command::CompressTarGz => {
                let format = if command == Command::Compress {
                    archive::Format::Zip
                } else {
                    archive::Format::TarGz
                };
                self.start(Operation::Compress {
                    sources: self.selected_paths(),
                    dest: self.state.current.clone(),
                    format,
                });
            }
            Command::Extract => {
                let archives = self.selected_paths();
                self.start(Operation::Extract(archives));
            }
            Command::DeletePermanently => {
                let rows: Vec<Row> = self.selected_rows().into_iter().cloned().collect();
                let what = if rows.len() == 1 {
                    format!("“{}”", rows[0].name)
                } else {
                    format!("these {} items", rows.len())
                };
                let mut dialog = Dialog::new(
                    DIALOG_ID,
                    "Delete permanently?",
                    &format!(
                        "Are you sure you want to permanently delete {what}? This can't be undone."
                    ),
                    &["Cancel", "Delete"],
                );
                // Destructive: Enter must not delete by accident.
                dialog.set_default(0);
                dialog.layout(self.window);
                let pending = if self.in_trash {
                    Pending::ConfirmErase(rows.into_iter().filter_map(|row| row.trash).collect())
                } else {
                    Pending::ConfirmDelete(rows.into_iter().map(|row| row.path).collect())
                };
                self.dialog = Some((dialog, pending));
            }
            Command::Close => control.quit(),
            Command::Cut | Command::Copy => {
                let paths = self.selected_paths();
                let text = paths
                    .iter()
                    .map(|p| p.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("\n");
                control.set_clipboard(&text);
                let cut = command == Command::Cut;
                self.set_status(format!(
                    "{} {} item{} — paste in another folder",
                    if cut { "Cut" } else { "Copied" },
                    paths.len(),
                    if paths.len() == 1 { "" } else { "s" }
                ));
                self.clipboard = Some((paths, cut));
            }
            Command::Paste => {
                if let Some((sources, cut)) = self.clipboard.clone() {
                    let dest = self.state.current.clone();
                    self.start(if cut {
                        Operation::Move {
                            sources,
                            dest,
                            conflict: Conflict::Ask,
                        }
                    } else {
                        Operation::Copy {
                            sources,
                            dest,
                            conflict: Conflict::Ask,
                        }
                    });
                }
            }
            Command::SelectAll => {
                self.list.select_all();
                self.item_count_status();
            }
            Command::ToggleHidden => {
                self.show_hidden = !self.show_hidden;
                self.rebuild_rows();
                self.item_count_status();
            }
            Command::Refresh => {
                self.reload_volumes();
                if let Some(remote) = &self.remote {
                    let location = remote.location.clone();
                    self.list_network(location);
                } else {
                    self.refresh_listing();
                }
            }
            Command::Properties => self.show_properties(),
            Command::ToggleIcons => self.set_icon_view(!self.icon_view),
            Command::Back => {
                if self.in_trash {
                    self.request(self.state.current.clone(), Navigation::Refresh);
                } else if let Some(path) = self.state.back_target().map(Path::to_path_buf) {
                    self.request(path, Navigation::Back);
                }
            }
            Command::Forward => {
                if let Some(path) = self.state.forward_target().map(Path::to_path_buf) {
                    self.request(path, Navigation::Forward);
                }
            }
            Command::Up => {
                if let Some(path) = self.state.parent() {
                    self.select_after = vec![self.state.current.clone()];
                    self.request(path, Navigation::New);
                }
            }
            Command::Home => match std::env::var_os("HOME") {
                Some(home) => {
                    let home = model::normalize_startup(PathBuf::from(home));
                    self.request(home, Navigation::New)
                }
                None => self.set_status("HOME is not set."),
            },
            Command::GoTrash => self.go_trash(),
            Command::MountVolume | Command::UnmountVolume | Command::EjectVolume => {
                let action = match command {
                    Command::MountVolume => devices::Action::Mount,
                    Command::UnmountVolume => devices::Action::Unmount,
                    _ => devices::Action::Eject,
                };
                if let Some(device) = self.volume_target() {
                    self.volume_action(action, device);
                }
            }
            Command::Restore => {
                let items = self
                    .selected_rows()
                    .into_iter()
                    .filter_map(|row| row.trash.clone())
                    .collect();
                self.start(Operation::Restore(items));
            }
            Command::EmptyTrash => {
                let mut dialog = Dialog::new(
                    DIALOG_ID,
                    "Empty the Trash?",
                    "All items in the Trash will be permanently deleted. This can't be undone.",
                    &["Cancel", "Empty Trash"],
                );
                dialog.set_default(0);
                dialog.layout(self.window);
                self.dialog = Some((dialog, Pending::ConfirmEmpty));
            }
        }
        self.refresh_controls();
    }

    fn ask_rename(&mut self, path: PathBuf) {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut dialog = Dialog::new(
            DIALOG_ID,
            "Rename",
            &format!("Enter a new name for “{name}”."),
            &["Cancel", "Rename"],
        )
        .with_field("Name", &name);
        // Select the name without its extension, as people usually keep it.
        if let Some(field) = &mut dialog.field {
            if let Some(dot) = name.rfind('.').filter(|&dot| dot > 0) {
                field.select(0, dot);
            }
        }
        dialog.layout(self.window);
        self.dialog = Some((dialog, Pending::Rename(path)));
    }

    fn dialog_choice(&mut self, pending: Pending, index: usize, text: Option<String>) {
        match pending {
            Pending::Rename(path) if index == 1 => {
                let name = text.unwrap_or_default();
                match ops::rename(&path, name.trim()) {
                    Ok(new_path) => {
                        self.select_after = vec![new_path];
                        self.refresh_listing();
                    }
                    Err(error) => self.message("Can't rename", &error.to_string()),
                }
            }
            Pending::Conflict(operation) => {
                let policy = match index {
                    1 => Some(Conflict::Skip),
                    2 => Some(Conflict::KeepBoth),
                    3 => Some(Conflict::Replace),
                    _ => None,
                };
                match policy {
                    Some(policy) => self.start(operation.with_conflict(policy)),
                    None => self.set_status(format!("{} cancelled", operation.verb())),
                }
            }
            Pending::ConfirmDelete(paths) if index == 1 => self.start(Operation::Delete(paths)),
            Pending::ConfirmErase(items) if index == 1 => self.start(Operation::Erase(items)),
            Pending::ConfirmEmpty if index == 1 => self.start(Operation::EmptyTrash),
            Pending::SignInUser(location) if index == 1 => {
                let user = text.unwrap_or_default();
                let user = user.trim();
                if user.is_empty() {
                    self.set_status("Sign-in cancelled: no user name was entered.");
                } else {
                    let mut dialog = Dialog::new(
                        DIALOG_ID,
                        &format!("Sign in to {}", location.host),
                        &format!("Enter the password for {user} on {}.", location.host),
                        &["Cancel", "Sign In"],
                    )
                    .with_secret_field("Password");
                    dialog.layout(self.window);
                    self.dialog =
                        Some((dialog, Pending::SignInPassword(location, user.to_owned())));
                }
            }
            Pending::SignInPassword(location, user) if index == 1 => {
                // The text moves into a type that wipes itself and never
                // prints; the dialog (and its field) is already gone.
                let credentials = network::Credentials::new(&user, text.unwrap_or_default());
                self.list_network_with(location, Some(credentials));
            }
            Pending::SignInUser(_) | Pending::SignInPassword(..) => {
                self.set_status("Sign-in cancelled.");
            }
            _ => {}
        }
    }

    fn open_context_menu(&mut self, x: i32, y: i32) {
        self.menu_device = None;
        let spec: Vec<(&str, Option<Command>)> = if self.in_trash {
            vec![
                ("Restore", Some(Command::Restore)),
                ("Delete Permanently…", Some(Command::DeletePermanently)),
                ("", None),
                ("Empty Trash…", Some(Command::EmptyTrash)),
            ]
        } else if self.list.selection().is_empty() {
            vec![
                ("New Folder", Some(Command::NewFolder)),
                ("Paste", Some(Command::Paste)),
                ("", None),
                ("Show Hidden Files", Some(Command::ToggleHidden)),
                ("Refresh", Some(Command::Refresh)),
            ]
        } else {
            vec![
                ("Open", Some(Command::Open)),
                ("Rename…", Some(Command::Rename)),
                ("", None),
                ("Compress", Some(Command::Compress)),
                ("Extract Here", Some(Command::Extract)),
                ("", None),
                ("Cut", Some(Command::Cut)),
                ("Copy", Some(Command::Copy)),
                ("Paste", Some(Command::Paste)),
                ("", None),
                ("Move to Trash", Some(Command::Trash)),
            ]
        };
        self.context.items = spec
            .iter()
            .map(|(label, command)| match command {
                None => MenuItem::separator(),
                Some(command) => MenuItem::new(label)
                    .enabled(self.enabled(*command))
                    .checked(*command == Command::ToggleHidden && self.show_hidden),
            })
            .collect();
        self.context_commands = spec.iter().map(|(_, command)| *command).collect();
        self.context.open_at(x, y, self.window);
    }

    // ----- icon view and thumbnails ---------------------------------------

    fn set_icon_view(&mut self, on: bool) {
        self.icon_view = on;
        self.list.row_height = if on { ICON_CELL_HEIGHT } else { ROW_HEIGHT };
        self.list.set_cell_width(on.then_some(ICON_CELL_WIDTH));
        self.refresh_controls();
    }

    /// The image for each visible cell: a fresh thumbnail, else the theme
    /// icon. Requests thumbnails that are missing (decoded off the UI thread).
    fn cell_art(&mut self, scale: u32) -> HashMap<usize, Image> {
        let mut art = HashMap::new();
        for index in self.list.visible_rows() {
            let Some(row) = self.rows.get(index) else {
                continue;
            };
            let (path, version, kind, names) = (
                row.path.clone(),
                (row.modified_at, row.identity),
                row.kind,
                row.icons.clone(),
            );
            if kind == Kind::File && thumbs::format_of(&path).is_some() {
                match self.thumbs.lookup(&path, version) {
                    Lookup::Image(image) => {
                        art.insert(index, image.clone());
                        continue;
                    }
                    Lookup::Missing => self.request_thumb(path, version),
                    Lookup::Failed => {}
                }
            }
            if let Some(icon) = self.icon_sized(&names, ICON_SIZE, scale) {
                art.insert(index, icon);
            }
        }
        art
    }

    fn request_thumb(&mut self, path: PathBuf, version: thumbs::Version) {
        if self.thumb_inflight.contains_key(&path)
            || self.thumb_rejected.get(&path) == Some(&version)
        {
            return;
        }
        let Some(worker) = &self.thumb_worker else {
            return;
        };
        // A full queue is not an error: the next repaint asks again.
        if worker.request(path.clone(), version) {
            self.thumb_inflight.insert(path, version);
        }
    }

    fn paint_icon_cells(
        &self,
        surface: &RasterSurface,
        cells: &HashMap<usize, Image>,
    ) -> Result<(), RenderError> {
        let colors = palette();
        let rows = &self.rows;
        let font = &self.font;
        self.list.paint(surface, |surface, index, rect, selected| {
            let row = &rows[index];
            let ink = if selected {
                colors.selection_ink
            } else {
                colors.ink
            };
            let side = THUMB_BOX as i32;
            let box_x = rect.x + (rect.width as i32 - side) / 2;
            let box_y = rect.y + 4;
            match cells.get(&index) {
                Some(image) => {
                    let (w, h) = thumbs::fit(image.width(), image.height(), THUMB_BOX);
                    surface.draw_image_scaled(
                        image,
                        box_x + (side - w as i32) / 2,
                        box_y + (side - h as i32) / 2,
                        w,
                        h,
                    )?;
                }
                None => {
                    let glyph = Rect {
                        x: box_x + 8,
                        y: box_y + 8,
                        width: 32,
                        height: 32,
                    };
                    let fill = if row.kind == Kind::Directory {
                        colors.thumb
                    } else {
                        colors.content
                    };
                    surface.fill_rect(glyph, fill)?;
                    surface.stroke_rect(glyph, colors.ink)?;
                }
            }
            let room = rect.width as i32 - 6;
            let label_area = Rect {
                x: rect.x + 3,
                y: rect.y + side + 8,
                width: room.max(1) as u32,
                height: 18,
            };
            let shown = fit_with_ellipsis(&row.name, font, label_area.width as f32);
            let label_w = measure(&shown, font).width as i32;
            let label_x = rect.x + 3 + (room - label_w).max(0) / 2;
            surface.with_clip(label_area, || {
                surface.draw_text(&shown, label_x, label_area.y + 1, font, ink)
            })
        })
    }

    // ----- drag and drop ----------------------------------------------------

    /// Drag from the list. Returns true when the event belongs to a drag.
    fn drag_event(&mut self, event: &Event, modifiers: Modifiers) -> bool {
        match event {
            Event::PointerPressed {
                x,
                y,
                button: PointerButton::Primary,
            } => {
                self.drag = None;
                let row = if self.list.scroll().content_area().contains(*x, *y) {
                    self.list.row_at(*x, *y)
                } else {
                    None
                };
                let Some(index) = row.filter(|_| !self.in_trash) else {
                    return false;
                };
                let selected = self.list.selection().contains(&index);
                // Ctrl and Shift presses keep their list meaning (toggle, range);
                // only a plain press on a multi-selection is held back.
                let plain = !modifiers.control && !modifiers.shift;
                let in_multi_selection = plain && selected && self.list.selection().len() > 1;
                let sources = if selected {
                    self.selected_paths()
                } else {
                    vec![self.rows[index].path.clone()]
                };
                self.drag = Some(Drag {
                    start: (*x, *y),
                    active: false,
                    sources,
                    press_row: in_multi_selection.then(|| self.rows[index].path.clone()),
                });
                in_multi_selection
            }
            Event::PointerMoved { x, y } => {
                let Some(drag) = self.drag.clone() else {
                    return false;
                };
                let moved = (x - drag.start.0).abs().max((y - drag.start.1).abs());
                if !drag.active && moved >= DRAG_THRESHOLD {
                    self.drag = Some(Drag {
                        active: true,
                        ..drag
                    });
                }
                if self.drag.as_ref().is_some_and(|drag| drag.active) {
                    let text = match self.drop_target(*x, *y) {
                        Some((name, _)) => {
                            format!("Drop onto “{name}” to copy (hold Shift to move)")
                        }
                        None => "Drag onto a folder or a place to copy the selection".into(),
                    };
                    self.set_status(text);
                    return true;
                }
                false
            }
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Primary,
            } => {
                let Some(drag) = self.drag.take() else {
                    return false;
                };
                if !drag.active {
                    if let Some(path) = drag.press_row {
                        // A held-back press on a multi-selection is a click on that row.
                        if let Some(index) = self.rows.iter().position(|row| row.path == path) {
                            self.list.select_only(index);
                        }
                        return true;
                    }
                    return false;
                }
                self.finish_drag(*x, *y, modifiers.shift, &drag.sources);
                true
            }
            _ => false,
        }
    }

    /// The folder under `(x, y)`: a folder row or a sidebar place with a path.
    fn drop_target(&self, x: i32, y: i32) -> Option<(String, PathBuf)> {
        if let Some(index) = self.list.row_at(x, y) {
            let row = self.rows.get(index)?;
            return (row.kind == Kind::Directory).then(|| (row.name.clone(), row.path.clone()));
        }
        let index = self.sidebar.row_at(x, y)?;
        let place = self.places.get(index)?;
        place.path.clone().map(|path| (place.name.clone(), path))
    }

    /// Where a drop from another program's window at `(x, y)` would go: a
    /// folder row or place under the pointer, else the folder on screen.
    /// Trash and network views take no drops.
    fn external_drop_dest(&self, x: i32, y: i32) -> Result<(String, PathBuf), &'static str> {
        if self.in_trash {
            return Err(
                "Files can't be dropped into the Trash view. Drag them onto Trash instead.",
            );
        }
        if self.remote.is_some() {
            return Err("Network locations are read-only; nothing can be dropped here.");
        }
        if let Some(target) = self.drop_target(x, y) {
            return Ok(target);
        }
        if self.list.row_at(x, y).is_some() {
            return Err("Drop onto a folder, or onto empty space to use this folder.");
        }
        let current = self.state.current.clone();
        let name = current.file_name().map_or_else(
            || current.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        Ok((name, current))
    }

    /// Files dropped from another program (the desktop, another Files window).
    /// Each path is checked here, because the sender is not trusted; the copy
    /// or move is the same transactional operation as Paste, so an existing
    /// name asks Skip / Keep Both / Replace and permission errors are shown.
    fn external_drop(&mut self, paths: &[PathBuf], x: i32, y: i32, action: DropAction) {
        if self.dialog.is_some() || self.running.is_some() {
            return self.set_status("Finish what Files is doing first, then drop again.");
        }
        let (_, dest) = match self.external_drop_dest(x, y) {
            Ok(target) => target,
            Err(message) => return self.set_status(message),
        };
        let sources: Vec<PathBuf> = paths
            .iter()
            .filter(|path| path.is_absolute() && std::fs::symlink_metadata(path).is_ok())
            .cloned()
            .collect();
        if sources.is_empty() {
            return self.set_status("Nothing dropped: those items no longer exist.");
        }
        let action = match action {
            DropAction::Move => dnd::Action::Move,
            DropAction::Copy => dnd::Action::Copy,
        };
        self.drop_onto(&sources, dest, action);
    }

    fn finish_drag(&mut self, x: i32, y: i32, shift: bool, sources: &[PathBuf]) {
        let Some((_, dest)) = self.drop_target(x, y) else {
            return self.set_status("Nothing dropped: drop onto a folder or a place.");
        };
        let action = if shift {
            dnd::Action::Move
        } else {
            dnd::Action::Copy
        };
        self.drop_onto(sources, dest, action);
    }

    fn drop_onto(&mut self, sources: &[PathBuf], dest: PathBuf, action: dnd::Action) {
        let is_dir = dest.is_dir();
        match dnd::plan(sources, &dest, is_dir, action) {
            Ok(drop) => {
                // The same transactional copy or move as Copy and Paste: its
                // overwrite question and permission errors are the usual ones.
                let operation = match drop.action {
                    dnd::Action::Copy => Operation::Copy {
                        sources: drop.sources,
                        dest: drop.dest,
                        conflict: Conflict::Ask,
                    },
                    dnd::Action::Move => Operation::Move {
                        sources: drop.sources,
                        dest: drop.dest,
                        conflict: Conflict::Ask,
                    },
                };
                self.start(operation);
            }
            Err(message) => self.set_status(message),
        }
    }

    // ----- properties and volumes -----------------------------------------

    fn show_properties(&mut self) {
        let Some(path) = self.selected_rows().first().map(|row| row.path.clone()) else {
            return self.set_status("Select an item to see its properties.");
        };
        match properties::read(&path) {
            Ok(props) => {
                let title = format!("{} — Properties", props.name);
                self.message(&title, &properties_text(&props));
            }
            Err(error) => self.message("Can't show properties", &error),
        }
    }

    /// The device the volume commands act on: the one a context menu was
    /// opened for, else the one highlighted in the sidebar.
    fn volume_target(&self) -> Option<devices::Device> {
        self.menu_device.clone().or_else(|| {
            let index = self.sidebar.cursor()?;
            self.sidebar
                .selection()
                .contains(&index)
                .then(|| self.places.get(index)?.device.clone())
                .flatten()
        })
    }

    fn open_volume_menu(&mut self, device: devices::Device, x: i32, y: i32) {
        self.menu_device = Some(device);
        let spec = [
            ("Mount", Command::MountVolume),
            ("Unmount", Command::UnmountVolume),
            ("Eject", Command::EjectVolume),
        ];
        self.context.items = spec
            .iter()
            .map(|(label, command)| MenuItem::new(label).enabled(self.enabled(*command)))
            .collect();
        self.context_commands = spec.iter().map(|(_, command)| Some(*command)).collect();
        self.context.open_at(x, y, self.window);
    }

    /// Ask the device worker to mount, unmount or eject `device`.
    fn volume_action(&mut self, action: devices::Action, device: devices::Device) {
        if action != devices::Action::Mount && self.running.is_some() {
            return self.set_status(format!(
                "Wait for the running operation to finish before you {} {}.",
                action.verb(),
                device.label
            ));
        }
        // A folder inside the volume would keep it busy: leave first.
        if action != devices::Action::Mount
            && device
                .mount
                .as_ref()
                .is_some_and(|mount| !self.in_trash && self.state.current.starts_with(mount))
        {
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                self.request(home, Navigation::New);
            }
        }
        let Some(service) = &self.device_service else {
            return self.set_status("Removable devices are unavailable.");
        };
        let verb = match action {
            devices::Action::Mount => "Mounting",
            devices::Action::Unmount => "Unmounting",
            devices::Action::Eject => "Ejecting",
        };
        let label = device.label.clone();
        if service.request(action, device) {
            self.set_status(format!("{verb} {label}…"));
        } else {
            self.set_status("Removable devices are unavailable.");
        }
    }

    fn apply_device_answer(&mut self, answer: devices::Answer) {
        match answer {
            devices::Answer::Devices(list) => {
                self.devices = list.ok();
                self.reload_volumes();
            }
            devices::Answer::Done {
                action,
                label,
                result: Ok(path),
            } => match action {
                devices::Action::Mount => {
                    if let Some(path) = path {
                        self.request(path, Navigation::New);
                    }
                    self.set_status(format!("Mounted {label}."));
                }
                devices::Action::Unmount => self.set_status(format!("Unmounted {label}.")),
                devices::Action::Eject => {
                    self.set_status(format!("{label} can be removed safely."))
                }
            },
            devices::Answer::Done {
                action,
                label,
                result: Err(error),
            } => self.message(&format!("Can't {} {label}", action.verb()), &error),
        }
    }

    fn reload_volumes(&mut self) {
        self.volumes = volumes::current();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        self.places = places(
            home.as_deref(),
            self.volumes.as_deref(),
            self.devices.as_deref(),
        );
        self.sidebar.set_len(self.places.len());
        // The rows may have moved, so mark the open place again.
        self.refresh_controls();
    }

    fn shortcut(&self, key: &Key, modifiers: Modifiers) -> Option<Command> {
        let (control, shift, alt) = (modifiers.control, modifiers.shift, modifiers.alt);
        Some(match key {
            Key::Character(c) if control => match c.to_ascii_lowercase() {
                'n' if shift => Command::NewFolder,
                'o' => Command::Open,
                'w' | 'q' => Command::Close,
                'x' => Command::Cut,
                'c' => Command::Copy,
                'v' => Command::Paste,
                'a' => Command::SelectAll,
                'h' => Command::ToggleHidden,
                'i' => Command::ToggleIcons,
                'l' => return None,
                _ => return None,
            },
            Key::Function(2) => Command::Rename,
            Key::Function(5) => Command::Refresh,
            Key::Delete if shift => Command::DeletePermanently,
            Key::Delete => {
                if self.in_trash {
                    Command::DeletePermanently
                } else {
                    Command::Trash
                }
            }
            Key::Enter if alt => Command::Properties,
            Key::Left if alt => Command::Back,
            Key::Right if alt => Command::Forward,
            Key::Up if alt => Command::Up,
            Key::Home if alt => Command::Home,
            Key::Backspace if !control && !alt => Command::Up,
            _ => return None,
        })
    }

    fn poll_workers(&mut self) -> bool {
        let mut changed = false;
        let mut stale_thumbs = false;
        if let Some(worker) = &self.thumb_worker {
            while let Ok((path, version, outcome)) = worker.results.try_recv() {
                self.thumb_inflight.remove(&path);
                // A changed file's result is for no version of the cache; the
                // next repaint asks again. A failed thumbnail is remembered, so
                // it is not retried.
                match outcome {
                    Some(result) => {
                        self.thumb_rejected.remove(&path);
                        self.thumbs.insert(path, version, result.ok());
                    }
                    None => {
                        // Replaced under the worker: stop asking for this version and
                        // read the folder again so the row carries the new one.
                        self.thumb_rejected.insert(path, version);
                        stale_thumbs = true;
                    }
                }
                changed = true;
            }
        }
        let device_answers: Vec<devices::Answer> = self
            .device_service
            .as_ref()
            .map(|service| service.results.try_iter().collect())
            .unwrap_or_default();
        for answer in device_answers {
            self.apply_device_answer(answer);
            changed = true;
        }
        while let Ok(answer) = self.lister.results.try_recv() {
            self.apply_network(answer);
            changed = true;
        }
        while let Ok(result) = self.scanner.results.try_recv() {
            self.apply_scan(result);
            changed = true;
        }
        if let Some(running) = &self.running {
            match running.results.try_recv() {
                Ok(done) => {
                    self.finish(done);
                    changed = true;
                }
                Err(_) => {
                    let fraction = running.job.fraction();
                    if self.progress.fraction != fraction {
                        self.progress.fraction = fraction;
                        changed = true;
                    }
                }
            }
        }
        if let Some(watcher) = &self.watcher {
            if watcher.changed.swap(false, Ordering::Relaxed)
                && !self.in_trash
                && self.running.is_none()
            {
                self.refresh_listing();
                changed = true;
            }
        }
        if stale_thumbs && !self.in_trash && self.running.is_none() {
            // A thumbnail was made from a file that has since been replaced.
            self.refresh_listing();
            changed = true;
        }
        changed
    }

    /// Wait for the first folder read (snapshot mode and tests). Fails when the
    /// read does not arrive in time or the folder cannot be read.
    fn initial_snapshot(&mut self) -> Result<(), String> {
        // One deadline for the whole read: every page until it completes or fails.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let result = self
                .scanner
                .results
                .recv_timeout(remaining)
                .map_err(|error| format!("the folder read did not complete: {error}"))?;
            let failure = result.2.as_ref().err().map(|error| error.to_string());
            // Applying the result also shows a read error in the window.
            self.apply_scan(result);
            if let Some(error) = failure {
                return Err(format!("cannot read folder: {error}"));
            }
            if self.pending_scan.is_none() {
                return Ok(());
            }
        }
    }

    fn handle(&mut self, event: &Event, control: &mut Control) {
        match event {
            Event::FileDragOver { x, y } => {
                return match self.external_drop_dest(*x, *y) {
                    Ok((name, _)) => self.set_status(format!("Drop to put the items in “{name}”.")),
                    Err(message) => self.set_status(message),
                };
            }
            Event::FileDragLeft => {
                return if self.remote.is_some() || self.in_trash {
                    self.set_status("")
                } else {
                    self.item_count_status()
                };
            }
            Event::FilesDropped {
                paths,
                x,
                y,
                action,
            } => {
                return self.external_drop(paths, *x, *y, *action);
            }
            _ => {}
        }
        if let Some((dialog, _)) = &mut self.dialog {
            match dialog.handle(event) {
                DialogOutcome::Chosen { index, text } => {
                    let (_, pending) = self.dialog.take().expect("dialog is open");
                    self.dialog_choice(pending, index, text);
                }
                DialogOutcome::Copy(text) => control.set_clipboard(&text),
                DialogOutcome::PasteRequested => control.request_paste(),
                _ => {}
            }
            return;
        }
        if self.context.is_open() {
            if let MenuOutcome::Chosen(index) = self.context.handle(event) {
                if let Some(Some(command)) = self.context_commands.get(index).copied() {
                    self.run(command, control);
                }
            }
            if !self.context.is_open() {
                self.menu_device = None;
            }
            return;
        }
        match self.menu.handle(event, self.window) {
            MenuBarOutcome::Chosen { menu, item } => {
                if let Some(command) = MENUS[menu].get(item).and_then(|entry| entry.2) {
                    self.run(command, control);
                }
                return;
            }
            MenuBarOutcome::Changed => return,
            MenuBarOutcome::Ignored => {}
        }
        if let Some(running) = &self.running {
            let cancel = match event {
                Event::Accessibility(AccessibilityRequest::Click(CANCEL_ID)) => true,
                Event::KeyPressed {
                    key: Key::Escape, ..
                } => true,
                _ => self.cancel.handle(event) == ButtonOutcome::Activated,
            };
            if cancel {
                running.job.cancel();
                self.set_status(format!("Cancelling {}…", running.label.to_lowercase()));
                return;
            }
        }
        if let Event::Accessibility(request) = event {
            return self.accessibility_request(request, control);
        }
        if self.focus.handle(event).is_some() {
            self.sync_focus();
            return;
        }
        // The location field gets keys first while it has focus.
        if self.location.focused {
            match self.location.handle(event) {
                TextFieldOutcome::Ignored => {}
                TextFieldOutcome::Submitted => {
                    let typed = self.location.text().trim().to_owned();
                    self.focus.focus(LIST_ID);
                    self.sync_focus();
                    if network::is_network_address(&typed) {
                        self.request_network(&typed);
                    } else {
                        self.request(PathBuf::from(typed), Navigation::New);
                    }
                    return;
                }
                TextFieldOutcome::Cancelled => {
                    self.location
                        .set_text(&self.state.current.to_string_lossy());
                    self.focus.focus(LIST_ID);
                    self.sync_focus();
                    return;
                }
                TextFieldOutcome::Copy(text) => return control.set_clipboard(&text),
                TextFieldOutcome::PasteRequested => return control.request_paste(),
                _ => return,
            }
        } else if self.location.handle(event) == TextFieldOutcome::FocusRequested {
            self.focus.focus(LOCATION_ID);
            self.sync_focus();
            return;
        }
        if let Event::KeyPressed { key, modifiers } = event {
            if let Key::Character('l' | 'L') = key {
                if modifiers.control {
                    self.focus.focus(LOCATION_ID);
                    self.sync_focus();
                    self.location.select_all();
                    return;
                }
            }
            if let Some(command) = self.shortcut(key, *modifiers) {
                return self.run(command, control);
            }
        }
        // A primary press on an enabled toolbar button moves keyboard focus to it.
        if let Event::PointerPressed {
            x,
            y,
            button: PointerButton::Primary,
        } = event
        {
            let pressed = [BACK_ID, FORWARD_ID, UP_ID, HOME_ID]
                .into_iter()
                .find(|&id| {
                    let button = self.toolbar_button(id);
                    button.enabled && button.bounds.contains(*x, *y)
                });
            if let Some(id) = pressed {
                self.focus.focus(id);
                self.sync_focus();
            }
        }
        for (id, command) in [
            (BACK_ID, Command::Back),
            (FORWARD_ID, Command::Forward),
            (UP_ID, Command::Up),
            (HOME_ID, Command::Home),
        ] {
            let button = match id {
                BACK_ID => &mut self.back,
                FORWARD_ID => &mut self.forward,
                UP_ID => &mut self.up,
                _ => &mut self.home,
            };
            if button.handle(event) == ButtonOutcome::Activated {
                return self.run(command, control);
            }
        }
        if self.drag_event(event, control.modifiers()) {
            return;
        }
        let names: Vec<String> = self.places.iter().map(|place| place.name.clone()).collect();
        let place_name = |index: usize| names.get(index).cloned().unwrap_or_default();
        match self.sidebar.handle(event, control.modifiers(), &place_name) {
            ListOutcome::FocusRequested => {
                self.focus.focus(PLACES_ID);
                self.sync_focus();
            }
            // One click (or Up/Down) on a place goes there.
            ListOutcome::SelectionChanged | ListOutcome::Activated(_) => {
                if let Some(index) = self.sidebar.cursor() {
                    self.go_place(index);
                }
                return;
            }
            ListOutcome::ContextMenu { index, x, y } => {
                if let Some(device) = index
                    .and_then(|index| self.places.get(index))
                    .and_then(|place| place.device.clone())
                {
                    self.open_volume_menu(device, x, y);
                }
                return;
            }
            _ => {}
        }
        let rows = &self.rows;
        let label = |index: usize| {
            rows.get(index)
                .map(|row| row.name.clone())
                .unwrap_or_default()
        };
        match self.list.handle(event, control.modifiers(), &label) {
            ListOutcome::Activated(_) => self.run(Command::Open, control),
            ListOutcome::ContextMenu { x, y, .. } => {
                self.focus.focus(LIST_ID);
                self.sync_focus();
                self.open_context_menu(x, y);
            }
            ListOutcome::FocusRequested => {
                self.focus.focus(LIST_ID);
                self.sync_focus();
                self.item_count_status();
            }
            ListOutcome::SelectionChanged => self.item_count_status(),
            _ => {}
        }
        self.refresh_controls();
    }

    fn accessibility_request(&mut self, request: &AccessibilityRequest, control: &mut Control) {
        match request {
            AccessibilityRequest::Click(id) => {
                let command = match *id {
                    BACK_ID => Some(Command::Back),
                    FORWARD_ID => Some(Command::Forward),
                    UP_ID => Some(Command::Up),
                    HOME_ID => Some(Command::Home),
                    _ => None,
                };
                if let Some(command) = command {
                    return self.run(command, control);
                }
                if let Some(index) = self.list.row_for_node(*id) {
                    self.list.select_only(index);
                    return self.run(Command::Open, control);
                }
                if let Some(menu) = self.menu.menu_for_title_node(*id) {
                    self.menu.open(menu, self.window, true);
                }
            }
            AccessibilityRequest::Focus(id) => {
                if let Some(index) = self.list.row_for_node(*id) {
                    self.list.select_only(index);
                    self.focus.focus(LIST_ID);
                } else {
                    self.focus.focus(*id);
                }
                self.sync_focus();
            }
            AccessibilityRequest::SetValue(LOCATION_ID, value) => {
                self.location.set_text(value);
                self.request(PathBuf::from(value), Navigation::New);
            }
            _ => {}
        }
    }

    // ----- painting ------------------------------------------------------

    fn paint_all(&mut self, surface: &RasterSurface) -> Result<(), RenderError> {
        let icon_mode = self.icon_view;
        let colors = palette();
        let (width, height) = self.window;
        surface.clear(colors.surface)?;
        self.menu.paint(surface)?;
        for button in [&self.back, &self.forward, &self.up, &self.home] {
            button.paint(surface, &self.font)?;
        }
        self.location.paint(surface)?;
        surface.fill_rect(
            Rect {
                x: 0,
                y: self.toolbar_y() + TOOLBAR_HEIGHT - 1,
                width,
                height: 1,
            },
            colors.bevel_shadow,
        )?;
        // Places.
        let scale = surface.scale().factor();
        let place_icons: Vec<Option<Image>> = self
            .places
            .clone()
            .iter()
            .map(|place| self.icon(&[place.icon.to_owned(), "folder".into()], scale))
            .collect();
        let places = &self.places;
        let font = &self.font;
        let line = measure("Ag", font).height as i32;
        self.sidebar
            .paint(surface, |surface, index, rect, selected| {
                if let Some(Some(icon)) = place_icons.get(index) {
                    surface.draw_image_scaled(icon, rect.x + 8, rect.y + 3, 16, 16)?;
                }
                let ink = if selected {
                    colors.selection_ink
                } else {
                    colors.ink
                };
                surface.draw_text(
                    &places[index].name,
                    rect.x + 30,
                    rect.y + (rect.height as i32 - line) / 2,
                    font,
                    ink,
                )
            })?;
        surface.fill_rect(
            Rect {
                x: SIDEBAR_WIDTH as i32,
                y: self.sidebar.bounds().y,
                width: 1,
                height: self.sidebar.bounds().height,
            },
            colors.border,
        )?;
        // Column header.
        let list_x = self.list.bounds().x;
        let header = Rect {
            x: list_x,
            y: self.toolbar_y() + TOOLBAR_HEIGHT,
            width: width.saturating_sub(list_x as u32),
            height: HEADER_HEIGHT as u32,
        };
        surface.fill_rect(header, colors.surface)?;
        surface.fill_rect(
            Rect {
                y: header.y + HEADER_HEIGHT - 1,
                height: 1,
                ..header
            },
            colors.bevel_shadow,
        )?;
        let columns = self.columns();
        let titles = if self.in_trash {
            ["Name", "", "Deleted", "Original location"]
        } else {
            ["Name", "Size", "Modified", "Kind"]
        };
        for (index, ((x, _), title)) in columns
            .iter()
            .zip(titles)
            .enumerate()
            .filter(|_| !icon_mode)
        {
            let left = list_x + x + if index == 0 { 26 } else { 4 };
            surface.draw_text(title, left, header.y + 2, &self.font, colors.ink_secondary)?;
            if index > 0 {
                surface.fill_rect(
                    Rect {
                        x: list_x + x,
                        y: header.y + 3,
                        width: 1,
                        height: HEADER_HEIGHT as u32 - 6,
                    },
                    colors.bevel_shadow,
                )?;
            }
        }
        let cells: HashMap<usize, Image> = if icon_mode {
            self.cell_art(scale)
        } else {
            HashMap::new()
        };
        if icon_mode {
            self.paint_icon_cells(surface, &cells)?;
        }
        if !icon_mode {
            // Only list mode draws these 16-pixel icons; the grid uses `cell_art`.
            let visible: Vec<usize> = self.list.visible_rows().collect();
            let row_icons: HashMap<usize, Option<Image>> = visible
                .into_iter()
                .map(|index| {
                    let names = self.rows[index].icons.clone();
                    (index, self.icon(&names, scale))
                })
                .collect();
            let rows = &self.rows;
            let font = &self.font;
            self.list.paint(surface, |surface, index, rect, selected| {
                let row = &rows[index];
                let y = rect.y + (rect.height as i32 - line) / 2;
                let ink = if selected {
                    colors.selection_ink
                } else {
                    colors.ink
                };
                let glyph = Rect {
                    x: rect.x + 6,
                    y: rect.y + 5,
                    width: 12,
                    height: 10,
                };
                match (row_icons.get(&index), row.kind) {
                    (Some(Some(icon)), _) => {
                        surface.draw_image_scaled(icon, rect.x + 4, rect.y + 2, 16, 16)?;
                    }
                    (_, Kind::Directory) => {
                        surface.fill_rect(
                            Rect {
                                width: 5,
                                height: 2,
                                y: glyph.y - 2,
                                ..glyph
                            },
                            colors.thumb,
                        )?;
                        surface.fill_rect(glyph, colors.thumb)?;
                        surface.stroke_rect(glyph, colors.ink)?;
                    }
                    (_, _) => {
                        let page = Rect {
                            x: glyph.x + 1,
                            y: glyph.y - 2,
                            width: 9,
                            height: 13,
                        };
                        surface.fill_rect(page, colors.content)?;
                        surface.stroke_rect(page, colors.ink)?;
                        if row.kind == Kind::Symlink {
                            surface.draw_text("↗", page.x + 1, page.y, font, colors.ink)?;
                        }
                    }
                }
                let cells = [&row.name, &row.size, &row.modified, &row.kind_text];
                for (column, ((x, w), text)) in columns.iter().zip(cells).enumerate() {
                    let left = rect.x + x + if column == 0 { 26 } else { 4 };
                    let cell = Rect {
                        x: left,
                        y: rect.y,
                        width: w.saturating_sub(if column == 0 { 30 } else { 8 }),
                        height: rect.height,
                    };
                    let ink = if column == 0 || selected {
                        ink
                    } else {
                        colors.ink_secondary
                    };
                    let shown = fit_with_ellipsis(text, font, cell.width as f32);
                    surface.with_clip(cell, || surface.draw_text(&shown, left, y, font, ink))?;
                }
                Ok(())
            })?;
        }
        if self.rows.is_empty() && self.pending_scan.is_none() {
            let bounds = self.list.bounds();
            let text = if self.in_trash {
                "The Trash is empty"
            } else {
                "This folder is empty"
            };
            let w = measure(text, &self.font).width as i32;
            surface.draw_text(
                text,
                bounds.x + (bounds.width as i32 - w) / 2,
                bounds.y + 40,
                &self.font,
                colors.ink_secondary,
            )?;
        }
        // Status bar.
        let status_y = height as i32 - STATUS_HEIGHT as i32;
        let bar = Rect {
            x: 0,
            y: status_y,
            width,
            height: STATUS_HEIGHT,
        };
        surface.fill_rect(bar, colors.surface)?;
        surface.fill_rect(Rect { height: 1, ..bar }, colors.bevel_shadow)?;
        let text_width = if self.running.is_some() {
            width.saturating_sub(270)
        } else {
            width.saturating_sub(16)
        };
        surface.with_clip(
            Rect {
                x: 8,
                y: status_y,
                width: text_width,
                height: STATUS_HEIGHT,
            },
            || surface.draw_text(&self.status, 8, status_y + 5, &self.font, colors.ink),
        )?;
        if self.running.is_some() {
            self.progress.paint(surface)?;
            self.cancel.paint(surface, &self.font)?;
        }
        if let Some((dialog, _)) = &mut self.dialog {
            dialog.paint(surface)?;
        }
        self.context.paint(surface)?;
        self.menu.paint_menus(surface)
    }

    /// The first icon in `names` the theme has, cached per size.
    fn icon(&mut self, names: &[String], scale: u32) -> Option<Image> {
        self.icon_sized(names, 16, scale)
    }

    /// The first icon in `names` the theme has at `size` logical pixels.
    fn icon_sized(&mut self, names: &[String], size: u32, scale: u32) -> Option<Image> {
        let key = (names.join("|"), size, scale);
        if let Some(image) = self.icon_cache.get(&key) {
            return image.clone();
        }
        let image = names
            .iter()
            .find_map(|name| self.icon_lookup.load(name, size, scale));
        // Bounded: one entry per distinct icon list and scale.
        if self.icon_cache.len() > 256 {
            self.icon_cache.clear();
        }
        self.icon_cache.insert(key, image.clone());
        image
    }

    /// Column (x, width) for Name, Size, Modified, Kind.
    fn columns(&self) -> [(i32, u32); 4] {
        let width = self.list.scroll().content_area().width;
        let fixed = 80 + 130 + 170;
        let name = width.saturating_sub(fixed).max(120);
        let size_x = name as i32;
        [
            (0, name),
            (size_x, 80),
            (size_x + 80, 130),
            (size_x + 210, 170),
        ]
    }
}

impl App for FilesApp {
    fn event(&mut self, event: &Event, control: &mut Control) {
        match event {
            Event::CloseRequested => return control.quit(),
            Event::Resized { width, height } => {
                self.window = (*width, *height);
                self.layout();
            }
            // Applied even under a dialog: the bar's height changes the layout.
            Event::GlobalMenu(_) => {
                self.menu.handle(event, self.window);
                self.layout();
            }
            Event::Wake => {
                if !self.poll_workers() {
                    return;
                }
            }
            _ => self.handle(event, control),
        }
        let title = if self.in_trash {
            "Trash".to_owned()
        } else {
            self.state.current.file_name().map_or_else(
                || self.state.current.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            )
        };
        control.set_title(&title);
        control.request_redraw();
    }

    fn paint(&mut self, surface: &RasterSurface) {
        if let Err(error) = self.paint_all(surface) {
            log::warn!("paint failed: {error}");
        }
    }

    fn menu_bar(&self) -> Option<&MenuBar> {
        Some(&self.menu)
    }

    fn accessibility(&self) -> Option<accesskit::TreeUpdate> {
        let mut nodes = self.menu.accessibility_nodes();
        for button in [&self.back, &self.forward, &self.up, &self.home] {
            nodes.push((button.id, button.accessibility_node()));
        }
        nodes.push((LOCATION_ID, self.location.accessibility_node()));
        let places = &self.places;
        let place_label = |index: usize| {
            places
                .get(index)
                .map(|place| place.name.clone())
                .unwrap_or_default()
        };
        nodes.extend(self.sidebar.accessibility_nodes(&place_label));
        let rows = &self.rows;
        let label = |index: usize| {
            rows.get(index)
                .map(|row| format!("{}, {}, {}", row.name, row.kind_text, row.size))
                .unwrap_or_default()
        };
        nodes.extend(self.list.accessibility_nodes(&label));
        let status = slopos_ui::accessibility::text_label(self.status.as_str());
        nodes.push((STATUS_ID, status));
        if self.running.is_some() {
            nodes.push((PROGRESS_ID, self.progress.accessibility_node()));
            nodes.push((CANCEL_ID, self.cancel.accessibility_node()));
        }
        nodes.extend(self.context.accessibility_nodes());
        let focus = if let Some((dialog, _)) = &self.dialog {
            nodes.extend(dialog.accessibility_nodes());
            dialog.focus_node()
        } else if self.context.is_open() {
            self.context.focus_node()
        } else if let Some(node) = self.menu.focus_node() {
            node
        } else if self.list.focused {
            self.list.focus_node()
        } else if self.sidebar.focused {
            self.sidebar.focus_node()
        } else {
            self.focus.focused().unwrap_or(LIST_ID)
        };
        let title = if self.in_trash {
            "Trash".to_owned()
        } else {
            format!("Files — {}", self.state.current.display())
        };
        Some(window_tree(&title, nodes, Some(focus)))
    }
}

fn main() {
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = env_logger::try_init();
    }
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    // `--trash` opens the Trash (the desktop's Trash icon uses it).
    let trash = first.as_deref() == Some(std::ffi::OsStr::new("--trash"));
    let (snapshot, folder) = if first.as_deref() == Some(std::ffi::OsStr::new("--snapshot")) {
        (
            args.next().map(PathBuf::from),
            args.next().map(PathBuf::from),
        )
    } else if trash {
        (None, None)
    } else {
        (None, first.map(PathBuf::from))
    };
    let folder = folder
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut app = match FilesApp::new(folder) {
        Ok(app) => app,
        Err(error) => {
            eprintln!("slopos-files: cannot start the folder worker: {error}");
            std::process::exit(1);
        }
    };
    if trash {
        app.go_trash();
    }
    if let Some(output) = snapshot {
        if let Err(error) = app.initial_snapshot() {
            eprintln!("slopos-files: {error}");
            std::process::exit(1);
        }
        let scale = platform::scale_from_environment();
        let surface = RasterSurface::new(WIDTH, HEIGHT, scale).expect("surface");
        app.paint(&surface);
        if let Err(error) = surface.save_png(&output) {
            eprintln!("slopos-files: {error}");
            std::process::exit(1);
        }
        return;
    }
    let slot = app.slot.clone();
    let mut options = WindowOptions::new("Files", "slopos-files", WIDTH, HEIGHT);
    // Files dragged in from the desktop or another window (XDND).
    options.accept_file_drops = true;
    if let Err(error) = platform::run(options, app, move |proxy| {
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(proxy.clone());
        }
        proxy.wake();
    }) {
        eprintln!("slopos-files: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slopos_ui::foundation::geometry::Scale;

    fn key(key: Key) -> Event {
        Event::KeyPressed {
            key,
            modifiers: Modifiers::default(),
        }
    }

    fn ctrl(c: char) -> Event {
        Event::KeyPressed {
            key: Key::Character(c),
            modifiers: Modifiers {
                control: true,
                ..Modifiers::default()
            },
        }
    }

    /// Feed events until background work settles.
    fn settle(app: &mut FilesApp) {
        for _ in 0..200 {
            let mut control = Control::default();
            app.event(&Event::Wake, &mut control);
            if app.pending_scan.is_none() && app.running.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("background work did not finish");
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("Folder")).unwrap();
        std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
        std::fs::write(dir.path().join("b.png"), b"b").unwrap();
        std::fs::write(dir.path().join(".hidden"), b"h").unwrap();
        dir
    }

    fn select(app: &mut FilesApp, name: &str) {
        let index = app.rows.iter().position(|row| row.name == name).unwrap();
        app.list.select_only(index);
    }

    #[test]
    fn listing_hides_dotfiles_until_toggled_and_snapshot_paints() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let names: Vec<&str> = app.rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["Folder", "a.txt", "b.png"]);
        assert_eq!(app.rows[2].kind_text, "PNG image");
        let mut control = Control::default();
        app.event(&ctrl('h'), &mut control);
        assert_eq!(app.rows.len(), 4);
        for factor in [1, 2] {
            let surface = RasterSurface::new(WIDTH, HEIGHT, Scale::new(factor).unwrap()).unwrap();
            app.paint(&surface);
        }
        assert!(app.accessibility().unwrap().nodes.len() > 10);
    }

    #[test]
    fn folder_over_one_page_loads_every_row_in_sorted_order() {
        let dir = fixture();
        // Two more pages than the first page holds, plus a folder.
        for index in 0..(model::PAGE_SIZE * 2 + 37) {
            std::fs::write(dir.path().join(format!("item{index:05}")), b"").unwrap();
        }
        std::fs::create_dir(dir.path().join("zz")).unwrap();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        settle(&mut app);
        assert!(!app.state.more, "the listing is complete");
        let whole = model::read_directory(dir.path()).unwrap();
        assert_eq!(app.state.entries.len(), whole.len());
        // 2 full pages and 37 more files, one folder, and the fixture's three
        // visible entries plus its dotfile.
        assert_eq!(app.state.entries.len(), model::PAGE_SIZE * 2 + 37 + 1 + 4);
        let names: Vec<String> = whole.iter().map(Entry::display_name).collect();
        let shown: Vec<String> = app.state.entries.iter().map(Entry::display_name).collect();
        assert_eq!(
            shown, names,
            "paged merge equals the complete sorted listing"
        );
        assert_eq!(app.rows[0].name, "Folder", "folders sort first");
        assert_eq!(app.rows[0].kind, Kind::Directory);
        let visible = app
            .state
            .entries
            .iter()
            .filter(|entry| !entry.is_hidden())
            .count();
        assert_eq!(app.rows.len(), visible, "rows hide dotfiles, as before");
        assert!(!app.status.starts_with("Loading"));
    }

    #[test]
    fn icon_view_shows_the_same_rows_as_cells_and_moves_by_cell() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let list_rows = app.rows.len();
        app.set_icon_view(true);
        assert!(app.list.columns() > 1, "icon view lays cells out across");
        assert_eq!(app.rows.len(), list_rows, "the same model as the list");
        select(&mut app, "a.txt");
        let mut control = Control::default();
        app.event(&key(Key::Right), &mut control);
        let next = app.rows.iter().position(|row| row.name == "b.png").unwrap();
        assert_eq!(
            app.list.cursor(),
            Some(next),
            "Right moves one cell to b.png"
        );
        for factor in [1, 2] {
            let surface = RasterSurface::new(WIDTH, HEIGHT, Scale::new(factor).unwrap()).unwrap();
            app.paint(&surface);
        }
        app.set_icon_view(false);
        assert_eq!(app.list.columns(), 1, "the list has one column again");
        assert_eq!(app.list.row_height, ROW_HEIGHT);
    }

    #[test]
    fn a_requested_selection_waits_for_its_row_on_a_later_page() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let late = dir.path().join("late.txt");
        // The listing is still arriving and does not yet contain the requested row.
        app.state.more = true;
        app.select_after = vec![late.clone()];
        app.rebuild_rows();
        assert_eq!(
            app.select_after,
            vec![late.clone()],
            "the request is kept while pages arrive"
        );
        // The page with the row arrives; the listing is complete.
        app.state.entries.push(model::Entry {
            name: "late.txt".into(),
            path: late.clone(),
            kind: Kind::File,
            bytes: 0,
            modified: None,
            identity: (0, 0),
        });
        app.state.more = false;
        app.rebuild_rows();
        let row = app.rows.iter().position(|row| row.path == late).unwrap();
        assert_eq!(
            app.list.selection(),
            vec![row],
            "the requested row is selected"
        );
        assert!(
            app.select_after.is_empty(),
            "the request is consumed once it is applied"
        );
    }

    #[test]
    fn with_trash_open_and_no_removable_volumes_the_trash_row_is_selected() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        // No volume is mounted: the unavailable row and Trash both have no path.
        app.volumes = None;
        app.places = places(None, None, None);
        app.sidebar.set_len(app.places.len());
        app.in_trash = true;
        app.refresh_controls();
        let trash = app
            .places
            .iter()
            .position(|place| place.name == "Trash")
            .unwrap();
        assert_eq!(app.sidebar.selection(), vec![trash], "Trash is highlighted");
        let unavailable = app.places.iter().position(|place| place.unavailable);
        assert!(unavailable.is_none_or(|row| !app.sidebar.selection().contains(&row)));
    }

    #[test]
    fn a_failed_open_restarts_a_partial_listing_on_screen_and_leaves_a_complete_one() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let current = app.state.current.clone();
        let other = dir.path().join("Folder");
        let failure = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        let superseded = PendingScan {
            seq: 99,
            path: other.clone(),
            mode: Navigation::New,
            started: false,
        };
        // The folder on screen is still a partial listing when the open fails.
        app.state.begin(current.clone(), Navigation::Refresh);
        app.state.more = true;
        app.pending_scan = None;
        app.scan_failed(&superseded, &failure);
        let restarted = app
            .pending_scan
            .clone()
            .expect("the displayed folder is read again");
        assert_eq!(restarted.path, current, "the folder on screen is restarted");
        assert_eq!(restarted.mode, Navigation::Refresh);

        // A complete listing is left as it is: nothing is re-read.
        app.pending_scan = None;
        app.state.more = false;
        app.scan_failed(&superseded, &failure);
        assert!(
            app.pending_scan.is_none(),
            "a complete listing is not re-read"
        );
    }

    #[test]
    fn a_refresh_asked_during_a_paged_read_runs_when_the_read_completes() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let current = app.state.current.clone();
        // A paged read is under way: the first page is in, more are coming.
        let seq = app.serial.wrapping_add(1);
        app.serial = seq;
        app.pending_scan = Some(PendingScan {
            seq,
            path: current.clone(),
            mode: Navigation::Refresh,
            started: true,
        });
        // A replaced thumbnail source (or a watcher event, or a finished
        // operation) asks for a refresh now. It must not be dropped.
        app.refresh_listing();
        assert_eq!(
            app.serial, seq,
            "no second read starts over the running one"
        );
        assert!(app.refresh_after_scan, "the refresh is remembered");
        // The last page arrives: the remembered refresh starts a new read.
        app.apply_scan((
            seq,
            current.clone(),
            Ok(model::Page {
                entries: Vec::new(),
                more: false,
            }),
        ));
        let next = app
            .pending_scan
            .clone()
            .expect("the deferred refresh is read");
        assert_ne!(next.seq, seq);
        assert_eq!(next.mode, Navigation::Refresh);
        assert!(!app.refresh_after_scan, "the request is consumed");
    }

    #[test]
    fn a_conflict_mid_batch_asks_only_about_the_entries_left() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.png");
        let dest = dir.path().join("Folder");
        app.clipboard = Some((vec![a.clone(), b.clone()], true));
        app.finish(worker::Finished {
            operation: worker::Operation::Move {
                sources: vec![a.clone(), b.clone()],
                dest: dest.clone(),
                conflict: Conflict::Ask,
            },
            result: Err(OpError::ExistsAfter(dest.join("b.png"), vec![a.clone()])),
            completed: vec![a.clone()],
            skipped: 0,
        });
        assert_eq!(
            app.clipboard,
            Some((vec![b.clone()], true)),
            "the committed cut item left"
        );
        match &app.dialog {
            Some((_, Pending::Conflict(worker::Operation::Move { sources, .. }))) => {
                assert_eq!(
                    sources,
                    &vec![b],
                    "the question covers only the entries left"
                );
            }
            _ => panic!("the conflict question is open for the remaining entries"),
        }
    }

    #[test]
    fn extracting_with_entries_left_out_says_how_many() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let finished = |skipped| worker::Finished {
            operation: worker::Operation::Extract(vec![dir.path().join("a.tar")]),
            result: Ok(vec![dir.path().join("a")]),
            completed: Vec::new(),
            skipped,
        };
        app.finish(finished(0));
        assert!(app.dialog.is_none(), "nothing to say about a whole archive");
        app.finish(finished(3));
        let (dialog, _) = app.dialog.as_ref().expect("a message");
        assert!(dialog.message.starts_with("3 items"), "{}", dialog.message);
    }

    #[test]
    fn a_cut_moved_under_a_new_name_leaves_the_clipboard() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let a = dir.path().join("a.txt");
        app.clipboard = Some((vec![a.clone()], true));
        // Keep Both: a.txt moved and arrived as "a 2.txt".
        app.finish(worker::Finished {
            operation: worker::Operation::Move {
                sources: vec![a.clone()],
                dest: dir.path().join("Folder"),
                conflict: Conflict::KeepBoth,
            },
            result: Ok(vec![dir.path().join("Folder").join("a 2.txt")]),
            completed: vec![a.clone()],
            skipped: 0,
        });
        assert_eq!(app.clipboard, None, "the renamed move consumed the cut");
    }

    #[test]
    fn a_cut_whose_source_path_was_recreated_still_leaves_the_clipboard() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let a = dir.path().join("a.txt");
        app.clipboard = Some((vec![a.clone()], true));
        // The move finished, then another process wrote a new a.txt. The path
        // exists again, but the cut was fulfilled.
        assert!(a.exists());
        app.finish(worker::Finished {
            operation: worker::Operation::Move {
                sources: vec![a.clone()],
                dest: dir.path().join("Folder"),
                conflict: Conflict::Ask,
            },
            result: Ok(vec![dir.path().join("Folder").join("a.txt")]),
            completed: vec![a.clone()],
            skipped: 0,
        });
        assert_eq!(
            app.clipboard, None,
            "the move's own list decides, not the disk"
        );
    }

    #[test]
    fn a_completed_cut_keeps_the_items_it_skipped_on_the_clipboard() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.png");
        app.clipboard = Some((vec![a.clone(), b.clone()], true));
        // A move that moved a.txt and skipped b.png.
        app.finish(worker::Finished {
            operation: worker::Operation::Move {
                sources: vec![a.clone(), b.clone()],
                dest: dir.path().join("Folder"),
                conflict: Conflict::Skip,
            },
            result: Ok(vec![dir.path().join("Folder").join("a.txt")]),
            completed: vec![a.clone()],
            skipped: 0,
        });
        assert_eq!(
            app.clipboard,
            Some((vec![b], true)),
            "only the moved item left the cut"
        );
    }

    #[test]
    fn ctrl_click_on_a_multi_selection_toggles_the_row_as_a_click_does() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let file = app.rows.iter().position(|row| row.name == "a.txt").unwrap();
        let other = app.rows.iter().position(|row| row.name == "b.png").unwrap();
        let from = app.list.row_rect(file);
        let press = Event::PointerPressed {
            x: from.x + 40,
            y: from.y + 10,
            button: PointerButton::Primary,
        };
        let release = Event::PointerReleased {
            x: from.x + 40,
            y: from.y + 10,
            button: PointerButton::Primary,
        };
        let mut control = Control::default();

        // Ctrl-click on a selected row of a multi-selection removes that row.
        app.list.set_selection(&[file, other]);
        control.set_modifiers(Modifiers {
            control: true,
            ..Modifiers::default()
        });
        app.event(&press, &mut control);
        app.event(&release, &mut control);
        assert!(
            !app.list.selection().contains(&file),
            "Ctrl-click deselects the row"
        );
        assert!(app.list.selection().contains(&other));
    }

    #[test]
    fn a_drag_from_a_multi_selection_copies_what_was_pressed_and_a_click_keeps_its_single_row() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let file = app.rows.iter().position(|row| row.name == "a.txt").unwrap();
        let other = app.rows.iter().position(|row| row.name == "b.png").unwrap();
        let folder = app
            .rows
            .iter()
            .position(|row| row.name == "Folder")
            .unwrap();
        let mut control = Control::default();

        // A press on one of two selected rows, released without a drag: the
        // release is a click, so only the pressed row stays selected.
        app.list.set_selection(&[file, other]);
        let from = app.list.row_rect(file);
        let press = Event::PointerPressed {
            x: from.x + 40,
            y: from.y + 10,
            button: PointerButton::Primary,
        };
        app.event(&press, &mut control);
        assert_eq!(
            app.list.selection().len(),
            2,
            "the press keeps the selection"
        );
        app.event(
            &Event::PointerReleased {
                x: from.x + 40,
                y: from.y + 10,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        assert!(app.list.selection().contains(&file));
        assert_eq!(
            app.list.selection().len(),
            1,
            "a click selects just the pressed row"
        );

        // A drag from the same multi-selection copies both pressed files.
        app.list.set_selection(&[file, other]);
        let to = app.list.row_rect(folder);
        app.event(&press, &mut control);
        app.event(
            &Event::PointerMoved {
                x: from.x + 60,
                y: from.y + 10,
            },
            &mut control,
        );
        app.event(
            &Event::PointerMoved {
                x: to.x + 40,
                y: to.y + 10,
            },
            &mut control,
        );
        app.event(
            &Event::PointerReleased {
                x: to.x + 40,
                y: to.y + 10,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        settle(&mut app);
        assert!(dir.path().join("Folder").join("a.txt").exists());
        assert!(dir.path().join("Folder").join("b.png").exists());
    }

    #[test]
    fn dragging_a_file_onto_a_folder_copies_it_and_a_self_drop_is_refused() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let file = app.rows.iter().position(|row| row.name == "a.txt").unwrap();
        let folder = app
            .rows
            .iter()
            .position(|row| row.name == "Folder")
            .unwrap();
        let (from, to) = (app.list.row_rect(file), app.list.row_rect(folder));
        let mut control = Control::default();
        let press = Event::PointerPressed {
            x: from.x + 40,
            y: from.y + 10,
            button: PointerButton::Primary,
        };
        app.event(&press, &mut control);
        // Below the threshold it is still a click, not a drag.
        app.event(
            &Event::PointerMoved {
                x: from.x + 40,
                y: from.y + 12,
            },
            &mut control,
        );
        assert!(app.drag.as_ref().is_some_and(|drag| !drag.active));
        let (tx, ty) = (to.x + 40, to.y + 10);
        app.event(&Event::PointerMoved { x: tx, y: ty }, &mut control);
        app.event(
            &Event::PointerReleased {
                x: tx,
                y: ty,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        settle(&mut app);
        assert!(dir.path().join("Folder").join("a.txt").exists());
        assert!(dir.path().join("a.txt").exists(), "a plain drop copies");
        // Dropping a folder onto itself is refused with the reason, and nothing moves.
        let folder_row = app
            .rows
            .iter()
            .position(|row| row.name == "Folder")
            .unwrap();
        let rect = app.list.row_rect(folder_row);
        let press = Event::PointerPressed {
            x: rect.x + 10,
            y: rect.y + 10,
            button: PointerButton::Primary,
        };
        app.event(&press, &mut control);
        // Move far enough to be a drag, then release on the same folder row.
        app.event(
            &Event::PointerMoved {
                x: rect.x + 60,
                y: rect.y + 10,
            },
            &mut control,
        );
        app.event(
            &Event::PointerReleased {
                x: rect.x + 60,
                y: rect.y + 10,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        assert_eq!(app.status, "A folder can't be dropped into itself.");
        assert!(dir.path().join("Folder").is_dir());
    }

    #[test]
    fn properties_describe_one_entry_and_a_vanished_one_says_why() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let text = properties_text(&properties::read(&dir.path().join("a.txt")).unwrap());
        assert!(text.contains("Name: a.txt"), "{text}");
        assert!(text.contains("Size: 1 byte"), "{text}");
        assert!(text.contains("Permissions: rw"), "{text}");
        let folder = properties_text(&properties::read(&dir.path().join("Folder")).unwrap());
        assert!(folder.contains("Size: Not counted"), "{folder}");
        select(&mut app, "a.txt");
        app.show_properties();
        assert!(app.dialog.is_some(), "the command opens a dialog");
        // Gone since the listing was read: an explicit error, not a guess.
        std::fs::remove_file(dir.path().join("a.txt")).unwrap();
        app.dialog = None;
        app.show_properties();
        assert!(app.dialog.is_some());
        let error = properties::read(&dir.path().join("a.txt")).unwrap_err();
        assert!(error.contains("it no longer exists"), "{error}");
    }

    #[test]
    fn removable_volumes_are_listed_and_only_a_failure_to_read_them_is_mentioned() {
        let none = places(None, None, None);
        let row = none.iter().find(|place| place.unavailable).unwrap();
        assert_eq!(row.name, "Can't read drives");
        assert!(row.path.is_none());
        let unread = places(None, Some(&[]), None);
        assert!(
            unread.iter().any(|place| place.unavailable),
            "no mounts does not mean no drives"
        );
        for mounts in [None, Some(&[][..])] {
            assert!(
                !places(None, mounts, Some(&[]))
                    .iter()
                    .any(|place| place.unavailable),
                "no drives, no row"
            );
        }
        let volume = volumes::Volume {
            mount: PathBuf::from("/media/alice/USB"),
            label: "USB".into(),
            fs_type: "vfat".into(),
        };
        let mounted = places(None, Some(std::slice::from_ref(&volume)), None);
        assert!(mounted.iter().any(|place| place.name == "USB"
            && place.path.as_deref() == Some(Path::new("/media/alice/USB"))));
        assert!(!mounted.iter().any(|place| place.unavailable));
    }

    fn usb(mount: Option<&str>, ejectable: bool) -> devices::Device {
        devices::Device {
            block: slopos_core::ipc::IpcObjectPath::new(
                "/org/freedesktop/UDisks2/block_devices/sdb1",
            )
            .unwrap(),
            drive: Some(
                slopos_core::ipc::IpcObjectPath::new("/org/freedesktop/UDisks2/drives/usb")
                    .unwrap(),
            ),
            label: "Photos".into(),
            fs_type: "vfat".into(),
            mount: mount.map(PathBuf::from),
            ejectable,
        }
    }

    /// An app whose device worker is replaced by one the test drives.
    fn app_with_devices(
        list: Vec<devices::Device>,
    ) -> (
        FilesApp,
        std::sync::mpsc::Sender<devices::Answer>,
        tokio::sync::mpsc::UnboundedReceiver<(devices::Action, devices::Device)>,
        tempfile::TempDir,
    ) {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let (service, answers, queued) = devices::Service::for_test();
        app.device_service = Some(service);
        answers.send(devices::Answer::Devices(Ok(list))).unwrap();
        assert!(app.poll_workers());
        (app, answers, queued, dir)
    }

    fn device_place(app: &FilesApp) -> usize {
        app.places
            .iter()
            .position(|place| place.device.is_some())
            .expect("the device is listed")
    }

    #[test]
    fn trash_stays_marked_when_the_drives_row_goes_away() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.in_trash = true;
        let marked = |app: &FilesApp| {
            let rows = app.sidebar.selection();
            rows.iter()
                .map(|row| app.places[*row].name.clone())
                .collect::<Vec<_>>()
        };
        app.apply_device_answer(devices::Answer::Devices(Err("no UDisks2".into())));
        assert!(app.places.iter().any(|place| place.unavailable));
        assert_eq!(marked(&app), ["Trash"]);
        app.apply_device_answer(devices::Answer::Devices(Ok(Vec::new())));
        assert!(!app.places.iter().any(|place| place.unavailable));
        assert_eq!(marked(&app), ["Trash"]);
    }

    #[test]
    fn removable_devices_are_listed_mounted_or_not() {
        let unmounted = usb(None, true);
        let list = places(None, None, Some(std::slice::from_ref(&unmounted)));
        let row = list.iter().find(|place| place.name == "Photos").unwrap();
        assert!(row.path.is_none() && !row.unavailable);
        assert_eq!(row.device.as_ref(), Some(&unmounted));
        assert!(
            !list.iter().any(|place| place.unavailable),
            "a device is not 'unavailable'"
        );
        let mounted = usb(Some("/run/media/u/Photos"), true);
        let list = places(None, None, Some(std::slice::from_ref(&mounted)));
        let row = list.iter().find(|place| place.name == "Photos").unwrap();
        assert_eq!(row.path.as_deref(), Some(Path::new("/run/media/u/Photos")));
    }

    #[test]
    fn udisks_devices_replace_the_mount_table_and_losing_them_restores_it() {
        let (mut app, answers, _queued, _dir) = app_with_devices(vec![usb(None, true)]);
        assert!(app.places.iter().any(|place| place.name == "Photos"));
        answers
            .send(devices::Answer::Devices(Err("no UDisks2".into())))
            .unwrap();
        assert!(app.poll_workers());
        assert!(app.devices.is_none());
        assert!(!app.places.iter().any(|place| place.name == "Photos"));
    }

    #[test]
    fn choosing_an_unmounted_device_asks_to_mount_it() {
        let (mut app, _answers, mut queued, _dir) = app_with_devices(vec![usb(None, true)]);
        let index = device_place(&app);
        app.go_place(index);
        let (action, device) = queued.try_recv().expect("a mount is queued");
        assert_eq!(action, devices::Action::Mount);
        assert_eq!(device.label, "Photos");
        assert_eq!(app.status, "Mounting Photos…");
    }

    #[test]
    fn volume_commands_follow_the_device_state() {
        let mut control = Control::default();
        let (mut app, _answers, mut queued, _dir) =
            app_with_devices(vec![usb(Some("/run/media/u/Photos"), true)]);
        app.menu_device = Some(usb(Some("/run/media/u/Photos"), true));
        assert!(!app.enabled(Command::MountVolume), "already mounted");
        assert!(app.enabled(Command::UnmountVolume));
        assert!(app.enabled(Command::EjectVolume));
        app.run(Command::EjectVolume, &mut control);
        assert_eq!(queued.try_recv().unwrap().0, devices::Action::Eject);
        app.run(Command::UnmountVolume, &mut control);
        assert_eq!(queued.try_recv().unwrap().0, devices::Action::Unmount);
        app.run(Command::MountVolume, &mut control);
        assert!(
            queued.try_recv().is_err(),
            "a mounted device is not mounted again"
        );
        // A drive that can't be ejected offers no Eject.
        app.menu_device = Some(usb(Some("/run/media/u/Photos"), false));
        assert!(!app.enabled(Command::EjectVolume));
        // An unmounted device can only be mounted.
        app.menu_device = Some(usb(None, true));
        assert!(app.enabled(Command::MountVolume));
        assert!(!app.enabled(Command::UnmountVolume));
        // With nothing targeted, none of the three is offered.
        app.menu_device = None;
        app.sidebar.clear_selection();
        for command in [
            Command::MountVolume,
            Command::UnmountVolume,
            Command::EjectVolume,
        ] {
            assert!(!app.enabled(command));
        }
    }

    #[test]
    fn the_sidebar_context_menu_opens_for_a_device_only() {
        let (mut app, _answers, _queued, _dir) =
            app_with_devices(vec![usb(Some("/run/media/u/Photos"), true)]);
        let index = device_place(&app);
        let rect = app.sidebar.row_rect(index);
        let mut control = Control::default();
        app.event(
            &Event::PointerPressed {
                x: rect.x + 4,
                y: rect.y + 4,
                button: PointerButton::Secondary,
            },
            &mut control,
        );
        assert!(app.context.is_open());
        let labels: Vec<&str> = app.context.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["Mount", "Unmount", "Eject"]);
        assert!(
            !app.context.items[0].enabled,
            "Mount is off for a mounted device"
        );
        assert!(app.context.items[1].enabled && app.context.items[2].enabled);
        assert_eq!(
            app.menu_device.as_ref().map(|d| d.label.as_str()),
            Some("Photos")
        );
    }

    #[test]
    fn finished_actions_are_reported_and_failures_open_a_message() {
        let (mut app, answers, _queued, _dir) = app_with_devices(vec![usb(None, true)]);
        answers
            .send(devices::Answer::Done {
                action: devices::Action::Eject,
                label: "Photos".into(),
                result: Ok(None),
            })
            .unwrap();
        assert!(app.poll_workers());
        assert_eq!(app.status, "Photos can be removed safely.");
        assert!(app.dialog.is_none());
        answers
            .send(devices::Answer::Done {
                action: devices::Action::Unmount,
                label: "Photos".into(),
                result: Err("target is busy".into()),
            })
            .unwrap();
        assert!(app.poll_workers());
        let (dialog, _) = app.dialog.as_ref().expect("the failure is shown");
        assert!(dialog.title.contains("Can't unmount Photos"));
        assert!(dialog.message.contains("target is busy"));
    }

    #[test]
    fn a_finished_mount_opens_the_mounted_folder() {
        let (mut app, answers, _queued, dir) = app_with_devices(vec![usb(None, true)]);
        let mount = dir.path().join("sub");
        std::fs::create_dir(&mount).unwrap();
        answers
            .send(devices::Answer::Done {
                action: devices::Action::Mount,
                label: "Photos".into(),
                result: Ok(Some(mount.clone())),
            })
            .unwrap();
        assert!(app.poll_workers());
        // The listing worker may already have replaced the status with its own
        // ("This folder is empty"), so only the navigation is asserted.
        settle(&mut app);
        assert_eq!(app.state.current, mount);
    }

    #[test]
    fn without_a_device_service_the_actions_say_so() {
        let (mut app, _answers, _queued, _dir) = app_with_devices(vec![usb(None, true)]);
        app.device_service = None;
        app.volume_action(devices::Action::Mount, usb(None, true));
        assert_eq!(app.status, "Removable devices are unavailable.");
    }

    #[test]
    fn select_all_in_a_large_folder_keeps_every_row_selected() {
        let dir = fixture();
        for index in 0..3000 {
            std::fs::write(dir.path().join(format!("bulk{index:05}")), b"").unwrap();
        }
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        settle(&mut app);
        app.list.select_all();
        // Rebuilding the rows keeps the selection; each row is checked in
        // constant time, so this stays fast for a large folder.
        app.rebuild_rows();
        assert!(app.rows.len() > 3000);
        assert_eq!(app.list.selection().len(), app.rows.len());
    }

    #[test]
    fn shift_drop_moves_the_selection_instead_of_copying_it() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        select(&mut app, "a.txt");
        let folder = app
            .rows
            .iter()
            .position(|row| row.name == "Folder")
            .unwrap();
        let rect = app.list.row_rect(folder);
        let sources = app.selected_paths();
        app.finish_drag(rect.x + 40, rect.y + 10, true, &sources);
        settle(&mut app);
        assert!(dir.path().join("Folder").join("a.txt").exists());
        assert!(
            !dir.path().join("a.txt").exists(),
            "Shift moves, so the source is gone"
        );
    }

    #[test]
    fn dropping_onto_a_sidebar_place_copies_into_that_folder() {
        let dir = fixture();
        let target = dir.path().join("Scratch");
        std::fs::create_dir(&target).unwrap();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        // Point an existing place at a folder inside the fixture, so the
        // test never writes outside its own temporary directory.
        let place = app
            .places
            .iter()
            .position(|place| place.name == "Computer")
            .unwrap();
        app.places[place].path = Some(target.clone());
        let rect = app.sidebar.row_rect(place);
        select(&mut app, "a.txt");
        let sources = app.selected_paths();
        app.finish_drag(rect.x + 10, rect.y + 5, false, &sources);
        settle(&mut app);
        assert!(target.join("a.txt").exists(), "a plain drop copies");
        assert!(dir.path().join("a.txt").exists(), "the source stays");
    }

    #[test]
    fn files_dropped_from_another_window_are_copied_checked_and_never_overwrite_silently() {
        let dir = fixture();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("from-desktop.txt"), b"d").unwrap();
        std::fs::write(outside.path().join("a.txt"), b"other a").unwrap();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let mut control = Control::default();
        let drop = |paths: Vec<PathBuf>, x, y, action| Event::FilesDropped {
            paths,
            x,
            y,
            action,
        };
        // Over empty space the folder on screen takes the copy; the source stays.
        let (x, y) = (app.window.0 as i32 - 20, app.window.1 as i32 - 20);
        app.event(
            &drop(
                vec![outside.path().join("from-desktop.txt")],
                x,
                y,
                DropAction::Copy,
            ),
            &mut control,
        );
        settle(&mut app);
        assert!(dir.path().join("from-desktop.txt").exists());
        assert!(outside.path().join("from-desktop.txt").exists());
        // A name that exists asks (Skip / Keep Both / Replace); nothing is lost.
        app.event(
            &drop(vec![outside.path().join("a.txt")], x, y, DropAction::Copy),
            &mut control,
        );
        settle(&mut app);
        assert!(
            matches!(app.dialog, Some((_, Pending::Conflict(_)))),
            "{:?}",
            app.status
        );
        assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap(), b"a");
        app.dialog = None;
        // A folder row takes the drop into that folder; a move removes the source.
        let folder = app
            .rows
            .iter()
            .position(|row| row.name == "Folder")
            .unwrap();
        let rect = app.list.row_rect(folder);
        app.event(
            &drop(
                vec![outside.path().join("a.txt")],
                rect.x + 40,
                rect.y + 10,
                DropAction::Move,
            ),
            &mut control,
        );
        settle(&mut app);
        assert_eq!(
            std::fs::read(dir.path().join("Folder/a.txt")).unwrap(),
            b"other a"
        );
        assert!(!outside.path().join("a.txt").exists());
        // The sender is not trusted: relative and vanished paths are refused.
        app.event(
            &drop(
                vec![
                    PathBuf::from("relative.txt"),
                    outside.path().join("gone.txt"),
                ],
                x,
                y,
                DropAction::Copy,
            ),
            &mut control,
        );
        assert!(app.status.contains("Nothing dropped"), "{}", app.status);
        // Dropping into Trash or a network view is refused with the reason.
        app.in_trash = true;
        app.event(
            &drop(
                vec![outside.path().join("from-desktop.txt")],
                x,
                y,
                DropAction::Copy,
            ),
            &mut control,
        );
        assert!(app.status.contains("Trash"), "{}", app.status);
        app.in_trash = false;
        // Hover feedback names the destination.
        app.event(&Event::FileDragOver { x, y }, &mut control);
        assert!(
            app.status.starts_with("Drop to put the items in"),
            "{}",
            app.status
        );
    }

    #[test]
    fn icon_view_requests_a_thumbnail_and_shows_it_once_made() {
        let dir = fixture();
        std::fs::write(
            dir.path().join("logo.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="red"/></svg>"#,
        )
        .unwrap();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        app.set_icon_view(true);
        let index = app
            .rows
            .iter()
            .position(|row| row.name == "logo.svg")
            .unwrap();
        let (path, version) = (
            app.rows[index].path.clone(),
            (app.rows[index].modified_at, app.rows[index].identity),
        );
        let surface = RasterSurface::new(WIDTH, HEIGHT, Scale::new(1).unwrap()).unwrap();
        // Painting asks for the missing thumbnail; decoding happens off the UI thread.
        app.paint(&surface);
        assert!(
            app.thumb_inflight.contains_key(&path),
            "a thumbnail was requested"
        );
        let started = std::time::Instant::now();
        while !matches!(app.thumbs.lookup(&path, version), Lookup::Image(_)) {
            app.poll_workers();
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "no thumbnail arrived"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        app.paint(&surface);
        assert!(app.thumb_inflight.is_empty(), "nothing is requested twice");
    }

    #[test]
    fn missing_folder_reports_an_error_and_tab_moves_focus() {
        let mut app = FilesApp::new(PathBuf::from("/this/does/not/exist/slopos-files")).unwrap();
        assert!(app.initial_snapshot().is_err());
        assert!(app.status.contains("Cannot read folder"));
        let mut control = Control::default();
        // From the file list, Tab reaches the Places sidebar, then the toolbar.
        app.event(&key(Key::Tab), &mut control);
        assert_eq!(app.focus.focused(), Some(PLACES_ID));
        assert!(app.sidebar.focused && !app.list.focused);
        app.event(&key(Key::Tab), &mut control);
        assert_eq!(app.focus.focused(), Some(BACK_ID));
    }

    #[test]
    fn pressing_a_toolbar_button_moves_focus_to_it() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let bounds = app.home.bounds;
        let mut control = Control::default();
        app.event(
            &Event::PointerPressed {
                x: bounds.x + bounds.width as i32 / 2,
                y: bounds.y + bounds.height as i32 / 2,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        assert_eq!(app.focus.focused(), Some(HOME_ID));
        assert!(app.home.focused && !app.list.focused);
    }

    #[test]
    fn accessibility_actions_from_a_replaced_listing_are_ignored() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let mut control = Control::default();
        // Row 1 is "a.txt" now; showing dotfiles puts ".hidden" in that row.
        let stale = app.list.row_node_id(1);
        app.event(&ctrl('h'), &mut control);
        assert_eq!(app.rows[1].name, ".hidden");
        let selected = app.list.selection();
        app.accessibility_request(&AccessibilityRequest::Click(stale), &mut control);
        assert_eq!(app.list.selection(), selected);
        // An id from the current listing still reaches its row.
        let current = app.list.row_node_id(2);
        app.accessibility_request(&AccessibilityRequest::Focus(current), &mut control);
        assert_eq!(app.list.selection(), vec![2]);
    }

    #[test]
    fn open_refuses_an_item_replaced_since_the_folder_was_read() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        // Replace a.txt with another file under the same name.
        std::fs::write(dir.path().join("c.txt"), b"new").unwrap();
        std::fs::rename(dir.path().join("c.txt"), dir.path().join("a.txt")).unwrap();
        select(&mut app, "a.txt");
        let mut control = Control::default();
        app.run(Command::Open, &mut control);
        assert!(app.status.contains("changed since the folder was read"));
    }

    #[test]
    fn places_list_standard_folders_and_navigate() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("Documents")).unwrap();
        std::fs::create_dir(home.path().join("Pictures")).unwrap();
        let names: Vec<String> = places(Some(home.path()), None, None)
            .into_iter()
            .map(|place| place.name)
            .collect();
        assert_eq!(
            names,
            [
                "Home",
                "Documents",
                "Pictures",
                "Computer",
                "Can't read drives",
                "Trash"
            ]
        );
        assert_eq!(places(None, None, None).len(), 3);
        assert_eq!(
            folder_icons(&home.path().join("Pictures"), Some(home.path())),
            ["folder-pictures", "folder"]
        );
        assert_eq!(
            folder_icons(Path::new("/tmp"), Some(home.path())),
            ["folder"]
        );
        assert_eq!(
            file_icons("image/png"),
            ["image-png", "image-x-generic", "text-x-generic"]
        );
        assert_eq!(
            file_icons("application/pdf"),
            ["application-pdf", "application-x-generic", "text-x-generic"]
        );

        // Choosing a place goes there, and the sidebar follows navigation.
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        assert_eq!(app.sidebar.selection(), Vec::<usize>::new());
        let computer = app
            .places
            .iter()
            .position(|p| p.name == "Computer")
            .unwrap();
        let trash = app.places.iter().position(|p| p.name == "Trash").unwrap();
        app.sidebar.select_only(trash);
        app.go_place(trash);
        assert!(app.in_trash);
        app.go_place(computer);
        settle(&mut app);
        assert!(!app.in_trash);
        assert_eq!(app.state.current, PathBuf::from("/"));
        app.refresh_controls();
        assert_eq!(app.sidebar.selection(), vec![computer]);
    }

    #[test]
    fn navigation_open_up_back_forward() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        assert!(!app.back.enabled);
        select(&mut app, "Folder");
        let mut control = Control::default();
        app.event(&key(Key::Enter), &mut control);
        settle(&mut app);
        assert_eq!(app.state.current, dir.path().join("Folder"));
        assert!(app.back.enabled);
        app.event(&key(Key::Backspace), &mut control);
        settle(&mut app);
        assert_eq!(app.state.current, dir.path());
        // Up selects the folder we came from.
        assert_eq!(app.selected_rows()[0].name, "Folder");
    }

    #[test]
    fn copy_paste_conflict_keep_both_rename_and_trash_journey() {
        let dir = fixture();
        let _guard = trash::TEST_ENV.lock().unwrap_or_else(|p| p.into_inner());
        let data = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_DATA_HOME", data.path());
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let mut control = Control::default();
        select(&mut app, "a.txt");
        app.event(&ctrl('c'), &mut control);
        assert!(control.pending_clipboard().unwrap().ends_with("a.txt"));
        app.event(&ctrl('v'), &mut control);
        settle(&mut app);
        // Pasting into the same folder duplicates.
        assert!(dir.path().join("a 2.txt").exists());
        // Rename via F2.
        select(&mut app, "a 2.txt");
        app.event(&key(Key::Function(2)), &mut control);
        assert!(app.dialog.is_some());
        app.event(&ctrl('a'), &mut control);
        for c in "renamed.txt".chars() {
            app.event(&key(Key::Character(c)), &mut control);
        }
        app.event(&key(Key::Enter), &mut control);
        settle(&mut app);
        assert!(dir.path().join("renamed.txt").exists());
        assert_eq!(app.selected_rows()[0].name, "renamed.txt");
        // Copy into Folder, then again: the conflict dialog offers Keep Both.
        app.clipboard = Some((vec![dir.path().join("a.txt")], false));
        app.state.current = dir.path().join("Folder");
        app.event(&ctrl('v'), &mut control);
        settle(&mut app);
        app.event(&ctrl('v'), &mut control);
        settle(&mut app);
        assert!(matches!(app.dialog, Some((_, Pending::Conflict(_)))));
        app.event(&key(Key::Enter), &mut control); // default: Keep Both
        settle(&mut app);
        assert!(dir.path().join("Folder/a 2.txt").exists());
        // Delete moves to the Trash; Trash view lists it; restore brings it back.
        app.state.current = dir.path().to_path_buf();
        app.request(dir.path().to_path_buf(), Navigation::Refresh);
        settle(&mut app);
        select(&mut app, "renamed.txt");
        app.event(&key(Key::Delete), &mut control);
        settle(&mut app);
        assert!(!dir.path().join("renamed.txt").exists());
        app.run(Command::GoTrash, &mut control);
        assert_eq!(app.rows.len(), 1);
        app.list.select_only(0);
        app.run(Command::Restore, &mut control);
        settle(&mut app);
        assert!(dir.path().join("renamed.txt").exists());
        std::env::remove_var("XDG_DATA_HOME");
    }

    #[test]
    fn compress_and_extract_from_the_menus() {
        let dir = fixture();
        std::fs::write(dir.path().join("Folder/inside.txt"), b"inside").unwrap();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let mut control = Control::default();
        // Nothing to extract in a text file.
        select(&mut app, "a.txt");
        assert!(app.enabled(Command::Compress) && !app.enabled(Command::Extract));
        // File › Compress on Folder makes Folder.zip and selects it.
        select(&mut app, "Folder");
        // The menu's enabled items follow the selection.
        app.refresh_controls();
        let compress = FILE_MENU
            .iter()
            .position(|(_, _, command)| *command == Some(Command::Compress))
            .unwrap();
        app.event(
            &Event::MenuChosen {
                menu: 0,
                item: compress,
            },
            &mut control,
        );
        settle(&mut app);
        assert!(dir.path().join("Folder.zip").is_file(), "{}", app.status);
        assert_eq!(app.selected_rows()[0].name, "Folder.zip");
        assert!(app.enabled(Command::Extract));
        // Extract Here next to it: "Folder 2", since "Folder" exists.
        app.run(Command::Extract, &mut control);
        settle(&mut app);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("Folder 2/inside.txt")).unwrap(),
            "inside"
        );
        assert_eq!(app.selected_rows()[0].name, "Folder 2");
        // A broken archive reports why and leaves nothing behind.
        std::fs::write(dir.path().join("broken.tar.gz"), b"not gzip").unwrap();
        app.request(dir.path().to_path_buf(), Navigation::Refresh);
        settle(&mut app);
        select(&mut app, "broken.tar.gz");
        app.run(Command::Extract, &mut control);
        settle(&mut app);
        assert!(!dir.path().join("broken").exists());
        assert!(
            app.dialog.is_some() || app.status.contains("not an archive"),
            "{}",
            app.status
        );
        // The context menu offers both on a selection.
        app.dialog = None;
        select(&mut app, "a.txt");
        app.open_context_menu(10, 10);
        let labels: Vec<&str> = app.context.items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"Compress") && labels.contains(&"Extract Here"));
    }

    #[test]
    fn permanent_delete_needs_confirmation_and_escape_cancels() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let mut control = Control::default();
        select(&mut app, "a.txt");
        app.event(
            &Event::KeyPressed {
                key: Key::Delete,
                modifiers: Modifiers {
                    shift: true,
                    ..Modifiers::default()
                },
            },
            &mut control,
        );
        assert!(matches!(app.dialog, Some((_, Pending::ConfirmDelete(_)))));
        // Enter is the safe default (Cancel) for destructive dialogs.
        app.event(&key(Key::Enter), &mut control);
        settle(&mut app);
        assert!(dir.path().join("a.txt").exists());
        app.event(
            &Event::KeyPressed {
                key: Key::Delete,
                modifiers: Modifiers {
                    shift: true,
                    ..Modifiers::default()
                },
            },
            &mut control,
        );
        app.event(&key(Key::Tab), &mut control);
        app.event(&key(Key::Space), &mut control);
        settle(&mut app);
        assert!(!dir.path().join("a.txt").exists());
    }

    #[test]
    fn network_listing_is_read_only_and_failures_are_text() {
        let dir = fixture();
        let mut app = FilesApp::new(dir.path().to_path_buf()).unwrap();
        app.initial_snapshot().unwrap();
        let mut control = Control::default();
        // A malformed address fails in the status bar; nothing is requested.
        app.request_network("smb://bad_host/share");
        assert!(
            app.status.contains("server name contains"),
            "{}",
            app.status
        );
        assert!(app.pending_remote.is_none());

        let location = Location::parse("smb://nas.example/share").unwrap();
        app.pending_remote = Some((7, location.clone()));
        let names: Vec<String> = (0..5).map(|index| format!("n{index:05}")).collect();
        app.apply_network((7, location.clone(), Ok(names)));
        assert_eq!(app.rows.len(), 5);
        assert!(app.rows.iter().all(|row| row.path.as_os_str().is_empty()));
        assert_eq!(app.location.text(), "smb://nas.example/share");
        // Read-only: no file operations and no opening.
        app.list.select_only(0);
        for command in [
            Command::NewFolder,
            Command::Open,
            Command::Copy,
            Command::Trash,
            Command::Paste,
        ] {
            assert!(!app.enabled(command), "{command:?} must be unavailable");
        }
        app.run(Command::Open, &mut control);
        assert!(app.status.contains("can't be opened yet"), "{}", app.status);
        // An answer for a request that was superseded is ignored.
        app.apply_network((3, location.clone(), Ok(Vec::new())));
        assert_eq!(app.rows.len(), 5);
        // A sign-in failure keeps the listing and says why.
        app.pending_remote = Some((8, location.clone()));
        app.apply_network((8, location, Err(network::NetError::SignInRequired)));
        assert!(app.status.contains("Sign-in is required"), "{}", app.status);
        assert!(app.rows.len() == 5);
        // The address has no user: Files asks for one, then for the password.
        let (dialog, pending) = app.dialog.take().expect("a sign-in dialog opens");
        assert!(matches!(pending, Pending::SignInUser(_)), "{pending:?}");
        assert!(dialog.field_text().is_some());
        app.dialog_choice(pending, 1, Some("  alice ".into()));
        let (dialog, pending) = app.dialog.take().expect("the password is asked next");
        let Pending::SignInPassword(asked, user) = pending.clone() else {
            panic!("expected the password step, got {pending:?}");
        };
        assert_eq!(user, "alice");
        // The password field is masked and exposed to assistive technology as one.
        assert!(dialog
            .accessibility_nodes()
            .iter()
            .any(|(_, n)| n.role() == accesskit::Role::PasswordInput));
        // Cancel sends nothing.
        app.dialog_choice(pending.clone(), 0, None);
        assert!(app.pending_remote.is_none());
        assert!(app.status.contains("cancelled"), "{}", app.status);
        // Sign In hands the credentials to the network worker.
        app.dialog_choice(pending, 1, Some("hunter2".into()));
        assert!(app.pending_remote.is_some());
        assert!(app.status.contains("Connecting"), "{}", app.status);
        assert_eq!(asked.host, "nas.example");
        // A rejected password asks again, with the reason, but only so often.
        let seq = app.pending_remote.as_ref().unwrap().0;
        app.apply_network((seq, asked.clone(), Err(network::NetError::SignInRejected)));
        // The address named no user, so the user is asked again too: the name
        // may be what the server refused.
        let (dialog, pending) = app.dialog.take().expect("asked again");
        assert!(matches!(pending, Pending::SignInUser(_)), "{pending:?}");
        assert!(dialog.field_text().is_some());
        app.sign_in_attempts = MAX_SIGN_IN_ATTEMPTS;
        app.pending_remote = Some((seq + 1, asked.clone()));
        app.apply_network((seq + 1, asked, Err(network::NetError::SignInRejected)));
        let (_, pending) = app.dialog.take().expect("a message at the limit");
        assert!(matches!(pending, Pending::Message), "{pending:?}");
        assert_eq!(app.rows.len(), 5);
        // Going to a local folder leaves the network view.
        app.dialog = None;
        app.request(dir.path().to_path_buf(), Navigation::New);
        settle(&mut app);
        assert!(app.remote.is_none());
        assert!(app.rows.iter().any(|row| row.name == "a.txt"));
    }

    #[test]
    fn formats_are_readable() {
        assert_eq!(format_size(1), "1 byte");
        assert_eq!(format_size(999), "999 bytes");
        assert_eq!(format_size(1_500_000), "1.5 MB");
        assert_eq!(format_time(None), "—");
        assert_eq!(format_time(Some(std::time::UNIX_EPOCH)).len(), 16);
    }
}
