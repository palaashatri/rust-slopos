//! X11 window host built directly on the X protocol (x11rb).
//!
//! One window per [`run`] call. Events are read from the X connection and a
//! wake pipe with `poll(2)`, so an idle app costs no CPU: there is no polling
//! interval. Frames are software-rendered and uploaded with `PutImage`.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::properties::WmSizeHints;
use x11rb::protocol::xproto::{
    AtomEnum, Blanking, ClientMessageEvent, ConfigureWindowAux, ConnectionExt, CreateGCAux,
    CreateWindowAux, EventMask, Exposures, GetModifierMappingReply, ImageFormat, ImageOrder,
    PropMode, SelectionNotifyEvent, SelectionRequestEvent, WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event as XEvent;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::appearance_watch;
use super::global_menu::Message as MenuMessage;
use super::input::{InputMethod, Update as InputUpdate};
use super::keys::{grab_masks, key_for, keycodes_for, keysym_for, modifier_mask, modifiers};
#[cfg(feature = "gpu")]
use super::paint_path::{GpuPaint, RECORD_COMMAND_LIMIT};
use super::present::{DeviceRect, Frame, Presenter};
use super::xdnd::Dnd;
use super::{
    place_popup, scale_from_environment, App, Control, Edge, PopupRequest, WindowKind,
    WindowOptions,
};
use crate::event::{AccessibilityRequest, Event, PointerButton};
use crate::render::RasterSurface;
#[cfg(feature = "gpu")]
use crate::render::{
    gpu::WgpuExecutor,
    list::{DrawExecutor, DrawList},
};
use crate::theme;

/// The host's own timer for waiting on another program's drag-and-drop
/// answer. Apps cannot start it: their timer ids are theirs, and this is
/// intercepted before they see one.
const DND_TIMER: u64 = u64::MAX;
const DND_WAIT: Duration = Duration::from_secs(2);

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        UTF8_STRING,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_DESKTOP,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_NOTIFICATION,
        _NET_WM_STRUT,
        _NET_WM_STRUT_PARTIAL,
        CLIPBOARD,
        TARGETS,
        SLOPOS_PASTE,
        _GTK_UNIQUE_BUS_NAME,
        _GTK_MENUBAR_OBJECT_PATH,
        _GTK_APPLICATION_OBJECT_PATH,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("cannot connect to the X server: {0}")]
    Connect(#[from] x11rb::errors::ConnectError),
    #[error("X11 connection failed: {0}")]
    Connection(#[from] x11rb::errors::ConnectionError),
    #[error("X11 request failed: {0}")]
    Reply(#[from] x11rb::errors::ReplyError),
    #[error("X11 resource allocation failed: {0}")]
    Id(#[from] x11rb::errors::ReplyOrIdError),
    #[error("the X server has no 32-bit TrueColor pixmap format for depth {0}")]
    UnsupportedVisual(u8),
    #[error(transparent)]
    Render(#[from] crate::render::RenderError),
    #[error("frame pixels do not match the frame size, or the frame is too large for X requests")]
    BadFrame,
    #[cfg(feature = "gpu")]
    #[error("GPU frame: {0}")]
    Gpu(String),
    #[error("the screen cannot be locked: the X server refused the keyboard or pointer grab")]
    Grab,
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// Wakes the event loop from another thread; the app receives [`Event::Wake`].
#[derive(Clone)]
pub struct Proxy {
    write: Arc<OwnedFd>,
}

impl Proxy {
    pub fn wake(&self) {
        // A full pipe already guarantees a pending wakeup.
        // SAFETY: writing one byte from a valid buffer to an owned fd.
        unsafe {
            libc::write(self.write.as_raw_fd(), [1u8].as_ptr().cast(), 1);
        }
    }
}

struct WakePipe {
    read: OwnedFd,
    proxy: Proxy,
}

impl WakePipe {
    fn new() -> std::io::Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: pipe2 fills two valid descriptors on success.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the descriptors were just created and are owned here.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        Ok(Self {
            read,
            proxy: Proxy {
                write: Arc::new(write),
            },
        })
    }

    /// Drain pending wake bytes. Returns whether the pipe had been signalled.
    fn drain(&self) -> bool {
        let mut buffer = [0u8; 64];
        let mut signalled = false;
        // SAFETY: reading into a local buffer from an owned non-blocking fd.
        while unsafe {
            libc::read(
                self.read.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        } > 0
        {
            signalled = true;
        }
        signalled
    }
}

/// A wake proxy whose pipe nobody reads (tests of code that wakes an app).
#[cfg(test)]
pub(crate) fn test_proxy() -> Proxy {
    let pipe = WakePipe::new().expect("pipe");
    let proxy = pipe.proxy.clone();
    std::mem::forget(pipe.read);
    proxy
}

/// Messages from the AccessKit adapter thread.
#[cfg_attr(not(feature = "atspi"), allow(dead_code))]
enum A11yMessage {
    Activated,
    Request(AccessibilityRequest),
}

/// Run `app` in a new window until it quits. `on_proxy` receives a [`Proxy`]
/// before the loop starts, for threads that need to wake the app. The app
/// gets one [`Event::Wake`] as soon as the loop starts, so work that finished
/// before the proxy existed is still noticed.
pub fn run<A: App>(
    options: WindowOptions,
    mut app: A,
    on_proxy: impl FnOnce(Proxy),
) -> Result<(), PlatformError> {
    let (conn, screen_number) = x11rb::connect(None)?;
    let screen = conn.setup().roots[screen_number].clone();
    let atoms = Atoms::new(&conn)?.reply()?;
    let scale = options.scale.unwrap_or_else(scale_from_environment);
    let factor = scale.factor();

    let format = conn
        .setup()
        .pixmap_formats
        .iter()
        .find(|format| format.depth == screen.root_depth)
        .copied();
    if format.map(|format| format.bits_per_pixel) != Some(32) {
        return Err(PlatformError::UnsupportedVisual(screen.root_depth));
    }
    let lsb_first = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;

    let device_width = (options.width * factor).max(1);
    let device_height = (options.height * factor).max(1);
    let (device_x, device_y) = options
        .position
        .map(|(x, y)| (x * factor as i32, y * factor as i32))
        .unwrap_or((0, 0));

    let window = conn.generate_id()?;
    let lock_visibility_mask = if matches!(options.kind, WindowKind::Lock) {
        EventMask::VISIBILITY_CHANGE
    } else {
        EventMask::NO_EVENT
    };
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        device_x as i16,
        device_y as i16,
        device_width as u16,
        device_height as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(screen.white_pixel)
            .override_redirect(u32::from(matches!(options.kind, WindowKind::Lock)))
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::STRUCTURE_NOTIFY
                    // The lock window learns when anything covers it (a toast
                    // or popup mapped later) and raises itself again.
                    | lock_visibility_mask
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW
                    | EventMask::FOCUS_CHANGE,
            ),
    )?;

    set_title(&conn, window, &atoms, &options.title)?;
    let class = format!("{0}\0{0}\0", options.app_id);
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        class.as_bytes(),
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        atoms.WM_PROTOCOLS,
        AtomEnum::ATOM,
        &[atoms.WM_DELETE_WINDOW],
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        atoms._NET_WM_PID,
        AtomEnum::CARDINAL,
        &[std::process::id()],
    )?;
    let window_type = match options.kind {
        WindowKind::Normal => atoms._NET_WM_WINDOW_TYPE_NORMAL,
        WindowKind::Dock { .. } => atoms._NET_WM_WINDOW_TYPE_DOCK,
        WindowKind::Desktop => atoms._NET_WM_WINDOW_TYPE_DESKTOP,
        WindowKind::Lock => atoms._NET_WM_WINDOW_TYPE_NORMAL,
    };
    conn.change_property32(
        PropMode::REPLACE,
        window,
        atoms._NET_WM_WINDOW_TYPE,
        AtomEnum::ATOM,
        &[window_type],
    )?;
    if let Some(desktop) = initial_desktop(options.kind) {
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms._NET_WM_DESKTOP,
            AtomEnum::CARDINAL,
            &[desktop],
        )?;
    }
    if let WindowKind::Dock { edge, strut } = options.kind {
        set_strut(
            &conn,
            window,
            &atoms,
            edge,
            strut * factor,
            device_x,
            device_width,
        )?;
    }
    let position = options.position.map(|_| (device_x, device_y));
    let hints = size_hints(options.resizable, device_width, device_height, position);
    set_size_hints(&conn, window, hints)?;

    let gc = conn.generate_id()?;
    conn.create_gc(gc, window, &CreateGCAux::new())?;

    // The wake pipe exists before the window maps so the global-menu export
    // can be advertised on the window before the shell first sees it.
    let wake = WakePipe::new()?;
    let (menu_sender, menu_messages) = mpsc::channel();
    let menus = GlobalMenu::start(
        &conn,
        window,
        &atoms,
        &options.app_id,
        &app,
        menu_sender,
        wake.proxy.clone(),
    )?;

    let min_keycode = conn.setup().min_keycode;
    let max_keycode = conn.setup().max_keycode;
    let mut keymap = Keymap::read(&conn, min_keycode, max_keycode)?;
    grab_global_keys(
        &conn,
        screen.root,
        &keymap,
        min_keycode,
        &options.global_keys,
    )?;

    if options.kind == WindowKind::Lock {
        // A compositor makes the server report a covered window as unobscured,
        // so visibility alone is not enough. Any other window that appears or
        // is restacked at the root is also a reason to come back on top. The
        // root's own change of size says the screen has grown or shrunk.
        conn.change_window_attributes(
            screen.root,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(
                conn.get_window_attributes(screen.root)?
                    .reply()?
                    .your_event_mask
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::SUBSTRUCTURE_NOTIFY,
            ),
        )?;
    }

    conn.map_window(window)?;
    if let Some((x, y)) = options.position {
        conn.configure_window(
            window,
            &ConfigureWindowAux::new()
                .x(x * factor as i32)
                .y(y * factor as i32),
        )?;
    }
    if options.kind == WindowKind::Lock {
        // Requests are handled in order, so the grabs see the mapped window.
        grab_for_lock(&conn, window)?;
        // Anything mapped before the root events were selected is below now,
        // and a change of screen size before then is made up for.
        let now = conn.get_geometry(screen.root)?.reply()?;
        cover_screen(&conn, window, now.width, now.height)?;
        // A round trip: the server has handled the grabs and the raise before
        // the caller is told the lock is up.
        conn.sync()?;
    }
    conn.flush()?;

    on_proxy(wake.proxy.clone());
    // A thread started before this point had no proxy to wake the window
    // with, and its result would sit unseen until some other event arrived
    // (a failed read finishes at once, and its status never showed). One
    // wake now makes the app look at anything that completed earlier. Apps
    // already treat a wake as "check for finished work", so an extra one is
    // harmless.
    wake.proxy.wake();
    let (a11y_sender, a11y_messages) = mpsc::channel();
    let mut accessibility = Accessibility::new(a11y_sender, wake.proxy.clone());

    let mut logical = (options.width, options.height);
    // The window's size in device pixels, to tell a real leave from a crossing
    // that a moving or growing window reports while the pointer is still in it.
    let mut device_size = (device_width as i32, device_height as i32);
    let mut surface = RasterSurface::new(logical.0, logical.1, scale)?;
    let mut needs_paint = true;
    let mut timers: Vec<(Instant, u64)> = Vec::new();
    let mut clicks = ClickTracker::default();
    // Drag and drop with other programs' windows (XDND).
    let mut dnd = Dnd::new(&conn, window, screen.root, options.accept_file_drops)?;
    let mut drag_release_at = (0, 0);
    // Text this window offers on CLIPBOARD while it owns the selection.
    let mut clipboard: Option<String> = None;
    let max_request = conn.maximum_request_bytes();
    // Scratch for the X byte layout of an uploaded region.
    let mut frame = Vec::new();
    // What the server holds for the main window; only changed rows are sent.
    let mut presenter = Presenter::new();
    // SLOPOS_GPU=1 paints the main window through the GPU; the CPU otherwise.
    #[cfg(feature = "gpu")]
    let mut gpu = GpuPaint::from_environment();
    let mut popups: Vec<Popup> = Vec::new();
    // A dock's reserved strip can change while it runs (auto-hide): the
    // edge is fixed, the strip size and the window's span are tracked.
    let (dock_edge, mut dock_strut) = match options.kind {
        WindowKind::Dock { edge, strut } => (Some(edge), strut),
        _ => (None, 0),
    };
    let mut dock_span = (device_x, device_width);

    let mut control = Control {
        scale: Some(scale),
        ..Control::default()
    };
    // The saved appearance is followed while the window is open, so a change
    // made elsewhere repaints it with the new theme. Without inotify the
    // window keeps the theme it started with.
    let mut appearance = match appearance_watch::config_home()
        .ok_or_else(|| std::io::Error::other("no configuration home"))
        .and_then(appearance_watch::AppearanceWatch::new)
    {
        Ok(watch) => Some(watch),
        Err(error) => {
            log::warn!("the appearance is not followed live: {error}");
            None
        }
    };
    // The input method is looked up once; its status reaches the app below.
    let input_proxy = wake.proxy.clone();
    let mut ime = InputMethod::start(move || input_proxy.wake());
    if menus.shell_present() {
        app.event(&Event::GlobalMenu(true), &mut control);
    }
    app.event(
        &Event::Resized {
            width: logical.0,
            height: logical.1,
        },
        &mut control,
    );
    deliver_input(&mut app, ime.drain(), &mut control);

    loop {
        // Apply what the app asked for during the last batch of events.
        if control.quit {
            break;
        }
        // A dropped composition is ended before focus changes, so the daemon
        // does not keep a preedit for a field that no longer has it.
        if std::mem::take(&mut control.input_reset) {
            ime.reset();
        }
        if let Some(wanted) = control.text_input.take() {
            ime.set_text_input(wanted);
        }
        if let Some(rect) = control.input_cursor.take() {
            // The input method wants root-window device pixels. The location is
            // kept even while no text is composing, so focus can send it later.
            if ime.is_active() {
                let origin = conn
                    .translate_coordinates(
                        window,
                        screen.root,
                        (rect.x * factor as i32) as i16,
                        (rect.y * factor as i32) as i16,
                    )?
                    .reply()?;
                ime.set_cursor_location(
                    i32::from(origin.dst_x),
                    i32::from(origin.dst_y),
                    (rect.width * factor) as i32,
                    (rect.height * factor) as i32,
                );
            }
        }
        if let Some(title) = control.title.take() {
            set_title(&conn, window, &atoms, &title)?;
        }
        if let Some(rect) = control.geometry.take() {
            let rect: crate::foundation::geometry::Rect = rect;
            // The WM clamps to the old fixed size unless the hints move too.
            let hints = size_hints(
                options.resizable,
                rect.width * factor,
                rect.height * factor,
                Some((rect.x * factor as i32, rect.y * factor as i32)),
            );
            set_size_hints(&conn, window, hints)?;
            conn.configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(rect.x * factor as i32)
                    .y(rect.y * factor as i32)
                    .width(rect.width * factor)
                    .height(rect.height * factor),
            )?;
            // Crossings that this move causes arrive after it; they must see the new size.
            // The strut waits for the window manager's ConfigureNotify, which
            // reports where the window was actually placed.
            device_size = ((rect.width * factor) as i32, (rect.height * factor) as i32);
        }
        if let Some(strut) = control.strut.take() {
            if let Some(edge) = dock_edge {
                dock_strut = strut;
                set_strut(
                    &conn,
                    window,
                    &atoms,
                    edge,
                    dock_strut * factor,
                    dock_span.0,
                    dock_span.1,
                )?;
            }
        }
        let now = Instant::now();
        timers.extend(
            control
                .timers
                .drain(..)
                .map(|(delay, id)| (now + delay, id)),
        );
        if control.redraw {
            needs_paint = true;
            for popup in &mut popups {
                popup.needs_paint = true;
            }
        }
        for request in std::mem::take(&mut control.popups) {
            apply_popup(&conn, &screen, window, &atoms, scale, &mut popups, request)?;
        }
        if control.accessibility_changed {
            accessibility.update(&app, &options.title, factor);
            // Menu state follows the same changes as the accessibility tree.
            menus.update(&app);
        }
        control.redraw = false;
        control.accessibility_changed = false;
        if let Some((paths, action)) = control.file_drag.take() {
            dnd.start(&conn, &paths, action)?;
        }
        if let Some(text) = control.clipboard.take() {
            conn.set_selection_owner(window, atoms.CLIPBOARD, x11rb::CURRENT_TIME)?;
            clipboard = Some(text);
        }
        if std::mem::take(&mut control.paste) {
            match &clipboard {
                // We own the selection: no round trip through the server.
                Some(text) => {
                    let text = text.clone();
                    app.event(&Event::Paste(text), &mut control);
                    continue;
                }
                None => {
                    conn.convert_selection(
                        window,
                        atoms.CLIPBOARD,
                        atoms.UTF8_STRING,
                        atoms.SLOPOS_PASTE,
                        x11rb::CURRENT_TIME,
                    )?;
                }
            }
        }

        if needs_paint {
            needs_paint = false;
            let upload = Upload {
                conn: &conn,
                drawable: window,
                gc,
                depth: screen.root_depth,
                lsb_first,
                max_request,
            };
            #[cfg(feature = "gpu")]
            let on_gpu = present_gpu_frame(
                &mut app,
                &upload,
                &mut presenter,
                &mut gpu,
                &mut surface,
                &mut frame,
            )?;
            #[cfg(not(feature = "gpu"))]
            let on_gpu = false;
            if !on_gpu {
                app.paint(&surface);
                present_surface(&upload, &mut presenter, &surface, &mut frame)?;
            }
        }
        for popup in &mut popups {
            if std::mem::take(&mut popup.needs_paint) {
                app.paint_popup(popup.id, &popup.surface);
                let upload = Upload {
                    conn: &conn,
                    drawable: popup.window,
                    gc,
                    depth: screen.root_depth,
                    lsb_first,
                    max_request,
                };
                present_surface(&upload, &mut popup.presenter, &popup.surface, &mut frame)?;
            }
        }
        conn.flush()?;

        // Handle everything already queued before blocking.
        let mut handled = false;
        while let Some(event) = conn.poll_for_event()? {
            handled = true;
            if let XEvent::MappingNotify(_) = event {
                // Layout switches and tools like xdotool remap keycodes at
                // run time; stale keysyms would drop or garble typed text.
                keymap = Keymap::read(&conn, min_keycode, max_keycode)?;
                conn.ungrab_key(
                    x11rb::protocol::xproto::Grab::ANY,
                    screen.root,
                    x11rb::protocol::xproto::ModMask::ANY,
                )?;
                grab_global_keys(
                    &conn,
                    screen.root,
                    &keymap,
                    min_keycode,
                    &options.global_keys,
                )?;
                continue;
            }
            // Global shortcuts arrive on the root window we grabbed them on.
            if let XEvent::KeyPress(press) = &event {
                if press.event == screen.root {
                    let row_start =
                        usize::from(press.detail.saturating_sub(min_keycode)) * keymap.per_keycode;
                    let row = keymap
                        .keysyms
                        .get(row_start..row_start + keymap.per_keycode)
                        .unwrap_or(&[]);
                    let state = u16::from(press.state);
                    let pressed = modifiers(state);
                    if let Some((keysym, _)) = options
                        .global_keys
                        .iter()
                        .find(|(keysym, wanted)| *wanted == pressed && row.contains(keysym))
                    {
                        app.event(
                            &Event::GlobalKey {
                                keysym: *keysym,
                                modifiers: pressed,
                            },
                            &mut control,
                        );
                    }
                    continue;
                }
            }
            let state = match &event {
                XEvent::ButtonPress(e) => Some(u16::from(e.state)),
                XEvent::ButtonRelease(e) => Some(u16::from(e.state)),
                XEvent::MotionNotify(e) => Some(u16::from(e.state)),
                XEvent::KeyPress(e) => Some(u16::from(e.state)),
                _ => None,
            };
            if let Some(state) = state {
                control.modifiers = modifiers(state);
            }
            control.press_time = match &event {
                XEvent::ButtonPress(press) => Some(press.time),
                _ => None,
            };
            let primary_press = match &event {
                XEvent::ButtonPress(press) if press.detail == 1 => Some((
                    press.time,
                    i32::from(press.event_x) / factor as i32,
                    i32::from(press.event_y) / factor as i32,
                )),
                _ => None,
            };
            if let XEvent::LeaveNotify(leave) = &event {
                // A leave inside the window is only a crossing caused by a move
                // or resize when the pointer is still over the window; another
                // window covering it is a real leave.
                if leave.event == window
                    && crossing_is_inside(device_size, leave.event_x, leave.event_y)
                    && pointer_over(&conn, screen.root, window)?
                {
                    continue;
                }
            }
            // A file drag out of this window follows the pointer and decides, at
            // the release, whether another window took the drop. The release
            // reaches the app only when nobody did, after the verdict.
            if dnd.dragging() {
                match &event {
                    XEvent::MotionNotify(motion) if motion.event == window => {
                        dnd.motion(&conn, motion.root_x, motion.root_y, motion.time)?;
                    }
                    XEvent::ButtonRelease(release)
                        if release.event == window && release.detail == 1 =>
                    {
                        drag_release_at = (
                            i32::from(release.event_x) / factor as i32,
                            i32::from(release.event_y) / factor as i32,
                        );
                        match dnd.release(&conn, release.time)? {
                            Some(delivered) => {
                                app.event(&Event::FileDragFinished { delivered }, &mut control);
                                if delivered {
                                    timers.retain(|(_, id)| *id != DND_TIMER);
                                    timers.push((Instant::now() + DND_WAIT, DND_TIMER));
                                    continue;
                                }
                            }
                            None => {
                                timers.retain(|(_, id)| *id != DND_TIMER);
                                timers.push((Instant::now() + DND_WAIT, DND_TIMER));
                                continue;
                            }
                        }
                    }
                    _ => {}
                }
            }
            let translated = translate(
                &event,
                factor,
                &keymap.keysyms,
                keymap.per_keycode,
                min_keycode,
                keymap.num_lock,
                &atoms,
            );
            // Popup windows get their exposes and input; nothing else.
            if let Some(popup) = event_window(&event)
                .and_then(|target| popups.iter_mut().find(|popup| popup.window == target))
            {
                match (&event, translated) {
                    (XEvent::Expose(expose), _) if expose.count == 0 => {
                        // The server may have dropped the popup's pixels.
                        popup.presenter.invalidate();
                        popup.needs_paint = true;
                    }
                    (
                        XEvent::ButtonPress(_)
                        | XEvent::ButtonRelease(_)
                        | XEvent::MotionNotify(_)
                        | XEvent::KeyPress(_)
                        | XEvent::LeaveNotify(_),
                        Some(input),
                    ) => {
                        let id = popup.id;
                        app.event(
                            &Event::Popup {
                                id,
                                event: Box::new(input),
                            },
                            &mut control,
                        );
                    }
                    _ => {}
                }
                continue;
            }
            match event {
                XEvent::VisibilityNotify(visibility)
                    if visibility.window == window
                        && lock_must_rise(
                            options.kind,
                            visibility.state != x11rb::protocol::xproto::Visibility::UNOBSCURED,
                        ) =>
                {
                    conn.configure_window(
                        window,
                        &ConfigureWindowAux::new()
                            .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
                    )?;
                    conn.flush()?;
                }
                XEvent::MapNotify(map)
                    if map.window != window && lock_must_rise_for_sibling(options.kind, true) =>
                {
                    conn.configure_window(
                        window,
                        &ConfigureWindowAux::new()
                            .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
                    )?;
                    conn.flush()?;
                    continue;
                }
                // The screen changed size: a display was plugged in or out,
                // or its mode changed.
                XEvent::ConfigureNotify(configure)
                    if options.kind == WindowKind::Lock && configure.window == screen.root =>
                {
                    cover_screen(&conn, window, configure.width, configure.height)?;
                    conn.flush()?;
                    continue;
                }
                XEvent::ConfigureNotify(configure)
                    if configure.window != window
                        && configure.event == screen.root
                        && lock_must_rise_for_sibling(options.kind, true) =>
                {
                    conn.configure_window(
                        window,
                        &ConfigureWindowAux::new()
                            .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
                    )?;
                    conn.flush()?;
                    // A sibling's restack is not this window's resize.
                    continue;
                }
                XEvent::Expose(expose) if expose.count == 0 && expose.window == window => {
                    // The server may have dropped the window's pixels: resend all of them.
                    presenter.invalidate();
                    needs_paint = true
                }
                XEvent::ConfigureNotify(configure) if configure.window == window => {
                    device_size = (i32::from(configure.width), i32::from(configure.height));
                    if let Some(edge) = dock_edge {
                        // The strut is the window's root-relative span as the window
                        // manager placed it. A reparented window reports its position
                        // relative to its frame, so the origin is asked for on the root.
                        let origin = conn
                            .translate_coordinates(window, screen.root, 0, 0)?
                            .reply()?;
                        dock_span = (i32::from(origin.dst_x), u32::from(configure.width));
                        set_strut(
                            &conn,
                            window,
                            &atoms,
                            edge,
                            dock_strut * factor,
                            dock_span.0,
                            dock_span.1,
                        )?;
                    }
                    let size = (
                        (u32::from(configure.width) / factor).max(1),
                        (u32::from(configure.height) / factor).max(1),
                    );
                    if size != logical {
                        logical = size;
                        surface = RasterSurface::new(size.0, size.1, scale)?;
                        presenter.invalidate();
                        needs_paint = true;
                    }
                    accessibility.set_bounds(&conn, window, screen.root);
                }
                XEvent::SelectionRequest(request) => {
                    if !dnd.selection_request(&conn, &request)? {
                        answer_selection(&conn, &atoms, &request, clipboard.as_deref())?;
                    }
                }
                XEvent::ClientMessage(message)
                    if message.window == window && dnd.handles(message.type_) =>
                {
                    if let Some(event) = dnd.client_message(&conn, &message, factor)? {
                        let refused = event == Event::FileDragFinished { delivered: false };
                        app.event(&event, &mut control);
                        if refused {
                            // The release was held back until the verdict.
                            app.event(&released_at(drag_release_at), &mut control);
                        }
                    }
                    if dnd.awaiting_finish() {
                        // The drop was sent; the target gets a bound to finish.
                        timers.retain(|(_, id)| *id != DND_TIMER);
                        timers.push((Instant::now() + DND_WAIT, DND_TIMER));
                    }
                }
                XEvent::SelectionNotify(notify) if dnd.is_drop_notify(&notify) => {
                    if let Some(event) = dnd.drop_data(&conn, &notify, factor)? {
                        app.event(&event, &mut control);
                    }
                }
                XEvent::SelectionClear(clear) if clear.selection == atoms.CLIPBOARD => {
                    clipboard = None;
                }
                XEvent::SelectionNotify(notify)
                    if notify.requestor == window && notify.property == atoms.SLOPOS_PASTE =>
                {
                    let reply = conn
                        .get_property(
                            true,
                            window,
                            atoms.SLOPOS_PASTE,
                            AtomEnum::ANY,
                            0,
                            (super::MAX_CLIPBOARD_BYTES / 4) as u32,
                        )?
                        .reply()?;
                    if reply.format == 8 && !reply.value.is_empty() {
                        let text = String::from_utf8_lossy(&reply.value).into_owned();
                        app.event(&Event::Paste(text), &mut control);
                    }
                }
                XEvent::MapNotify(map) if map.window == window => {
                    app.event(&Event::Visibility(true), &mut control);
                }
                XEvent::UnmapNotify(unmap) if unmap.window == window => {
                    app.event(&Event::Visibility(false), &mut control);
                }
                XEvent::FocusIn(_) => {
                    accessibility.focus(true);
                    ime.set_window_focus(true);
                }
                XEvent::FocusOut(_) => {
                    accessibility.focus(false);
                    ime.set_window_focus(false);
                }
                // Destroyed from outside (xkill, a crashed WM's cleanup): there
                // is nothing left to show, so give the app its close and stop.
                XEvent::DestroyNotify(destroy) if destroy.window == window => {
                    app.event(&Event::CloseRequested, &mut control);
                    return Ok(());
                }
                _ => {}
            }
            // A key the input method consumes never reaches the application;
            // its text arrives as InputMethod events instead.
            if let XEvent::KeyPress(press) = &event {
                if press.event == window && ime.wants_keys() {
                    let index =
                        usize::from(press.detail.saturating_sub(min_keycode)) * keymap.per_keycode;
                    let row = keymap
                        .keysyms
                        .get(index..index + keymap.per_keycode)
                        .unwrap_or(&[]);
                    let state = u16::from(press.state);
                    let keysym = keysym_for(row, state, keymap.num_lock);
                    let keycode = u32::from(press.detail.saturating_sub(8));
                    if ime.process_key(keysym, keycode, u32::from(state)) {
                        continue;
                    }
                }
            }
            if let Some(event) = translated {
                app.event(&event, &mut control);
                if let Some((time, x, y)) = primary_press {
                    if clicks.press(time, x, y) {
                        app.event(&Event::DoubleClicked { x, y }, &mut control);
                    }
                }
            }
        }
        if handled {
            continue;
        }

        let timeout = timers
            .iter()
            .map(|(deadline, _)| deadline.saturating_duration_since(Instant::now()))
            .min();
        let (signalled, appearance_queued) = wait(
            conn.stream().as_raw_fd(),
            wake.read.as_raw_fd(),
            appearance.as_ref().map(|watch| watch.fd()),
            timeout,
        )?;

        let now = Instant::now();
        let (due, pending): (Vec<_>, Vec<_>) =
            timers.drain(..).partition(|(deadline, _)| *deadline <= now);
        timers = pending;
        for (_, id) in due {
            if id == DND_TIMER {
                // The target never answered: cancel a waiting release, or
                // stop waiting for a finished drop.
                let waiting = dnd.release_pending();
                dnd.abandon(&conn)?;
                if waiting {
                    app.event(&Event::FileDragFinished { delivered: false }, &mut control);
                    app.event(&released_at(drag_release_at), &mut control);
                }
                continue;
            }
            app.event(&Event::Timer(id), &mut control);
        }
        let drained = wake.drain();
        if let (true, Some(watch)) = (appearance_queued, appearance.as_mut()) {
            match watch.read_changes() {
                Ok(Some(text)) => {
                    if theme::reload_appearance(text.as_deref()) {
                        // A Modern style changes metrics apps lay out with
                        // (the menu bar height), so ask for the layout again
                        // at the current size, as a resize would.
                        app.event(
                            &Event::Resized {
                                width: logical.0,
                                height: logical.1,
                            },
                            &mut control,
                        );
                        control.request_redraw();
                    }
                }
                Ok(None) => {}
                Err(error) => log::warn!("could not read the appearance change: {error}"),
            }
        }
        deliver_input(&mut app, ime.drain(), &mut control);
        for message in menu_messages.try_iter() {
            let event = match message {
                MenuMessage::Activate { menu, item } => Event::MenuChosen { menu, item },
                MenuMessage::ShellPresent(present) => Event::GlobalMenu(present),
            };
            app.event(&event, &mut control);
            control.accessibility_changed = true;
        }
        for message in a11y_messages.try_iter() {
            match message {
                A11yMessage::Activated => accessibility.update(&app, &options.title, factor),
                A11yMessage::Request(request) => {
                    app.event(&Event::Accessibility(request), &mut control)
                }
            }
        }
        // The wake depends only on the pipe, so an accessibility message handled
        // in the same turn cannot hide output that an app still has to read.
        if signalled || drained {
            app.event(&Event::Wake, &mut control);
        }
    }

    for popup in popups.drain(..) {
        conn.destroy_window(popup.window)?;
    }
    conn.destroy_window(window)?;
    conn.flush()?;
    Ok(())
}

/// Hand the input method's updates to the app as events.
fn deliver_input<A: App>(app: &mut A, updates: Vec<InputUpdate>, control: &mut Control) {
    for update in updates {
        let event = match update {
            InputUpdate::Input(event) => Event::InputMethod(event),
            InputUpdate::Status(status) => Event::InputMethodStatus(status),
        };
        app.event(&event, control);
    }
}

/// Take the pointer and keyboard for the screen lock. Another client may hold
/// a grab for a moment (a menu closing), so a refused grab is retried a few
/// times; if it stays refused, the window must not pretend to lock the screen.
fn grab_for_lock(conn: &RustConnection, window: u32) -> Result<(), PlatformError> {
    use x11rb::protocol::xproto::{GrabMode, GrabStatus};
    const ATTEMPTS: u32 = 10;
    for attempt in 0..ATTEMPTS {
        let pointer = conn
            .grab_pointer(
                true,
                window,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )?
            .reply()?;
        let keyboard = conn
            .grab_keyboard(
                true,
                window,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .reply()?;
        if pointer.status == GrabStatus::SUCCESS && keyboard.status == GrabStatus::SUCCESS {
            return Ok(());
        }
        if keyboard.status == GrabStatus::SUCCESS {
            conn.ungrab_keyboard(x11rb::CURRENT_TIME)?;
        }
        if pointer.status == GrabStatus::SUCCESS {
            conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
        }
        conn.flush()?;
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    Err(PlatformError::Grab)
}

/// Grab each global shortcut on the root window under every lock state.
fn grab_global_keys(
    conn: &RustConnection,
    root: u32,
    keymap: &Keymap,
    min_keycode: u8,
    keys: &[(u32, crate::event::Modifiers)],
) -> Result<(), PlatformError> {
    for (keysym, wanted) in keys {
        let base = modifier_mask(*wanted);
        for keycode in keycodes_for(*keysym, &keymap.keysyms, keymap.per_keycode, min_keycode) {
            for mask in grab_masks(base, keymap.num_lock) {
                let grabbed = conn
                    .grab_key(
                        true,
                        root,
                        x11rb::protocol::xproto::ModMask::from(mask),
                        keycode,
                        x11rb::protocol::xproto::GrabMode::ASYNC,
                        x11rb::protocol::xproto::GrabMode::ASYNC,
                    )?
                    .check();
                if let Err(error) = grabbed {
                    log::warn!("global shortcut {keysym:#x} (mask {base:#x}) is taken: {error}");
                }
            }
        }
    }
    Ok(())
}

/// A popup window (menu, popover or toast) owned by the app window.
struct Popup {
    id: u64,
    window: u32,
    grab: bool,
    surface: RasterSurface,
    presenter: Presenter,
    needs_paint: bool,
}

/// A lock window that something has covered must come back on top. This is
/// reactive: the cover can be there until the visibility event arrives and the
/// raise is processed, so it shortens the time the lock is hidden, it does not
/// make a notification or popup mapped after it impossible.
/// The EWMH value that puts a window on every desktop.
const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;

/// The desktop a new window asks for. A Dock window (the top bar, the Dock)
/// belongs on every desktop: without this Openbox puts it on desktop 1 only
/// and it disappears when the user switches desktops.
fn initial_desktop(kind: WindowKind) -> Option<u32> {
    matches!(kind, WindowKind::Dock { .. }).then_some(ALL_DESKTOPS)
}

fn lock_must_rise(kind: WindowKind, obscured: bool) -> bool {
    kind == WindowKind::Lock && obscured
}

/// Another window mapped or restacked at the root: a lock window rises above
/// it, which keeps it on top where a compositor hides obscuration from the
/// visibility event.
fn lock_must_rise_for_sibling(kind: WindowKind, other_window: bool) -> bool {
    kind == WindowKind::Lock && other_window
}

/// Size a lock window to the whole screen and put it on top.
fn cover_screen(
    conn: &RustConnection,
    window: u32,
    width: u16,
    height: u16,
) -> Result<(), PlatformError> {
    conn.configure_window(
        window,
        &ConfigureWindowAux::new()
            .x(0)
            .y(0)
            .width(u32::from(width))
            .height(u32::from(height))
            .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
    )?;
    Ok(())
}

/// The window an input or expose event is addressed to.
fn event_window(event: &XEvent) -> Option<u32> {
    Some(match event {
        XEvent::Expose(e) => e.window,
        XEvent::ButtonPress(e) => e.event,
        XEvent::ButtonRelease(e) => e.event,
        XEvent::MotionNotify(e) => e.event,
        XEvent::KeyPress(e) => e.event,
        XEvent::LeaveNotify(e) => e.event,
        XEvent::ConfigureNotify(e) => e.window,
        _ => return None,
    })
}

/// Open, move or close a popup window as the app asked.
fn apply_popup(
    conn: &RustConnection,
    screen: &x11rb::protocol::xproto::Screen,
    parent: u32,
    atoms: &Atoms,
    scale: crate::foundation::geometry::Scale,
    popups: &mut Vec<Popup>,
    request: PopupRequest,
) -> Result<(), PlatformError> {
    let factor = scale.factor();
    match request {
        PopupRequest::Close { id } => {
            if let Some(index) = popups.iter().position(|popup| popup.id == id) {
                let popup = popups.remove(index);
                conn.destroy_window(popup.window)?;
                if popup.grab && !popups.iter().any(|other| other.grab) {
                    conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
                    conn.ungrab_keyboard(x11rb::CURRENT_TIME)?;
                }
            }
        }
        PopupRequest::Open { id, rect, grab } => {
            let origin = conn
                .translate_coordinates(parent, screen.root, 0, 0)?
                .reply()
                .map(|reply| (i32::from(reply.dst_x), i32::from(reply.dst_y)))
                .unwrap_or((0, 0));
            let screen_size = (
                u32::from(screen.width_in_pixels),
                u32::from(screen.height_in_pixels),
            );
            let placed = place_popup(origin, rect, factor, screen_size);
            let logical = (
                (placed.width / factor).max(1),
                (placed.height / factor).max(1),
            );
            if let Some(popup) = popups.iter_mut().find(|popup| popup.id == id) {
                conn.configure_window(
                    popup.window,
                    &ConfigureWindowAux::new()
                        .x(placed.x)
                        .y(placed.y)
                        .width(placed.width)
                        .height(placed.height)
                        .stack_mode(x11rb::protocol::xproto::StackMode::ABOVE),
                )?;
                if (
                    popup.surface.logical_width(),
                    popup.surface.logical_height(),
                ) != logical
                {
                    popup.surface = RasterSurface::new(logical.0, logical.1, scale)?;
                }
                // The window may have moved or been remapped: resend its pixels.
                popup.presenter.invalidate();
                popup.needs_paint = true;
                return Ok(());
            }
            let popup_window = conn.generate_id()?;
            conn.create_window(
                screen.root_depth,
                popup_window,
                screen.root,
                placed.x as i16,
                placed.y as i16,
                placed.width as u16,
                placed.height as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &CreateWindowAux::new()
                    .background_pixel(screen.white_pixel)
                    .override_redirect(1)
                    .save_under(1)
                    .event_mask(
                        EventMask::EXPOSURE
                            | EventMask::KEY_PRESS
                            | EventMask::BUTTON_PRESS
                            | EventMask::BUTTON_RELEASE
                            | EventMask::POINTER_MOTION
                            | EventMask::LEAVE_WINDOW,
                    ),
            )?;
            let kind = if grab {
                atoms._NET_WM_WINDOW_TYPE_POPUP_MENU
            } else {
                atoms._NET_WM_WINDOW_TYPE_NOTIFICATION
            };
            conn.change_property32(
                PropMode::REPLACE,
                popup_window,
                atoms._NET_WM_WINDOW_TYPE,
                AtomEnum::ATOM,
                &[kind],
            )?;
            conn.change_property32(
                PropMode::REPLACE,
                popup_window,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[parent],
            )?;
            conn.map_window(popup_window)?;
            if grab {
                // Owner events: presses on the app's own windows reach them
                // as usual; presses anywhere else come to the popup with
                // coordinates outside it, so a menu can dismiss itself.
                conn.grab_pointer(
                    true,
                    popup_window,
                    EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                    x11rb::protocol::xproto::GrabMode::ASYNC,
                    x11rb::protocol::xproto::GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )?;
                conn.grab_keyboard(
                    true,
                    popup_window,
                    x11rb::CURRENT_TIME,
                    x11rb::protocol::xproto::GrabMode::ASYNC,
                    x11rb::protocol::xproto::GrabMode::ASYNC,
                )?;
            }
            popups.push(Popup {
                id,
                window: popup_window,
                grab,
                surface: RasterSurface::new(logical.0, logical.1, scale)?,
                presenter: Presenter::new(),
                needs_paint: true,
            });
        }
    }
    Ok(())
}

/// The window's export to the desktop's global menu bar, when the app has
/// menus, the `global-menu` feature is on and a session bus is reachable.
struct GlobalMenu {
    #[cfg(feature = "global-menu")]
    exporter: Option<super::global_menu::Exporter>,
}

impl GlobalMenu {
    #[allow(unused_variables)]
    fn start<A: App>(
        conn: &RustConnection,
        window: u32,
        atoms: &Atoms,
        app_id: &str,
        app: &A,
        sender: Sender<MenuMessage>,
        proxy: Proxy,
    ) -> Result<Self, PlatformError> {
        #[cfg(feature = "global-menu")]
        {
            let exporter = app.menu_bar().and_then(|bar| {
                super::global_menu::Exporter::start(
                    app_id,
                    super::global_menu::Snapshot::of(bar),
                    sender,
                    proxy,
                )
            });
            if let Some(exporter) = &exporter {
                if let Some(name) = exporter.unique_name() {
                    for (atom, value) in [
                        (atoms._GTK_UNIQUE_BUS_NAME, name.as_str()),
                        (atoms._GTK_MENUBAR_OBJECT_PATH, exporter.menu_path()),
                        (atoms._GTK_APPLICATION_OBJECT_PATH, exporter.action_path()),
                    ] {
                        conn.change_property8(
                            PropMode::REPLACE,
                            window,
                            atom,
                            atoms.UTF8_STRING,
                            value.as_bytes(),
                        )?;
                    }
                }
            }
            Ok(Self { exporter })
        }
        #[cfg(not(feature = "global-menu"))]
        Ok(Self {})
    }

    fn shell_present(&self) -> bool {
        #[cfg(feature = "global-menu")]
        return self
            .exporter
            .as_ref()
            .is_some_and(|exporter| exporter.shell_present());
        #[cfg(not(feature = "global-menu"))]
        false
    }

    #[allow(unused_variables)]
    fn update<A: App>(&self, app: &A) {
        #[cfg(feature = "global-menu")]
        if let (Some(exporter), Some(bar)) = (&self.exporter, app.menu_bar()) {
            exporter.update(super::global_menu::Snapshot::of(bar));
        }
    }
}

/// Answer another client's request for our CLIPBOARD contents (ICCCM §2.2).
fn answer_selection(
    conn: &RustConnection,
    atoms: &Atoms,
    request: &SelectionRequestEvent,
    text: Option<&str>,
) -> Result<(), PlatformError> {
    // Obsolete clients send property None; ICCCM says use the target.
    let property = if request.property == x11rb::NONE {
        request.target
    } else {
        request.property
    };
    let answered = match text {
        Some(_) if request.selection != atoms.CLIPBOARD => false,
        Some(_) if request.target == atoms.TARGETS => {
            let targets = [
                atoms.TARGETS,
                atoms.UTF8_STRING,
                u32::from(AtomEnum::STRING),
            ];
            conn.change_property32(
                PropMode::REPLACE,
                request.requestor,
                property,
                AtomEnum::ATOM,
                &targets,
            )?;
            true
        }
        Some(text)
            if request.target == atoms.UTF8_STRING
                || request.target == u32::from(AtomEnum::STRING) =>
        {
            conn.change_property8(
                PropMode::REPLACE,
                request.requestor,
                property,
                request.target,
                text.as_bytes(),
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
    Ok(())
}

fn set_title(
    conn: &RustConnection,
    window: u32,
    atoms: &Atoms,
    title: &str,
) -> Result<(), PlatformError> {
    conn.change_property8(
        PropMode::REPLACE,
        window,
        atoms._NET_WM_NAME,
        atoms.UTF8_STRING,
        title.as_bytes(),
    )?;
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    )?;
    Ok(())
}

/// The `WM_NORMAL_HINTS` a window needs at this size. A resizable window gets
/// none, so the window manager may resize it freely. A fixed window pins its
/// minimum and maximum to its size, and its position when one is given.
fn size_hints(
    resizable: bool,
    width: u32,
    height: u32,
    position: Option<(i32, i32)>,
) -> Option<WmSizeHints> {
    if resizable {
        return None;
    }
    let mut hints = WmSizeHints::new();
    hints.min_size = Some((width as i32, height as i32));
    hints.max_size = Some((width as i32, height as i32));
    hints.position = position.map(|(x, y)| {
        (
            x11rb::properties::WmSizeHintsSpecification::ProgramSpecified,
            x,
            y,
        )
    });
    Some(hints)
}

/// Write `hints` as the window's `WM_NORMAL_HINTS`, or leave the property
/// alone when there are none.
fn set_size_hints(
    conn: &RustConnection,
    window: u32,
    hints: Option<WmSizeHints>,
) -> Result<(), PlatformError> {
    if let Some(hints) = hints {
        hints.set_normal_hints(conn, window)?;
    }
    Ok(())
}

/// Whether the pointer is over `window`, or over the frame the window manager
/// put around it. The top window under the pointer is the root's child; a
/// reparenting window manager (Openbox does this to the Dock) makes that the
/// frame, which is the window's parent. Another window covering `window` is
/// neither, so it is not over it.
fn pointer_over(conn: &RustConnection, root: u32, window: u32) -> Result<bool, PlatformError> {
    let top = conn.query_pointer(root)?.reply()?.child;
    if top == 0 {
        return Ok(false);
    }
    if top == window {
        return Ok(true);
    }
    Ok(conn.query_tree(window)?.reply()?.parent == top)
}

/// Whether a crossing's window-relative position is still inside the window.
fn crossing_is_inside(size: (i32, i32), x: i16, y: i16) -> bool {
    (0..size.0).contains(&i32::from(x)) && (0..size.1).contains(&i32::from(y))
}

fn set_strut(
    conn: &RustConnection,
    window: u32,
    atoms: &Atoms,
    edge: Edge,
    size: u32,
    x: i32,
    width: u32,
) -> Result<(), PlatformError> {
    let start = x.max(0) as u32;
    let end = start + width.saturating_sub(1);
    // left, right, top, bottom, then start/end pairs for each edge.
    let partial = match edge {
        Edge::Top => [0, 0, size, 0, 0, 0, 0, 0, start, end, 0, 0],
        Edge::Bottom => [0, 0, 0, size, 0, 0, 0, 0, 0, 0, start, end],
    };
    conn.change_property32(
        PropMode::REPLACE,
        window,
        atoms._NET_WM_STRUT_PARTIAL,
        AtomEnum::CARDINAL,
        &partial,
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        atoms._NET_WM_STRUT,
        AtomEnum::CARDINAL,
        &partial[..4],
    )?;
    Ok(())
}

/// The modifier bit the server maps the Num Lock key to. Usually Mod2
/// (`0x0010`), but the mapping is server-specific.
/// Double-click rule: a second primary press within 400 ms and 4 logical
/// pixels of the first. A third press starts a new pair.
#[derive(Debug, Default)]
struct ClickTracker {
    last: Option<(u32, i32, i32)>,
}

impl ClickTracker {
    const INTERVAL_MS: u32 = 400;
    const SLOP: i32 = 4;

    fn press(&mut self, time: u32, x: i32, y: i32) -> bool {
        let double = self.last.is_some_and(|(last, lx, ly)| {
            time.wrapping_sub(last) <= Self::INTERVAL_MS
                && (x - lx).abs() <= Self::SLOP
                && (y - ly).abs() <= Self::SLOP
        });
        self.last = if double { None } else { Some((time, x, y)) };
        double
    }
}

/// The server's keycode → keysym table and the Num Lock modifier bit.
struct Keymap {
    keysyms: Vec<u32>,
    per_keycode: usize,
    num_lock: u16,
}

impl Keymap {
    fn read(
        conn: &RustConnection,
        min_keycode: u8,
        max_keycode: u8,
    ) -> Result<Self, PlatformError> {
        let mapping = conn
            .get_keyboard_mapping(min_keycode, max_keycode - min_keycode + 1)?
            .reply()?;
        let per_keycode = usize::from(mapping.keysyms_per_keycode.max(1));
        let modifier_mapping = conn.get_modifier_mapping()?.reply()?;
        let num_lock = num_lock_mask(
            &mapping.keysyms,
            per_keycode,
            min_keycode,
            &modifier_mapping,
        );
        Ok(Self {
            keysyms: mapping.keysyms,
            per_keycode,
            num_lock,
        })
    }
}

fn num_lock_mask(
    keysyms: &[u32],
    per_keycode: usize,
    min_keycode: u8,
    mapping: &GetModifierMappingReply,
) -> u16 {
    const NUM_LOCK: u32 = 0xff7f;
    let Some(keycode) = keysyms
        .chunks(per_keycode)
        .position(|row| row.contains(&NUM_LOCK))
        .and_then(|index| u8::try_from(index).ok())
        .map(|index| index.saturating_add(min_keycode))
    else {
        return 0;
    };
    let per_modifier = usize::from(mapping.keycodes_per_modifier().max(1));
    mapping
        .keycodes
        .iter()
        .position(|mapped| *mapped == keycode)
        .map(|index| index / per_modifier)
        .filter(|modifier| *modifier < 8)
        .map_or(0, |modifier| 1u16 << modifier)
}

/// Block until the X connection, the wake pipe or the appearance watch is
/// readable, or `timeout`. Reports whether the wake pipe and whether the
/// appearance watch were readable.
fn wait(
    x_fd: RawFd,
    wake_fd: RawFd,
    appearance_fd: Option<RawFd>,
    timeout: Option<Duration>,
) -> std::io::Result<(bool, bool)> {
    let mut fds = [
        libc::pollfd {
            fd: x_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: appearance_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // A negative descriptor is ignored by poll(2), so a missing watch costs nothing.
    let count = if appearance_fd.is_some() { 3 } else { 2 };
    let timeout_ms = timeout
        .map(|duration| duration.as_millis().min(i32::MAX as u128) as i32)
        .unwrap_or(-1);
    // SAFETY: polling valid descriptors from a local array.
    let result = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, timeout_ms) };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok((
        fds[1].revents & libc::POLLIN != 0,
        fds[2].revents & libc::POLLIN != 0,
    ))
}

/// Where frames go for one drawable: its connection, graphics context and the
/// server's pixel layout. Every upload is a `PutImage` on this drawable.
struct Upload<'a> {
    conn: &'a RustConnection,
    drawable: u32,
    gc: u32,
    depth: u8,
    lsb_first: bool,
    max_request: usize,
}

/// Send the damaged part of a window's surface, if it changed since the server
/// last received it. Returns the rectangle sent, or `None` when no request was
/// needed.
fn present_surface(
    upload: &Upload,
    presenter: &mut Presenter,
    surface: &RasterSurface,
    scratch: &mut Vec<u8>,
) -> Result<Option<DeviceRect>, PlatformError> {
    let pixels = surface.data();
    let frame = Frame::new(surface.device_width(), surface.device_height(), &pixels)
        .ok_or(PlatformError::BadFrame)?;
    present_frame(upload, presenter, frame, scratch)
}

/// Send the damaged part of `frame` (premultiplied RGBA) to the drawable.
/// Returns the rectangle sent, or `None` when the frame matched the server's copy.
fn present_frame(
    upload: &Upload,
    presenter: &mut Presenter,
    frame: Frame,
    scratch: &mut Vec<u8>,
) -> Result<Option<DeviceRect>, PlatformError> {
    let Some(damage) = presenter.damage(&frame) else {
        return Ok(None);
    };
    put_region(upload, &frame, damage, scratch)?;
    Ok(Some(damage))
}

/// Paint one frame of `app` on the GPU and present it. Returns `Ok(false)`
/// when the CPU must paint this frame: GPU painting is off for the window, or
/// it failed. A GPU failure turns painting off for the window for good, and
/// its reason is logged once. X11 errors are not GPU failures, so they are
/// returned.
#[cfg(feature = "gpu")]
fn present_gpu_frame<A: App>(
    app: &mut A,
    upload: &Upload,
    presenter: &mut Presenter,
    gpu: &mut GpuPaint,
    surface: &mut RasterSurface,
    scratch: &mut Vec<u8>,
) -> Result<bool, PlatformError> {
    let Some(executor) = gpu.executor() else {
        return Ok(false);
    };
    match record_and_present(app, upload, presenter, executor, surface, scratch) {
        Ok(()) => Ok(true),
        // A frame the list cannot hold is painted on the CPU; the GPU stays on
        // for the next frame.
        Err(PlatformError::Render(_)) => Ok(false),
        Err(error @ PlatformError::Gpu(_)) => {
            gpu.fail(&error);
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Record one paint of `app` into a draw list and present its GPU replay.
#[cfg(feature = "gpu")]
fn record_and_present<A: App>(
    app: &mut A,
    upload: &Upload,
    presenter: &mut Presenter,
    executor: &mut WgpuExecutor,
    surface: &mut RasterSurface,
    scratch: &mut Vec<u8>,
) -> Result<(), PlatformError> {
    let recording = RasterSurface::recording(
        surface.logical_width(),
        surface.logical_height(),
        surface.scale(),
        RECORD_COMMAND_LIMIT,
    )?;
    app.paint(&recording);
    let list = recording.take_recording()?;
    present_gpu_list(upload, presenter, executor, surface, &list, scratch)?;
    Ok(())
}

/// Draw `list` with the wgpu executor and present the result to the drawable.
///
/// The frame starts from `surface`, the window's persistent destination, so a
/// paint that does not clear the surface builds on what is already there, as
/// the CPU path does. After a successful GPU paint the surface takes the result,
/// so a later CPU frame starts from the same pixels.
///
/// This is the **readback** path: the GPU frame is copied into a CPU buffer
/// (`WgpuExecutor::read_pixels`) and then sent with the same `PutImage` code as
/// the CPU path. It is not a direct GPU present (DRI3 or the Present
/// extension); that is a follow-up. The main window uses it when `SLOPOS_GPU=1`
/// (see [`present_gpu_frame`]).
#[cfg(feature = "gpu")]
fn present_gpu_list(
    upload: &Upload,
    presenter: &mut Presenter,
    executor: &mut WgpuExecutor,
    surface: &mut RasterSurface,
    list: &DrawList,
    scratch: &mut Vec<u8>,
) -> Result<Option<DeviceRect>, PlatformError> {
    let gpu_error = |error: &dyn std::fmt::Display| PlatformError::Gpu(error.to_string());
    let mut gpu_frame = executor
        .create_frame(
            surface.logical_width(),
            surface.logical_height(),
            surface.scale(),
        )
        .map_err(|error| gpu_error(&error))?;
    {
        let destination = surface.data();
        executor
            .load(&gpu_frame, &destination)
            .map_err(|error| gpu_error(&error))?;
    }
    executor
        .execute(list, &mut gpu_frame)
        .map_err(|error| gpu_error(&error))?;
    let pixels = executor
        .read_pixels(&gpu_frame)
        .map_err(|error| gpu_error(&error))?;
    surface.load_pixels(&pixels)?;
    let frame = Frame::new(gpu_frame.device_width(), gpu_frame.device_height(), &pixels)
        .ok_or(PlatformError::BadFrame)?;
    present_frame(upload, presenter, frame, scratch)
}

/// Send one rectangle of `frame` to the drawable, in the server's byte order,
/// split across as many `PutImage` requests as the server's limit needs.
fn put_region(
    upload: &Upload,
    frame: &Frame,
    rect: DeviceRect,
    scratch: &mut Vec<u8>,
) -> Result<(), PlatformError> {
    if rect.width == 0 || rect.height == 0 {
        return Ok(());
    }
    let x = i16::try_from(rect.x).map_err(|_| PlatformError::BadFrame)?;
    let y = i16::try_from(rect.y).map_err(|_| PlatformError::BadFrame)?;
    let width = u16::try_from(rect.width).map_err(|_| PlatformError::BadFrame)?;
    x_pixels(frame, rect, upload.lsb_first, scratch);
    let row_bytes = rect.width as usize * 4;
    let rows_per_request = ((upload.max_request.saturating_sub(64)) / row_bytes).max(1);
    for (index, chunk) in scratch.chunks(rows_per_request * row_bytes).enumerate() {
        let rows = chunk.len() / row_bytes;
        let row = i32::from(y) + (index * rows_per_request) as i32;
        let row = i16::try_from(row).map_err(|_| PlatformError::BadFrame)?;
        upload.conn.put_image(
            ImageFormat::Z_PIXMAP,
            upload.drawable,
            upload.gc,
            width,
            rows as u16,
            x,
            row,
            0,
            upload.depth,
            chunk,
        )?;
    }
    Ok(())
}

/// Rearrange a rectangle of premultiplied RGBA into the X server's 32-bit
/// pixel layout, row by row, into `out`. Premultiplied RGBA over black is what
/// an opaque window shows, so the alpha byte is written as zero padding.
fn x_pixels(frame: &Frame, rect: DeviceRect, lsb_first: bool, out: &mut Vec<u8>) {
    out.clear();
    let row_bytes = rect.width as usize * 4;
    out.reserve(row_bytes * rect.height as usize);
    let stride = frame.width() as usize * 4;
    let pixels = frame.pixels();
    for row in rect.y..rect.y + rect.height {
        let start = row as usize * stride + rect.x as usize * 4;
        for [red, green, blue, _] in pixels[start..start + row_bytes].as_chunks::<4>().0 {
            if lsb_first {
                out.extend_from_slice(&[*blue, *green, *red, 0]);
            } else {
                out.extend_from_slice(&[0, *red, *green, *blue]);
            }
        }
    }
}

/// The primary button release an app missed while a file drag was deciding.
fn released_at((x, y): (i32, i32)) -> Event {
    Event::PointerReleased {
        x,
        y,
        button: PointerButton::Primary,
    }
}

fn translate(
    event: &XEvent,
    factor: u32,
    keysyms: &[u32],
    per_keycode: usize,
    min_keycode: u8,
    num_lock: u16,
    atoms: &Atoms,
) -> Option<Event> {
    let scale = |value: i16| i32::from(value) / factor as i32;
    let button = |detail: u8| match detail {
        1 => PointerButton::Primary,
        2 => PointerButton::Middle,
        3 => PointerButton::Secondary,
        other => PointerButton::Other(other),
    };
    match event {
        XEvent::MotionNotify(motion) => Some(Event::PointerMoved {
            x: scale(motion.event_x),
            y: scale(motion.event_y),
        }),
        XEvent::ButtonPress(press) => match press.detail {
            4 => Some(Event::Scroll { dx: 0, dy: -1 }),
            5 => Some(Event::Scroll { dx: 0, dy: 1 }),
            6 => Some(Event::Scroll { dx: -1, dy: 0 }),
            7 => Some(Event::Scroll { dx: 1, dy: 0 }),
            detail => Some(Event::PointerPressed {
                x: scale(press.event_x),
                y: scale(press.event_y),
                button: button(detail),
            }),
        },
        XEvent::ButtonRelease(release) if !(4..=7).contains(&release.detail) => {
            Some(Event::PointerReleased {
                x: scale(release.event_x),
                y: scale(release.event_y),
                button: button(release.detail),
            })
        }
        XEvent::LeaveNotify(_) => Some(Event::PointerLeft),
        XEvent::KeyPress(press) => {
            let index = usize::from(press.detail.saturating_sub(min_keycode)) * per_keycode;
            let row = keysyms.get(index..index + per_keycode).unwrap_or(&[]);
            let state = u16::from(press.state);
            Some(Event::KeyPressed {
                key: key_for(keysym_for(row, state, num_lock)),
                modifiers: modifiers(state),
            })
        }
        XEvent::FocusIn(_) => Some(Event::FocusChanged(true)),
        XEvent::FocusOut(_) => Some(Event::FocusChanged(false)),
        XEvent::ConfigureNotify(configure) => Some(Event::Resized {
            width: (u32::from(configure.width) / factor).max(1),
            height: (u32::from(configure.height) / factor).max(1),
        }),
        XEvent::ClientMessage(message) if is_delete(message, atoms) => Some(Event::CloseRequested),
        _ => None,
    }
}

fn is_delete(message: &ClientMessageEvent, atoms: &Atoms) -> bool {
    message.type_ == atoms.WM_PROTOCOLS && message.data.as_data32()[0] == atoms.WM_DELETE_WINDOW
}

/// AT-SPI exposure through AccessKit. Without the `atspi` feature this only
/// keeps the bookkeeping, so apps compile the same either way.
struct Accessibility {
    #[cfg(feature = "atspi")]
    adapter: accesskit_unix::Adapter,
    #[cfg(feature = "atspi")]
    scaler: crate::accessibility::TreeScaler,
}

#[cfg(feature = "atspi")]
mod atspi {
    use super::{A11yMessage, Proxy};
    use crate::event::AccessibilityRequest;
    use std::sync::mpsc::Sender;

    pub struct Activation(pub Sender<A11yMessage>, pub Proxy);
    pub struct Actions(pub Sender<A11yMessage>, pub Proxy);
    pub struct Deactivation;

    impl accesskit::ActivationHandler for Activation {
        fn request_initial_tree(&mut self) -> Option<accesskit::TreeUpdate> {
            // The tree is built on the GUI thread; ask it to send one.
            let _ = self.0.send(A11yMessage::Activated);
            self.1.wake();
            None
        }
    }

    impl accesskit::ActionHandler for Actions {
        fn do_action(&mut self, request: accesskit::ActionRequest) {
            let node = request.target_node.0;
            let request = match request.action {
                accesskit::Action::Click => AccessibilityRequest::Click(node),
                accesskit::Action::Focus => AccessibilityRequest::Focus(node),
                accesskit::Action::Increment => AccessibilityRequest::Increment(node),
                accesskit::Action::Decrement => AccessibilityRequest::Decrement(node),
                accesskit::Action::SetValue => match request.data {
                    Some(accesskit::ActionData::Value(value)) => {
                        AccessibilityRequest::SetValue(node, value.into())
                    }
                    _ => return,
                },
                _ => return,
            };
            let _ = self.0.send(A11yMessage::Request(request));
            self.1.wake();
        }
    }

    impl accesskit::DeactivationHandler for Deactivation {
        fn deactivate_accessibility(&mut self) {}
    }
}

impl Accessibility {
    fn new(sender: Sender<A11yMessage>, proxy: Proxy) -> Self {
        #[cfg(feature = "atspi")]
        {
            let adapter = accesskit_unix::Adapter::new(
                atspi::Activation(sender.clone(), proxy.clone()),
                atspi::Actions(sender, proxy),
                atspi::Deactivation,
            );
            Self {
                adapter,
                scaler: Default::default(),
            }
        }
        #[cfg(not(feature = "atspi"))]
        {
            let _ = (sender, proxy);
            Self {}
        }
    }

    /// Send the app's tree, built in logical pixels, scaled to the window.
    fn update<A: App>(&mut self, app: &A, title: &str, factor: u32) {
        #[cfg(feature = "atspi")]
        {
            let scaler = &mut self.scaler;
            self.adapter.update_if_active(|| {
                let mut tree = app.accessibility().unwrap_or_else(|| fallback_tree(title));
                scaler.scale(&mut tree, factor);
                tree
            });
        }
        #[cfg(not(feature = "atspi"))]
        let _ = (app, title, factor);
    }

    fn focus(&mut self, focused: bool) {
        #[cfg(feature = "atspi")]
        self.adapter.update_window_focus_state(focused);
        #[cfg(not(feature = "atspi"))]
        let _ = focused;
    }

    fn set_bounds(&mut self, conn: &RustConnection, window: u32, root: u32) {
        #[cfg(feature = "atspi")]
        if let (Ok(cookie), Ok(geometry)) = (
            conn.translate_coordinates(window, root, 0, 0),
            conn.get_geometry(window),
        ) {
            if let (Ok(origin), Ok(geometry)) = (cookie.reply(), geometry.reply()) {
                let rect = accesskit::Rect {
                    x0: f64::from(origin.dst_x),
                    y0: f64::from(origin.dst_y),
                    x1: f64::from(origin.dst_x) + f64::from(geometry.width),
                    y1: f64::from(origin.dst_y) + f64::from(geometry.height),
                };
                self.adapter.set_root_window_bounds(rect, rect);
            }
        }
        #[cfg(not(feature = "atspi"))]
        let _ = (conn, window, root);
    }
}

#[cfg(feature = "atspi")]
fn fallback_tree(title: &str) -> accesskit::TreeUpdate {
    let root = accesskit::NodeId(0);
    let mut node = accesskit::Node::new(accesskit::Role::Window);
    node.set_label(title);
    accesskit::TreeUpdate {
        nodes: vec![(root, node)],
        tree: Some(accesskit::TreeInfo::new(root)),
        tree_id: accesskit::TreeId::ROOT,
        focus: root,
    }
}

/// The X core screen saver, switched off: no timeout, no blanking, no
/// exposures. With it on, X blanks the screen after ten minutes and, on the
/// next input, repaints only what it can; the windows of a desktop that
/// draws its own surfaces (the menu bar, the Dock, the desktop) stay black.
/// Locking and turning the display off belong to the session, not to this.
pub fn core_screen_saver_off() -> (i16, i16, Blanking, Exposures) {
    (0, 0, Blanking::NOT_PREFERRED, Exposures::NOT_ALLOWED)
}

/// Keeps the connection that turned the screen saver off. An X server that
/// runs without `-noreset` (Xvfb, a bare `startx`) restores its defaults when
/// its last client disconnects, so the session holds this for its whole life.
pub struct ScreenSaverGuard {
    _connection: RustConnection,
}

/// Apply [`core_screen_saver_off`] to the display and keep the connection open
/// for as long as the returned guard lives.
pub fn disable_core_screen_saver() -> Result<ScreenSaverGuard, PlatformError> {
    let (conn, _) = x11rb::connect(None)?;
    let (timeout, interval, blanking, exposures) = core_screen_saver_off();
    conn.set_screen_saver(timeout, interval, blanking, exposures)?
        .check()?;
    Ok(ScreenSaverGuard { _connection: conn })
}

/// Whether input arriving `gap_ms` after the previous input means the display
/// has just woken from DPMS sleep: DPMS is enabled and the idle gap reached its
/// shortest non-zero timeout (standby, suspend or off). `timeouts_s` are the
/// three DPMS timeouts in seconds; 0 means that level is disabled.
pub fn display_woke(dpms_enabled: bool, timeouts_s: [u16; 3], gap_ms: u32) -> bool {
    let shortest = timeouts_s.into_iter().filter(|&t| t > 0).min();
    match shortest {
        Some(timeout) if dpms_enabled => u64::from(gap_ms) >= u64::from(timeout) * 1000,
        _ => false,
    }
}

/// The idle time before an input event at `time` (server milliseconds). The
/// first event of the session has no earlier one; it counts as an unbounded
/// gap, so a display that slept before any input is still repainted (at the
/// cost of one repaint if it did not).
fn idle_gap_ms(previous: Option<u32>, time: u32) -> u32 {
    previous.map_or(u32::MAX, |before| time.wrapping_sub(before))
}

/// Repaint everything on the screen: map a window over the whole root, then
/// destroy it, so the server sends Expose to every window and repaints the root
/// background. This is what `xrefresh` does.
fn refresh_screen(conn: &RustConnection, screen_number: usize) -> Result<(), PlatformError> {
    use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};
    // The root's size now, not the one in the connection setup: that record
    // does not follow a RandR resize.
    let root = conn.setup().roots[screen_number].root;
    let geometry = conn.get_geometry(root)?.reply()?;
    let window = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        geometry.width,
        geometry.height,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().override_redirect(1),
    )?;
    conn.map_window(window)?;
    conn.destroy_window(window)?;
    conn.get_input_focus()?.reply()?;
    Ok(())
}

/// Repaint the screen when input arrives after the display slept in DPMS.
/// A server hands a waking display nothing: on some drivers (and in a VM) the
/// scanout is blank after the wake, and a desktop that draws its own surfaces
/// stays black until something damages each window. The X server has no wake
/// event (its DPMS has no `SelectInput`; the first version of this used it and
/// got `BadRequest` in a VM), so this listens for raw XInput2 key, button and
/// motion events on the root and compares each with the one before it. Only a
/// gap of a second or more costs a round trip (to read the DPMS state and
/// timeouts). It blocks on the X event stream, so it costs nothing while idle.
/// A display forced off after a shorter idle time is not detected. Fails when
/// the server has no DPMS or XInput2.
pub fn watch_display_wake() -> Result<std::thread::JoinHandle<()>, PlatformError> {
    use x11rb::protocol::dpms::ConnectionExt as _;
    use x11rb::protocol::xinput::{self, ConnectionExt as _};
    let (conn, screen_number) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen_number].root;
    conn.dpms_get_timeouts()?.reply()?;
    // XI 2.1: a 2.0 client gets no raw events while another client holds a
    // grab, and the lock screen holds core grabs (XI2proto, "RawEvents").
    let xi = conn.xinput_xi_query_version(2, 1)?.reply()?;
    if (xi.major_version, xi.minor_version) < (2, 1) {
        // Still useful while unlocked; only a wake during the lock is missed.
        log::warn!(
            "XInput {}.{} only: a wake while the screen is locked will not be repainted until unlock",
            xi.major_version,
            xi.minor_version
        );
    }
    let mask = xinput::XIEventMask::RAW_KEY_PRESS
        | xinput::XIEventMask::RAW_BUTTON_PRESS
        | xinput::XIEventMask::RAW_MOTION;
    // Device 1 is XIAllMasterDevices.
    conn.xinput_xi_select_events(
        root,
        &[xinput::EventMask {
            deviceid: 1,
            mask: vec![mask],
        }],
    )?
    .check()?;
    let handle = std::thread::Builder::new()
        .name("slopos-display-wake".into())
        .spawn(move || {
            let mut previous: Option<u32> = None;
            while let Ok(event) = conn.wait_for_event() {
                let time = match event {
                    XEvent::XinputRawKeyPress(e) => e.time,
                    XEvent::XinputRawButtonPress(e) => e.time,
                    XEvent::XinputRawMotion(e) => e.time,
                    _ => continue,
                };
                let gap = idle_gap_ms(previous, time);
                previous = Some(time);
                // Motion floods this; only an idle gap is worth a round trip.
                if gap < 1000 {
                    continue;
                }
                let timeouts = conn.dpms_get_timeouts().ok().and_then(|c| c.reply().ok());
                let info = conn.dpms_info().ok().and_then(|c| c.reply().ok());
                let (Some(timeouts), Some(info)) = (timeouts, info) else {
                    continue;
                };
                let timeouts = [
                    timeouts.standby_timeout,
                    timeouts.suspend_timeout,
                    timeouts.off_timeout,
                ];
                if display_woke(info.state, timeouts, gap) {
                    if let Err(error) = refresh_screen(&conn, screen_number) {
                        log::warn!("could not repaint after the display woke: {error}");
                    }
                }
            }
        })
        .map_err(PlatformError::from)?;
    Ok(handle)
}

/// Make `image` the X root window's background, the way `xsetroot`/`feh`
/// do it: a pixmap the server keeps after this connection closes, announced
/// in `_XROOTPMAP_ID`/`ESETROOT_PMAP_ID` so the previous one is freed and
/// pseudo-transparent clients can find it. `compose` receives the screen
/// size and returns the finished background.
pub fn set_root_background(
    compose: impl FnOnce(u32, u32) -> Option<crate::image::Image>,
) -> Result<(), PlatformError> {
    let (conn, screen_number) = x11rb::connect(None)?;
    let screen = conn.setup().roots[screen_number].clone();
    let (width, height) = (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );
    let bits = conn
        .setup()
        .pixmap_formats
        .iter()
        .find(|format| format.depth == screen.root_depth)
        .map(|format| format.bits_per_pixel);
    if bits != Some(32) {
        return Err(PlatformError::UnsupportedVisual(screen.root_depth));
    }
    let Some(image) =
        compose(width, height).filter(|image| image.width() == width && image.height() == height)
    else {
        return Ok(());
    };
    let xroot = conn.intern_atom(false, b"_XROOTPMAP_ID")?.reply()?.atom;
    let esetroot = conn.intern_atom(false, b"ESETROOT_PMAP_ID")?.reply()?.atom;

    let pixmap = conn.generate_id()?;
    conn.create_pixmap(
        screen.root_depth,
        pixmap,
        screen.root,
        width as u16,
        height as u16,
    )?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, pixmap, &CreateGCAux::new())?;
    let lsb_first = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
    let upload = Upload {
        conn: &conn,
        drawable: pixmap,
        gc,
        depth: screen.root_depth,
        lsb_first,
        max_request: conn.maximum_request_bytes(),
    };
    let whole = Frame::new(width, height, image.data()).ok_or(PlatformError::BadFrame)?;
    put_region(
        &upload,
        &whole,
        DeviceRect::full(width, height),
        &mut Vec::new(),
    )?;
    conn.free_gc(gc)?;

    // Free the pixmap an earlier setter left behind (Esetroot convention:
    // only when both properties name it, so we never kill a live client).
    let read = |atom| -> Option<u32> {
        let reply = conn
            .get_property(false, screen.root, atom, AtomEnum::PIXMAP, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let pixmap = reply.value32()?.next();
        pixmap
    };
    if let (Some(old), Some(also)) = (read(xroot), read(esetroot)) {
        if old == also && old != 0 {
            let _ = conn.kill_client(old);
        }
    }

    conn.change_window_attributes(
        screen.root,
        &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().background_pixmap(pixmap),
    )?;
    conn.clear_area(false, screen.root, 0, 0, 0, 0)?;
    for atom in [xroot, esetroot] {
        conn.change_property32(
            PropMode::REPLACE,
            screen.root,
            atom,
            AtomEnum::PIXMAP,
            &[pixmap],
        )?;
    }
    conn.set_close_down_mode(x11rb::protocol::xproto::CloseDown::RETAIN_PERMANENT)?;
    conn.sync()?;
    Ok(())
}

/// Rect helper for apps that position docks against the screen.
pub fn screen_size() -> Result<(u32, u32), PlatformError> {
    let (conn, screen_number) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[screen_number];
    Ok((
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_core_screen_saver_is_turned_off_with_no_exposures() {
        assert_eq!(
            core_screen_saver_off(),
            (0, 0, Blanking::NOT_PREFERRED, Exposures::NOT_ALLOWED),
            "a zero timeout disables it; blanking and exposures would still lose window contents"
        );
    }

    /// Puts a display's screen saver settings back, also when a test panics.
    struct RestoreScreenSaver<'a> {
        conn: &'a RustConnection,
        timeout: i16,
        interval: i16,
        blanking: Blanking,
        exposures: Exposures,
    }

    impl Drop for RestoreScreenSaver<'_> {
        fn drop(&mut self) {
            if let Ok(cookie) = self.conn.set_screen_saver(
                self.timeout,
                self.interval,
                self.blanking,
                self.exposures,
            ) {
                let _ = cookie.check();
            }
        }
    }

    /// Live: a display that blanks after ten minutes (X's default) ends with no
    /// timeout. Prints `NOT_RUN` to stderr with no display, fails when
    /// `SLOPOS_REQUIRE_X11` is set and none answers. The display's own settings
    /// are restored afterwards.
    #[test]
    fn disabling_the_core_screen_saver_clears_the_servers_timeout() {
        let Ok((conn, _)) = x11rb::connect(None) else {
            // Straight to the process's stderr: `eprintln!` is captured by the
            // test harness and would hide the report.
            let _ = std::io::Write::write_all(&mut std::io::stderr(), b"NOT_RUN: no X server\n");
            assert!(
                std::env::var_os("SLOPOS_REQUIRE_X11").is_none(),
                "SLOPOS_REQUIRE_X11 is set and no X server answered"
            );
            return;
        };
        let original = conn.get_screen_saver().unwrap().reply().unwrap();
        let _restore = RestoreScreenSaver {
            conn: &conn,
            timeout: original.timeout as i16,
            interval: original.interval as i16,
            blanking: original.prefer_blanking,
            exposures: original.allow_exposures,
        };
        conn.set_screen_saver(600, 600, Blanking::PREFERRED, Exposures::ALLOWED)
            .unwrap()
            .check()
            .unwrap();
        let _guard = disable_core_screen_saver().unwrap();
        let saver = conn.get_screen_saver().unwrap().reply().unwrap();
        assert_eq!(saver.timeout, 0);
        assert_eq!(saver.prefer_blanking, Blanking::NOT_PREFERRED);
        assert_eq!(saver.allow_exposures, Exposures::NOT_ALLOWED);
    }

    #[test]
    fn the_first_input_of_a_session_counts_as_a_long_idle_gap() {
        assert_eq!(idle_gap_ms(None, 5), u32::MAX);
        assert_eq!(idle_gap_ms(Some(1_000), 1_250), 250);
        // The server clock wraps after about 49 days.
        assert_eq!(idle_gap_ms(Some(u32::MAX - 99), 100), 200);
        assert!(display_woke(true, [600, 600, 600], idle_gap_ms(None, 5)));
    }

    #[test]
    fn input_after_an_idle_gap_that_reached_a_dpms_timeout_means_the_display_woke() {
        // Standby, suspend and off all at 600 s, as the live session has them.
        let t = [600, 600, 600];
        assert!(display_woke(true, t, 600_000));
        assert!(display_woke(true, t, 1_800_000));
        assert!(!display_woke(true, t, 599_999));
        assert!(!display_woke(true, t, 1_000));
        // The shortest non-zero timeout counts; zero means that level is off.
        assert!(display_woke(true, [0, 300, 600], 300_000));
        assert!(!display_woke(true, [0, 0, 0], 10_000_000));
        // DPMS disabled: the display never sleeps.
        assert!(!display_woke(false, t, 10_000_000));
    }

    /// Live: the full-screen repaint window can be created, mapped and
    /// destroyed, and the connection still answers afterwards. Prints
    /// `NOT_RUN` with no display. Whether the server then sends Expose is
    /// checked in the VM (a sleeping display needs a DPMS-capable server;
    /// Xvfb has none, and `watch_display_wake` then reports an error).
    #[test]
    fn the_repaint_window_maps_and_goes_away_cleanly() {
        let Ok((conn, screen)) = x11rb::connect(None) else {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), b"NOT_RUN: no X server\n");
            assert!(
                std::env::var_os("SLOPOS_REQUIRE_X11").is_none(),
                "SLOPOS_REQUIRE_X11 is set and no X server answered"
            );
            return;
        };
        refresh_screen(&conn, screen).unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
    }

    #[test]
    fn only_a_covered_lock_window_raises_itself() {
        assert!(lock_must_rise(WindowKind::Lock, true));
        assert!(!lock_must_rise(WindowKind::Lock, false));
        assert!(!lock_must_rise(WindowKind::Normal, true));
        assert!(!lock_must_rise(WindowKind::Desktop, true));
        assert!(lock_must_rise_for_sibling(WindowKind::Lock, true));
        assert!(!lock_must_rise_for_sibling(WindowKind::Normal, true));
    }

    fn modifier_mapping(keycodes: &[u8]) -> GetModifierMappingReply {
        let mut keycodes = keycodes.to_vec();
        let per_modifier = (keycodes.len() / 8).max(1);
        keycodes.resize(per_modifier * 8, 0);
        GetModifierMappingReply {
            sequence: 0,
            length: 0,
            keycodes,
        }
    }

    #[test]
    fn num_lock_bit_comes_from_the_modifier_mapping() {
        // Keycode 9 is the second key in the mapping row: its first keysym
        // pair is an ordinary key, and the second pair is Num_Lock.
        let row = [0x0061, 0x0061, 0xff7f, 0xff7f];
        // Num_Lock is keycode 9 when the minimum keycode is 8, and here the
        // server maps it to the second modifier group (LockMask).
        let mapping = modifier_mapping(&[0, 9, 0, 0, 0, 0, 0, 0]);
        assert_eq!(num_lock_mask(&row, 2, 8, &mapping), 0x0002);
        let unmapped = modifier_mapping(&[0; 8]);
        assert_eq!(num_lock_mask(&row, 2, 8, &unmapped), 0);
        assert_eq!(num_lock_mask(&[0x0061], 1, 8, &mapping), 0);
    }

    #[test]
    fn double_clicks_need_time_and_place_and_do_not_chain() {
        let mut clicks = ClickTracker::default();
        assert!(!clicks.press(1000, 10, 10));
        assert!(clicks.press(1300, 12, 9));
        assert!(!clicks.press(1350, 12, 9));
        assert!(!clicks.press(2000, 12, 9));
        assert!(!clicks.press(2100, 30, 9));
        // Server time wraps around after ~49 days.
        let mut clicks = ClickTracker::default();
        assert!(!clicks.press(u32::MAX - 10, 0, 0));
        assert!(clicks.press(50, 0, 0));
    }

    #[test]
    fn crossings_inside_the_window_are_not_leaves() {
        // A 66-row window: row 65 is inside, row 66 is not.
        assert!(crossing_is_inside((64, 66), 32, 65));
        assert!(crossing_is_inside((64, 66), 0, 0));
        assert!(!crossing_is_inside((64, 66), 32, 66));
        assert!(!crossing_is_inside((64, 66), -1, 10));
        assert!(!crossing_is_inside((64, 66), 64, 10));
    }

    #[test]
    fn wake_pipe_reports_signals_until_drained() {
        let pipe = WakePipe::new().unwrap();
        assert!(!pipe.drain());
        pipe.proxy.wake();
        assert!(pipe.drain());
        assert!(!pipe.drain());
    }

    #[test]
    fn resizable_window_gets_no_size_hints_that_pin_it() {
        // A minimum equal to the maximum is a fixed size, which the window
        // manager will not let the user change. A resizable window must not
        // carry one, with or without a position.
        for position in [None, Some((10, 20))] {
            assert!(size_hints(true, 640, 480, position).is_none());
            assert!(size_hints(true, 1, 1, position).is_none());
        }
    }

    #[test]
    fn fixed_window_pins_min_and_max_to_its_size() {
        let hints = size_hints(false, 640, 480, Some((10, 20))).expect("fixed hints");
        assert_eq!(hints.min_size, Some((640, 480)));
        assert_eq!(hints.max_size, Some((640, 480)));
        assert_eq!(hints.position.map(|(_, x, y)| (x, y)), Some((10, 20)));
        let unplaced = size_hints(false, 640, 480, None).expect("fixed hints");
        assert!(unplaced.position.is_none());
    }

    #[test]
    fn openbox_configs_let_the_window_manager_resize_from_edges_and_corners() {
        // Openbox reads one rc.xml and does not merge in the stock file, so
        // every shipped config must bind the edge and corner resize itself.
        // Without these bindings, dragging a border does nothing.
        let configs = [
            include_str!("../../../../assets/config/openbox/rc.xml"),
            include_str!("../../../../assets/config/openbox/rc-classic.xml"),
            include_str!("../../../../assets/config/openbox/rc-graphite.xml"),
            include_str!("../../../../assets/config/openbox/rc-oled.xml"),
        ];
        for config in configs {
            for (context, edge) in [
                ("Top", "top"),
                ("Left", "left"),
                ("Right", "right"),
                ("Bottom", "bottom"),
            ] {
                let block = context_block(config, context);
                assert!(
                    block.contains(&format!("<edge>{edge}</edge>"))
                        && block.contains(r#"<action name="Resize">"#),
                    "{context} context does not resize the window from its {edge} edge"
                );
            }
            let corners = context_block(config, "TRCorner BRCorner TLCorner BLCorner");
            assert!(
                corners.contains(r#"<action name="Resize"/>"#),
                "corner contexts do not resize the window"
            );
        }
    }

    #[test]
    fn openbox_configs_focus_and_raise_a_window_clicked_in_its_content() {
        // Openbox reads one rc.xml and does not merge in the stock file. The
        // Client context is what makes a click inside a window focus it; found
        // in a QEMU run where a clicked dialog left the keyboard on the
        // terminal behind it.
        let configs = [
            include_str!("../../../../assets/config/openbox/rc.xml"),
            include_str!("../../../../assets/config/openbox/rc-classic.xml"),
            include_str!("../../../../assets/config/openbox/rc-graphite.xml"),
            include_str!("../../../../assets/config/openbox/rc-oled.xml"),
        ];
        for config in configs {
            let client = context_block(config, "Client");
            for button in ["Left", "Middle", "Right"] {
                let binding = client
                    .lines()
                    .find(|line| line.contains(&format!(r#"button="{button}" action="Press""#)))
                    .unwrap_or_else(|| panic!("Client has no {button} press binding"));
                assert!(
                    binding.contains(r#"<action name="Focus"/>"#)
                        && binding.contains(r#"<action name="Raise"/>"#),
                    "a {button} click in a window does not focus and raise it"
                );
            }
        }
    }

    #[test]
    fn dock_windows_ask_for_every_desktop() {
        assert_eq!(
            initial_desktop(WindowKind::Dock {
                edge: Edge::Top,
                strut: 26
            }),
            Some(0xFFFF_FFFF)
        );
        assert_eq!(initial_desktop(WindowKind::Normal), None);
        assert_eq!(initial_desktop(WindowKind::Desktop), None);
        assert_eq!(initial_desktop(WindowKind::Lock), None);
    }

    #[test]
    fn openbox_configs_name_their_desktops_inside_a_names_element() {
        // Openbox 3.6 ignores `<name>` entries placed directly in
        // `<desktops>` and advertises "desktop 1".."desktop 4"; they must be
        // wrapped in `<names>`. Found with scripts/qa/workspaces.sh.
        let configs = [
            include_str!("../../../../assets/config/openbox/rc.xml"),
            include_str!("../../../../assets/config/openbox/rc-classic.xml"),
            include_str!("../../../../assets/config/openbox/rc-graphite.xml"),
            include_str!("../../../../assets/config/openbox/rc-oled.xml"),
        ];
        for config in configs {
            let start = config
                .find("<names>")
                .expect("desktops are named in <names>");
            let end = config[start..].find("</names>").expect("<names> is closed") + start;
            let names = &config[start..end];
            assert_eq!(names.matches("<name>").count(), 4, "four named desktops");
            assert!(names.contains("<name>Desktop 2</name>"));
            let desktops = config.find("<desktops>").unwrap();
            assert!(desktops < start, "the names belong to the desktops block");
            assert!(
                !config[desktops..start].contains("<name>"),
                "a bare <name> directly in <desktops> is ignored by Openbox"
            );
        }
    }

    /// The text of the first `<context name="NAME">` block in an Openbox config.
    fn context_block<'a>(config: &'a str, name: &str) -> &'a str {
        let start = config
            .find(&format!(r#"<context name="{name}">"#))
            .unwrap_or_else(|| panic!("no {name} context"));
        let end = start
            + config[start..]
                .find("</context>")
                .expect("unclosed context");
        &config[start..end]
    }
}

/// Presentation tests. The byte-order test needs no server. The readback tests
/// draw on the display named by `DISPLAY`, print `NOT_RUN` and return when no
/// server answers, and fail instead when `SLOPOS_REQUIRE_X11` is set.
#[cfg(test)]
mod upload_tests {
    use std::io::Write;
    use std::sync::Mutex;

    use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};

    use super::*;
    use crate::foundation::color::Color;
    use crate::foundation::geometry::{Rect, Scale};
    use crate::render::list::{DrawCommand, DrawList};

    /// Serialises the tests that draw on the shared display, so one test's
    /// window never overlaps another's when its pixels are read back.
    static DISPLAY_LOCK: Mutex<()> = Mutex::new(());

    /// Writes NOT_RUN to stderr directly: libtest hides `eprintln!` from
    /// passing tests, which would hide the line.
    fn not_run(test: &str, reason: &str) {
        let _ = writeln!(std::io::stderr(), "NOT_RUN {test}: {reason}");
        assert!(
            std::env::var_os("SLOPOS_REQUIRE_X11").is_none(),
            "SLOPOS_REQUIRE_X11 is set but {test} cannot run: {reason}"
        );
    }

    fn open_display(test: &str) -> Option<(RustConnection, usize)> {
        match x11rb::connect(None) {
            Ok((conn, screen)) => {
                let setup = conn.setup();
                let depth = setup.roots[screen].root_depth;
                let xrgb = depth == 24
                    && setup
                        .pixmap_formats
                        .iter()
                        .any(|format| format.depth == 24 && format.bits_per_pixel == 32);
                if xrgb {
                    Some((conn, screen))
                } else {
                    not_run(test, "the screen is not 24-bit depth with 32-bit pixels");
                    None
                }
            }
            Err(error) => {
                not_run(test, &format!("no X display: {error}"));
                None
            }
        }
    }

    /// A window mapped at the origin of the display, with its graphics context.
    struct TestWindow {
        window: u32,
        gc: u32,
        depth: u8,
        lsb_first: bool,
        max_request: usize,
    }

    impl TestWindow {
        fn upload<'a>(&self, conn: &'a RustConnection) -> Upload<'a> {
            Upload {
                conn,
                drawable: self.window,
                gc: self.gc,
                depth: self.depth,
                lsb_first: self.lsb_first,
                max_request: self.max_request,
            }
        }
    }

    fn map_test_window(
        conn: &RustConnection,
        screen_number: usize,
        width: u16,
        height: u16,
    ) -> Result<TestWindow, PlatformError> {
        let screen = &conn.setup().roots[screen_number];
        let window = conn.generate_id()?;
        conn.create_window(
            screen.root_depth,
            window,
            screen.root,
            0,
            0,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            // Override-redirect: no window manager may move or decorate it.
            &CreateWindowAux::new().override_redirect(1),
        )?;
        conn.map_window(window)?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, window, &CreateGCAux::new())?;
        // Round trip, so the map has been processed before any pixels go in.
        conn.sync()?;
        Ok(TestWindow {
            window,
            gc,
            depth: screen.root_depth,
            lsb_first: conn.setup().image_byte_order == ImageOrder::LSB_FIRST,
            max_request: conn.maximum_request_bytes(),
        })
    }

    /// The window's pixels as `[red, green, blue]`, read back with GetImage.
    fn read_back(
        conn: &RustConnection,
        window: &TestWindow,
        width: u32,
        height: u32,
    ) -> Result<Vec<[u8; 3]>, PlatformError> {
        let reply = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                window.window,
                0,
                0,
                width as u16,
                height as u16,
                u32::MAX,
            )?
            .reply()?;
        Ok(reply
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| {
                if window.lsb_first {
                    [pixel[2], pixel[1], pixel[0]]
                } else {
                    [pixel[1], pixel[2], pixel[3]]
                }
            })
            .collect())
    }

    /// Asserts the window shows `expected` (premultiplied RGBA, opaque) pixel
    /// for pixel, and names the first pixel that differs.
    fn assert_window_shows(
        conn: &RustConnection,
        window: &TestWindow,
        (width, height): (u32, u32),
        expected: &[u8],
        label: &str,
    ) {
        assert!(
            expected
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 255),
            "{label}: the reference must be opaque so premultiplied equals straight"
        );
        let actual = read_back(conn, window, width, height).unwrap();
        let wanted: Vec<[u8; 3]> = expected
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect();
        assert_eq!(actual.len(), wanted.len(), "{label}: pixel count");
        if let Some(index) = actual.iter().zip(&wanted).position(|(a, b)| a != b) {
            panic!(
                "{label}: pixel ({}, {}) is {:?}, expected {:?}",
                index % width as usize,
                index / width as usize,
                actual[index],
                wanted[index]
            );
        }
    }

    #[test]
    fn x_pixels_use_the_servers_byte_order_for_a_region() {
        // A 3 × 2 frame whose pixels encode their position: red = x, green = y, blue = 7.
        let pixels: Vec<u8> = (0..2u8)
            .flat_map(|y| (0..3u8).flat_map(move |x| [x, y, 7, 255]))
            .collect();
        let frame = Frame::new(3, 2, &pixels).unwrap();
        let rect = DeviceRect {
            x: 1,
            y: 1,
            width: 2,
            height: 1,
        };
        let mut out = Vec::new();
        x_pixels(&frame, rect, true, &mut out);
        assert_eq!(out, [7, 1, 1, 0, 7, 1, 2, 0], "little-endian: B, G, R, pad");
        x_pixels(&frame, rect, false, &mut out);
        assert_eq!(out, [0, 1, 1, 7, 0, 2, 1, 7], "big-endian: pad, R, G, B");
    }

    /// A thread that finishes before the window's proxy exists cannot wake
    /// the window. The loop therefore delivers one wake of its own when it
    /// starts, and this app quits on it. A watchdog thread wakes the window
    /// after three seconds so a missing initial wake fails the test instead
    /// of hanging it.
    #[test]
    fn the_loop_wakes_the_app_once_when_it_starts() {
        const TEST: &str = "the_loop_wakes_the_app_once_when_it_starts";
        let _guard = DISPLAY_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if open_display(TEST).is_none() {
            return;
        }
        struct QuitOnWake;
        impl crate::platform::App for QuitOnWake {
            fn event(
                &mut self,
                event: &crate::event::Event,
                control: &mut crate::platform::Control,
            ) {
                if matches!(event, crate::event::Event::Wake) {
                    control.quit();
                }
            }
            fn paint(&mut self, _surface: &RasterSurface) {}
        }
        let started = Instant::now();
        let options = crate::platform::WindowOptions::new("Wake", "slopos-wake-test", 80, 60);
        run(options, QuitOnWake, |proxy| {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                proxy.wake();
            });
        })
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(2500),
            "the app only woke when the watchdog fired ({:?})",
            started.elapsed()
        );
    }

    #[test]
    fn a_frame_presented_to_the_display_reads_back_identical() {
        const TEST: &str = "a_frame_presented_to_the_display_reads_back_identical";
        let _guard = DISPLAY_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some((conn, screen_number)) = open_display(TEST) else {
            return;
        };
        let scale = Scale::new(2).unwrap();
        let surface = RasterSurface::new(37, 23, scale).unwrap();
        let mut list = DrawList::new(16);
        for command in [
            DrawCommand::FillRect {
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 37,
                    height: 23,
                },
                color: Color {
                    red: 30,
                    green: 40,
                    blue: 50,
                    alpha: 255,
                },
            },
            DrawCommand::FillRect {
                rect: Rect {
                    x: 3,
                    y: 2,
                    width: 11,
                    height: 7,
                },
                color: Color {
                    red: 200,
                    green: 20,
                    blue: 20,
                    alpha: 255,
                },
            },
            DrawCommand::RoundedRect {
                rect: Rect {
                    x: 14,
                    y: 5,
                    width: 15,
                    height: 12,
                },
                radius: 4,
                color: Color {
                    red: 20,
                    green: 180,
                    blue: 90,
                    alpha: 255,
                },
            },
            DrawCommand::StrokeRect {
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 37,
                    height: 23,
                },
                color: Color {
                    red: 255,
                    green: 255,
                    blue: 0,
                    alpha: 255,
                },
            },
        ] {
            list.push(command).unwrap();
        }
        list.execute(&surface).unwrap();
        let size = (surface.device_width(), surface.device_height());
        let window = map_test_window(&conn, screen_number, size.0 as u16, size.1 as u16).unwrap();
        let upload = window.upload(&conn);
        let mut presenter = Presenter::new();
        let mut scratch = Vec::new();

        // The first frame goes whole, and the window shows the known picture.
        let sent = present_surface(&upload, &mut presenter, &surface, &mut scratch).unwrap();
        assert_eq!(sent, Some(DeviceRect::full(size.0, size.1)));
        assert_window_shows(&conn, &window, size, &surface.data(), "first frame");
        // Logical (0, 0) is the yellow outline; logical (1, 1) is the background.
        let pixels = read_back(&conn, &window, size.0, size.1).unwrap();
        assert_eq!(pixels[0], [255, 255, 0], "the outline is at the corner");
        let inside = 2 * size.0 as usize + 2;
        assert_eq!(pixels[inside], [30, 40, 50], "the background is inside it");

        // The same frame again sends no request.
        let sent = present_surface(&upload, &mut presenter, &surface, &mut scratch).unwrap();
        assert_eq!(sent, None);

        // One filled rectangle changes: only its device rectangle is sent.
        surface
            .fill_rect(
                Rect {
                    x: 20,
                    y: 10,
                    width: 5,
                    height: 4,
                },
                Color {
                    red: 1,
                    green: 2,
                    blue: 3,
                    alpha: 255,
                },
            )
            .unwrap();
        let sent = present_surface(&upload, &mut presenter, &surface, &mut scratch).unwrap();
        assert_eq!(
            sent,
            Some(DeviceRect {
                x: 40,
                y: 20,
                width: 10,
                height: 8
            }),
            "the damage is the changed rectangle at scale 2"
        );
        assert_window_shows(
            &conn,
            &window,
            size,
            &surface.data(),
            "after a partial update",
        );

        // A forced full resend (what Expose does), split by a small request
        // limit into several PutImage calls, shows the same pixels.
        presenter.invalidate();
        let row_bytes = size.0 as usize * 4;
        let split = Upload {
            max_request: 64 + 3 * row_bytes,
            ..window.upload(&conn)
        };
        let sent = present_surface(&split, &mut presenter, &surface, &mut scratch).unwrap();
        assert_eq!(sent, Some(DeviceRect::full(size.0, size.1)));
        assert_window_shows(&conn, &window, size, &surface.data(), "split upload");

        conn.destroy_window(window.window).unwrap();
        conn.sync().unwrap();
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn gpu_readback_presented_to_the_display_matches_the_cpu_reference() {
        const TEST: &str = "gpu_readback_presented_to_the_display_matches_the_cpu_reference";
        let _guard = DISPLAY_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some((conn, screen_number)) = open_display(TEST) else {
            return;
        };
        let mut executor = match WgpuExecutor::new_headless() {
            Ok(executor) => executor,
            Err(error) => {
                not_run(TEST, &format!("no wgpu adapter: {error}"));
                return;
            }
        };
        let scale = Scale::new(2).unwrap();
        let (width, height) = (37, 23);
        // Opaque fills only: the parity suite records no differences for them.
        let mut list = DrawList::new(16);
        for command in [
            DrawCommand::FillRect {
                rect: Rect {
                    x: 0,
                    y: 0,
                    width,
                    height,
                },
                color: Color {
                    red: 30,
                    green: 40,
                    blue: 50,
                    alpha: 255,
                },
            },
            DrawCommand::FillRect {
                rect: Rect {
                    x: 3,
                    y: 2,
                    width: 11,
                    height: 7,
                },
                color: Color {
                    red: 200,
                    green: 20,
                    blue: 20,
                    alpha: 255,
                },
            },
            DrawCommand::FillRect {
                rect: Rect {
                    x: 9,
                    y: 6,
                    width: 20,
                    height: 9,
                },
                color: Color {
                    red: 20,
                    green: 180,
                    blue: 90,
                    alpha: 255,
                },
            },
        ] {
            list.push(command).unwrap();
        }
        let reference = RasterSurface::new(width, height, scale).unwrap();
        list.execute(&reference).unwrap();
        let size = (reference.device_width(), reference.device_height());
        let window = map_test_window(&conn, screen_number, size.0 as u16, size.1 as u16).unwrap();
        let upload = window.upload(&conn);
        let mut presenter = Presenter::new();
        let mut scratch = Vec::new();
        let mut surface = RasterSurface::new(width, height, scale).unwrap();

        let sent = present_gpu_list(
            &upload,
            &mut presenter,
            &mut executor,
            &mut surface,
            &list,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(sent, Some(DeviceRect::full(size.0, size.1)));
        assert_window_shows(&conn, &window, size, &reference.data(), "GPU readback");

        // The same list again is the same frame: nothing is sent.
        let sent = present_gpu_list(
            &upload,
            &mut presenter,
            &mut executor,
            &mut surface,
            &list,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(sent, None);

        conn.destroy_window(window.window).unwrap();
        conn.sync().unwrap();
    }

    /// A paint with fills, an outline, text and a button plate, the kinds of
    /// call the Calculator makes. The window path records it and presents the
    /// GPU replay.
    #[cfg(feature = "gpu")]
    struct RecordedFrameApp;

    #[cfg(feature = "gpu")]
    impl App for RecordedFrameApp {
        fn event(&mut self, _event: &Event, _control: &mut Control) {}

        fn paint(&mut self, surface: &RasterSurface) {
            use crate::primitives::button_plate::{
                paint_button_plate, ButtonPlateState, ButtonPlateVariant,
            };
            surface
                .clear(Color {
                    red: 0xdd,
                    green: 0xdd,
                    blue: 0xdd,
                    alpha: 0xff,
                })
                .unwrap();
            let display = Rect {
                x: 4,
                y: 4,
                width: 60,
                height: 20,
            };
            surface.fill_rect(display, Color::WHITE).unwrap();
            surface.stroke_rect(display, Color::BLACK).unwrap();
            surface
                .draw_text("42", 8, 8, &crate::text::Font::system(12.0), Color::BLACK)
                .unwrap();
            paint_button_plate(
                surface,
                4,
                30,
                ButtonPlateVariant::Regular,
                ButtonPlateState::Rest,
            )
            .unwrap();
        }
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn a_recorded_window_frame_presented_on_the_gpu_matches_the_cpu_paint() {
        const TEST: &str = "a_recorded_window_frame_presented_on_the_gpu_matches_the_cpu_paint";
        let _guard = DISPLAY_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some((conn, screen_number)) = open_display(TEST) else {
            return;
        };
        let executor = match WgpuExecutor::new_headless() {
            Ok(executor) => executor,
            Err(error) => {
                not_run(TEST, &format!("no wgpu adapter: {error}"));
                return;
            }
        };
        let scale = Scale::new(2).unwrap();
        let (width, height) = (72, 56);
        let reference = RasterSurface::new(width, height, scale).unwrap();
        RecordedFrameApp.paint(&reference);
        let size = (reference.device_width(), reference.device_height());
        let window = map_test_window(&conn, screen_number, size.0 as u16, size.1 as u16).unwrap();
        let upload = window.upload(&conn);
        let mut presenter = Presenter::new();
        let mut scratch = Vec::new();
        let mut app = RecordedFrameApp;

        let mut gpu = GpuPaint::Ready(Box::new(executor));
        let mut surface = RasterSurface::new(width, height, scale).unwrap();
        let on_gpu = present_gpu_frame(
            &mut app,
            &upload,
            &mut presenter,
            &mut gpu,
            &mut surface,
            &mut scratch,
        )
        .unwrap();
        assert!(on_gpu, "a ready window presents its frame on the GPU");
        assert!(matches!(gpu, GpuPaint::Ready(_)));
        assert_window_shows(
            &conn,
            &window,
            size,
            &reference.data(),
            "recorded GPU frame",
        );

        // With GPU painting off, the caller paints the frame on the CPU.
        let mut off = GpuPaint::Off;
        let on_gpu = present_gpu_frame(
            &mut app,
            &upload,
            &mut presenter,
            &mut off,
            &mut surface,
            &mut scratch,
        )
        .unwrap();
        assert!(!on_gpu);

        conn.destroy_window(window.window).unwrap();
        conn.sync().unwrap();
    }

    /// Fills a translucent band without clearing first. Each paint adds to the
    /// pixels the surface already holds, so the result depends on the
    /// destination the frame starts from.
    #[cfg(feature = "gpu")]
    struct TranslucentApp;

    #[cfg(feature = "gpu")]
    impl App for TranslucentApp {
        fn event(&mut self, _event: &Event, _control: &mut Control) {}

        fn paint(&mut self, surface: &RasterSurface) {
            surface
                .fill_rect(
                    Rect {
                        x: 2,
                        y: 2,
                        width: 20,
                        height: 12,
                    },
                    Color {
                        red: 0x20,
                        green: 0x40,
                        blue: 0x60,
                        alpha: 0x80,
                    },
                )
                .unwrap();
        }
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn repeated_translucent_gpu_frames_build_on_the_surface_as_the_cpu_does() {
        const TEST: &str = "repeated_translucent_gpu_frames_build_on_the_surface_as_the_cpu_does";
        let _guard = DISPLAY_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some((conn, screen_number)) = open_display(TEST) else {
            return;
        };
        let executor = match WgpuExecutor::new_headless() {
            Ok(executor) => executor,
            Err(error) => {
                not_run(TEST, &format!("no wgpu adapter: {error}"));
                return;
            }
        };
        let scale = Scale::new(1).unwrap();
        let (width, height) = (40, 30);
        // The CPU reference: two paints onto one persistent surface.
        // Start from opaque white, so the window (which is opaque) can show it.
        let reference = RasterSurface::new(width, height, scale).unwrap();
        reference.clear(Color::WHITE).unwrap();
        let mut app = TranslucentApp;
        app.paint(&reference);
        app.paint(&reference);
        let size = (reference.device_width(), reference.device_height());
        let window = map_test_window(&conn, screen_number, size.0 as u16, size.1 as u16).unwrap();
        let upload = window.upload(&conn);
        let mut presenter = Presenter::new();
        let mut scratch = Vec::new();
        let mut gpu = GpuPaint::Ready(Box::new(executor));
        let mut surface = RasterSurface::new(width, height, scale).unwrap();
        surface.clear(Color::WHITE).unwrap();

        for _ in 0..2 {
            let on_gpu = present_gpu_frame(
                &mut app,
                &upload,
                &mut presenter,
                &mut gpu,
                &mut surface,
                &mut scratch,
            )
            .unwrap();
            assert!(on_gpu, "a ready window presents its frame on the GPU");
        }
        assert!(matches!(gpu, GpuPaint::Ready(_)));
        assert_eq!(
            &*surface.data(),
            &*reference.data(),
            "the GPU surface after two translucent paints matches the CPU reference"
        );
        assert_window_shows(
            &conn,
            &window,
            size,
            &reference.data(),
            "repeated translucent GPU frames",
        );

        conn.destroy_window(window.window).unwrap();
        conn.sync().unwrap();
    }
}
