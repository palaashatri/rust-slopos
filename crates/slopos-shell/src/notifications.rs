//! SLOPOS notification service.
//!
//! SLOPOS owns `org.freedesktop.Notifications` when no other daemon already
//! owns it, while retaining the same presenter for shell-local notifications.

use gdk_pixbuf::{InterpType, Pixbuf};
use gtk::atk::prelude::AtkObjectExt;
use gtk::prelude::*;
use gtk::{
    Align, Box as GtkBox, Button, Image, Label, Orientation, Window, WindowPosition, WindowType,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;
use zbus::zvariant::OwnedValue;

const NOTIFICATION_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFICATION_INTERFACE: &str = "org.freedesktop.Notifications";
const NOTIFICATION_BUS_NAME: &str = "org.freedesktop.Notifications";
const REASON_EXPIRED: u32 = 1;
const REASON_DISMISSED: u32 = 2;
const REASON_CLOSED: u32 = 3;

static NEXT_NOTIFICATION_ID: AtomicU32 = AtomicU32::new(1);
static UI_SENDER: OnceLock<Sender<UiCommand>> = OnceLock::new();

enum UiCommand {
    Show {
        id: u32,
        summary: String,
        body: String,
        icon: String,
        expire_timeout_ms: i32,
    },
    Close {
        id: u32,
        reason: u32,
    },
    DbusConnection(zbus::blocking::Connection),
}

#[derive(Clone)]
struct FreedesktopNotifications {
    sender: Sender<UiCommand>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FreedesktopNotifications {
    fn get_capabilities(&self) -> Vec<String> {
        vec!["body".to_string()]
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id == 0 {
            next_notification_id()
        } else {
            replaces_id
        };
        dispatch(
            &self.sender,
            UiCommand::Show {
                id,
                summary: summary.to_string(),
                body: body.to_string(),
                icon: app_icon.to_string(),
                expire_timeout_ms: expire_timeout,
            },
        );
        id
    }

    fn close_notification(&self, id: u32) {
        dispatch(
            &self.sender,
            UiCommand::Close {
                id,
                reason: REASON_CLOSED,
            },
        );
    }

    #[zbus(out_args("name", "vendor", "version", "spec_version"))]
    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "SLOPOS Notifications".to_string(),
            "SLOPOS-I".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
            "1.2".to_string(),
        )
    }
}

pub struct NotificationServer;

impl NotificationServer {
    pub fn start() {
        let (sender, receiver) = mpsc::channel();
        if UI_SENDER.set(sender.clone()).is_err() {
            log::warn!("Notification presenter was already initialized");
            return;
        }

        install_ui_pump(receiver);
        spawn_dbus_service(sender);
        log::info!("Initialized SLOPOS notification presenter");
    }

    pub fn show_toast(summary: &str, body: &str, icon: &str) {
        let Some(sender) = UI_SENDER.get() else {
            log::warn!("Notification requested before presenter initialization: {summary}");
            return;
        };
        dispatch(
            sender,
            UiCommand::Show {
                id: next_notification_id(),
                summary: summary.to_string(),
                body: body.to_string(),
                icon: icon.to_string(),
                expire_timeout_ms: 6000,
            },
        );
    }
}

fn spawn_dbus_service(sender: Sender<UiCommand>) {
    thread::spawn(move || {
        let service = FreedesktopNotifications {
            sender: sender.clone(),
        };
        let connection = match zbus::blocking::connection::Builder::session()
            .and_then(|builder| builder.name(NOTIFICATION_BUS_NAME))
            .and_then(|builder| builder.serve_at(NOTIFICATION_PATH, service))
            .and_then(|builder| builder.build())
        {
            Ok(connection) => connection,
            Err(error) => {
                log::warn!(
                    "Could not own {NOTIFICATION_BUS_NAME}; local notifications remain available: {error}"
                );
                return;
            }
        };

        log::info!("SLOPOS owns {NOTIFICATION_BUS_NAME}");
        dispatch(&sender, UiCommand::DbusConnection(connection));
        // zbus runs its internal executor for the lifetime of the connection.
        // Keep this dedicated server thread parked until the process exits.
        loop {
            thread::park();
        }
    });
}

struct UiPump {
    receiver: Receiver<UiCommand>,
    windows: Rc<RefCell<HashMap<u32, Window>>>,
    dbus_connection: Rc<RefCell<Option<zbus::blocking::Connection>>>,
}

thread_local! {
    // Lives on the GTK thread; other threads reach it through `dispatch`.
    static UI_PUMP: RefCell<Option<UiPump>> = const { RefCell::new(None) };
}

fn install_ui_pump(receiver: Receiver<UiCommand>) {
    UI_PUMP.with(|pump| {
        *pump.borrow_mut() = Some(UiPump {
            receiver,
            windows: Rc::new(RefCell::new(HashMap::new())),
            dbus_connection: Rc::new(RefCell::new(None)),
        });
    });
}

/// Queue a command and wake the GTK main loop to handle it. Safe to call from
/// any thread; nothing polls for commands.
fn dispatch(sender: &Sender<UiCommand>, command: UiCommand) {
    if sender.send(command).is_ok() {
        glib::idle_add_once(drain_ui_commands);
    }
}

fn drain_ui_commands() {
    UI_PUMP.with(|pump| {
        let pump = pump.borrow();
        let Some(pump) = pump.as_ref() else {
            return;
        };
        while let Ok(command) = pump.receiver.try_recv() {
            match command {
                UiCommand::Show {
                    id,
                    summary,
                    body,
                    icon,
                    expire_timeout_ms,
                } => show_window(
                    id,
                    &summary,
                    &body,
                    &icon,
                    expire_timeout_ms,
                    pump.windows.clone(),
                    pump.dbus_connection.clone(),
                ),
                UiCommand::Close { id, reason } => {
                    if let Some(window) = pump.windows.borrow_mut().remove(&id) {
                        window.close();
                        emit_closed(pump.dbus_connection.borrow().as_ref(), id, reason);
                    }
                }
                UiCommand::DbusConnection(connection) => {
                    *pump.dbus_connection.borrow_mut() = Some(connection);
                }
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn show_window(
    id: u32,
    summary: &str,
    body: &str,
    icon: &str,
    expire_timeout_ms: i32,
    windows: Rc<RefCell<HashMap<u32, Window>>>,
    dbus_connection: Rc<RefCell<Option<zbus::blocking::Connection>>>,
) {
    // Replacements update the visual notification without emitting a closed
    // signal for the superseded presentation.
    if let Some(previous) = windows.borrow_mut().remove(&id) {
        previous.close();
    }

    let window = Window::new(WindowType::Toplevel);
    window.set_title(&format!("SLOPOS Notification {id}"));
    window.set_app_paintable(true);
    if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&window) {
        if let Some(visual) = screen.rgba_visual() {
            window.set_visual(Some(&visual));
        }
    }
    window
        .style_context()
        .add_class("slopos-notification-window");
    window.connect_draw(|_, cr| {
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.set_operator(gtk::cairo::Operator::Source);
        let _ = cr.paint();
        glib::Propagation::Proceed
    });
    set_accessible_name(&window, "SLOPOS notification");
    let area = work_area();
    let width = 340;
    let height = 116;
    let stack_index = windows.borrow().len().min(3) as i32;
    window.set_default_size(width, height);
    window.set_position(WindowPosition::None);
    window.move_(
        (area.x + area.width - width - 12).max(area.x),
        notification_top_y(stack_index, area, height),
    );
    window.set_decorated(false);
    window.set_keep_above(true);
    window.set_skip_taskbar_hint(true);
    window.set_skip_pager_hint(true);

    let main_box = GtkBox::new(Orientation::Vertical, 6);
    main_box.style_context().add_class("slopos-notification");

    let content = GtkBox::new(Orientation::Horizontal, 9);
    if let Some(mark) = icon.is_empty().then(load_slopos_mark).flatten() {
        content.pack_start(&mark, false, false, 0);
    } else {
        let icon_name = if icon.is_empty() {
            "dialog-information-symbolic"
        } else {
            icon
        };
        content.pack_start(
            &Image::from_icon_name(Some(icon_name), gtk::IconSize::Dialog),
            false,
            false,
            0,
        );
    }

    let text = GtkBox::new(Orientation::Vertical, 2);
    let title = Label::new(Some(summary));
    title.style_context().add_class("slopos-notification-title");
    title.set_xalign(0.0);
    title.set_ellipsize(pango::EllipsizeMode::End);
    set_accessible_name(
        &title,
        if summary.is_empty() {
            "Notification"
        } else {
            summary
        },
    );
    text.pack_start(&title, false, false, 0);

    if !body.is_empty() {
        let message = Label::new(Some(body));
        message.set_xalign(0.0);
        message.set_line_wrap(true);
        message.set_line_wrap_mode(pango::WrapMode::WordChar);
        message.set_ellipsize(pango::EllipsizeMode::End);
        message.set_lines(3);
        message.set_max_width_chars(43);
        set_accessible_name(&message, "Notification message");
        text.pack_start(&message, false, false, 0);
    }
    content.pack_start(&text, true, true, 0);
    main_box.pack_start(&content, true, true, 0);

    let dismiss = Button::with_label("Dismiss");
    dismiss.style_context().add_class("slopos-compact-button");
    dismiss.set_halign(Align::End);
    dismiss.set_tooltip_text(Some("Dismiss this notification"));
    set_accessible_name(&dismiss, "Dismiss notification");
    let dismiss_windows = windows.clone();
    let dismiss_connection = dbus_connection.clone();
    let close_target = window.clone();
    dismiss.connect_clicked(move |_| {
        dismiss_windows.borrow_mut().remove(&id);
        close_target.close();
        emit_closed(dismiss_connection.borrow().as_ref(), id, REASON_DISMISSED);
    });
    main_box.pack_start(&dismiss, false, false, 0);

    window.add(&main_box);
    window.show_all();
    windows.borrow_mut().insert(id, window.clone());

    let timeout_ms = normalized_timeout(expire_timeout_ms);
    if timeout_ms > 0 {
        let timeout_windows = windows;
        let timeout_connection = dbus_connection;
        glib::timeout_add_local(Duration::from_millis(timeout_ms), move || {
            if let Some(active) = timeout_windows.borrow_mut().remove(&id) {
                active.close();
                emit_closed(timeout_connection.borrow().as_ref(), id, REASON_EXPIRED);
            }
            glib::ControlFlow::Break
        });
    }
}

fn set_accessible_name<W>(widget: &W, name: &str)
where
    W: IsA<gtk::Widget>,
{
    let Some(accessible) = widget.accessible() else {
        return;
    };
    let Ok(accessible) = accessible.downcast::<gtk::atk::Object>() else {
        return;
    };
    accessible.set_name(name);
}

fn normalized_timeout(requested_ms: i32) -> u64 {
    match requested_ms {
        value if value < 0 => 6000,
        0 => 0,
        value => value.clamp(1000, 60_000) as u64,
    }
}

/// Only the brand logo is cropped to its centre emblem. The notification mark
/// is drawn edge to edge, so it is scaled in full whatever its size.
fn brand_logo_needs_crop(path: &Path, width: i32, height: i32) -> bool {
    path.ends_with("slopos-logo.png") && width >= 512 && height >= 512
}

fn load_slopos_mark() -> Option<Image> {
    // The notification mark is preferred everywhere; the brand logo is the fallback.
    let share_dir = env::var("SLOPOS_SHARE_DIR").ok().map(PathBuf::from);
    let mut candidates = Vec::new();
    if let Some(share) = &share_dir {
        candidates.push(share.join("slopos-i/icons/notification.png"));
    }
    candidates.extend([
        PathBuf::from("assets/icons/notification.png"),
        PathBuf::from("/usr/local/share/slopos-i/icons/notification.png"),
        PathBuf::from("/usr/share/slopos-i/icons/notification.png"),
    ]);
    if let Some(share) = &share_dir {
        candidates.push(share.join("slopos-i/slopos-logo.png"));
    }
    candidates.extend([
        PathBuf::from("assets/slopos-logo.png"),
        PathBuf::from("/usr/local/share/slopos-i/slopos-logo.png"),
        PathBuf::from("/usr/share/slopos-i/slopos-logo.png"),
    ]);
    candidates.into_iter().find_map(|path| {
        if !Path::new(&path).is_file() {
            return None;
        }
        let pixbuf = Pixbuf::from_file(&path).ok()?;
        let mark = if brand_logo_needs_crop(&path, pixbuf.width(), pixbuf.height()) {
            let crop = (pixbuf.width().min(pixbuf.height()) / 4).max(1);
            let x = (pixbuf.width() - crop) / 2;
            let y = ((pixbuf.height() * 3) / 10).min(pixbuf.height() - crop);
            pixbuf.new_subpixbuf(x, y, crop, crop)
        } else {
            pixbuf
        };
        let scaled = mark.scale_simple(28, 28, InterpType::Bilinear)?;
        Some(Image::from_pixbuf(Some(&scaled)))
    })
}

fn emit_closed(connection: Option<&zbus::blocking::Connection>, id: u32, reason: u32) {
    let Some(connection) = connection else {
        return;
    };
    if let Err(error) = connection.emit_signal(
        None::<&str>,
        NOTIFICATION_PATH,
        NOTIFICATION_INTERFACE,
        "NotificationClosed",
        &(id, reason),
    ) {
        log::warn!("Failed to emit NotificationClosed for {id}: {error}");
    }
}

fn next_notification_id() -> u32 {
    loop {
        let id = NEXT_NOTIFICATION_ID.fetch_add(1, Ordering::SeqCst);
        if id != 0 {
            return id;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Area {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

/// The primary monitor's work area: the screen minus panels such as the menu
/// bar, as reported by the window manager.
fn work_area() -> Area {
    gdk::Display::default()
        .and_then(|display| display.primary_monitor().or_else(|| display.monitor(0)))
        .map(|monitor| {
            let rect = monitor.workarea();
            Area {
                x: rect.x(),
                y: rect.y(),
                width: rect.width().max(1),
                height: rect.height().max(1),
            }
        })
        .unwrap_or(Area {
            x: 0,
            y: 26,
            width: 1280,
            height: 774,
        })
}

/// Toasts stack downward from just below the top of the work area, which
/// already excludes the menu bar, and never run off its bottom edge.
fn notification_top_y(stack_index: i32, area: Area, height: i32) -> i32 {
    const GAP: i32 = 8;
    const STEP: i32 = 124;
    let top = area.y + GAP;
    let desired = top + stack_index.max(0) * STEP;
    desired.min((area.y + area.height - height - GAP).max(top))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_brand_logo_is_cropped_to_its_emblem() {
        let logo = Path::new("/usr/share/slopos-i/slopos-logo.png");
        let mark = Path::new("/usr/share/slopos-i/icons/notification.png");
        assert!(brand_logo_needs_crop(logo, 1024, 1024));
        assert!(!brand_logo_needs_crop(mark, 1024, 1024));
        assert!(!brand_logo_needs_crop(logo, 256, 256));
    }

    /// The shipped mark must be its own edge-to-edge artwork. Checking the file
    /// name alone let a copy of the full brand logo through, which the top bar then
    /// scaled whole to 28×28.
    #[test]
    fn the_notification_mark_is_not_the_full_brand_logo() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mark_path = root.join("assets/icons/notification.png");
        let logo_path = root.join("assets/slopos-logo.png");
        let mark = std::fs::read(&mark_path).expect("the notification mark is shipped");
        let logo = std::fs::read(&logo_path).expect("the brand logo is shipped");
        assert_ne!(
            mark, logo,
            "notification.png must not be a copy of slopos-logo.png"
        );
        // A PNG's IHDR chunk stores width and height big-endian at bytes 16..24.
        let dims = |bytes: &[u8]| {
            let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
            let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
            (w, h)
        };
        let (w, h) = dims(&mark);
        assert_eq!(w, h, "the mark is square");
        assert!(
            w < 1024,
            "the mark is the emblem crop, not the 1024px logo ({w}px)"
        );
    }

    #[test]
    fn timeout_contract_matches_freedesktop_semantics() {
        assert_eq!(normalized_timeout(-1), 6000);
        assert_eq!(normalized_timeout(0), 0);
        assert_eq!(normalized_timeout(10), 1000);
        assert_eq!(normalized_timeout(2500), 2500);
        assert_eq!(normalized_timeout(120_000), 60_000);
    }

    #[test]
    fn notifications_start_just_below_the_work_area_top() {
        let area = Area {
            x: 0,
            y: 26,
            width: 1280,
            height: 774,
        };
        assert_eq!(notification_top_y(0, area, 116), 34);
        assert_eq!(notification_top_y(1, area, 116), 158);
        let short = Area {
            height: 154,
            ..area
        };
        assert_eq!(notification_top_y(3, short, 116), 56);
    }
}
