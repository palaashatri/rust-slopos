//! SLOPOS Dock: pinned and running applications along the bottom edge.
//!
//! Click a tile to start the application or bring its window forward; click
//! again to cycle through its windows. Middle-click starts another instance.
//! Pins live in `~/.config/slopos-i/dock-pins`.
//!
//! Auto-hide slides the Dock out of view until the pointer reaches the
//! bottom edge. Turn it on from the Dock's right-click menu or with
//! `slopos-dock --autohide on|off`; the setting lives in
//! `~/.config/slopos-i/dock.conf`.

mod autohide;
mod keys;
mod model;
mod pins;
mod preview;
mod slide;
mod thumbs;
mod windows;

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use autohide::{AutoHide, Effect, HIDE_DELAY, REVEAL_STRIP};
use model::{Action, Item};
use slopos_core::desktop_entry::{scan_desktop_apps, DesktopApp};
use slopos_core::dock_prefs as prefs;
use slopos_ui::animation::MotionPreference;
use slopos_ui::contrast::contrast_ratio;
use slopos_ui::controls::menu::{Menu, MenuItem, MenuOutcome};
use slopos_ui::event::{AccessibilityRequest, Event, PointerButton};
use slopos_ui::foundation::color::Color;
use slopos_ui::foundation::geometry::Rect;
use slopos_ui::icons::IconLookup;
use slopos_ui::image::Image;
use slopos_ui::platform::{self, App, Control, Edge, WindowKind, WindowOptions};
use slopos_ui::render::RasterSurface;
use slopos_ui::text::{measure, Font};
use slopos_ui::theme::Palette;
use std::fs::File;
use std::io::Read;
use std::os::unix::io::FromRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread;
use windows::Snapshot;

/// Set by SIGUSR1, which `slopos-dock --autohide` sends to a running Dock after
/// it saves the preference. The Dock re-reads the saved value when it wakes.
static RELOAD_AUTOHIDE: AtomicBool = AtomicBool::new(false);
/// Write end of the self-pipe that turns the signal into a platform wake-up.
static RELOAD_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_reload_signal(_signal: libc::c_int) {
    RELOAD_AUTOHIDE.store(true, Ordering::SeqCst);
    let fd = RELOAD_PIPE.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe and the buffer is static.
        unsafe {
            libc::write(fd, [1u8].as_ptr().cast(), 1);
        }
    }
}

/// Install the SIGUSR1 handler and return the read end of its pipe, or `None`
/// when the pipe cannot be made (the Dock then keeps the setting it started with).
fn install_reload_signal() -> Option<File> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe(2) fills the two-element array it is given.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: fcntl(2) on a descriptor we just created. Non-blocking, so a full
    // pipe makes the handler drop the byte instead of blocking the signal.
    unsafe {
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    RELOAD_PIPE.store(fds[1], Ordering::SeqCst);
    // SAFETY: the handler only touches atomics and write(2).
    unsafe {
        libc::signal(
            libc::SIGUSR1,
            on_reload_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
        // SAFETY: fds[0] is a fresh descriptor owned by nothing else.
        Some(File::from_raw_fd(fds[0]))
    }
}

const APP_ID: &str = "slopos-dock";
const ICON: u32 = 40;
const TILE: u32 = 52;
const PADDING: u32 = 6;
const INDICATOR: u32 = 6;
const HEIGHT: u32 = PADDING + TILE + INDICATOR + 2;
/// Gap between pinned and unpinned (running-only) tiles.
const SEPARATOR: u32 = 9;

/// The amber dot of a tile that asks for attention. It is a state signal, not
/// a theme surface, so it is the one fixed colour the Dock paints.
const ATTENTION: Color = rgb(0xd0, 0x70, 0x00);

/// The Dock's paint colours for one palette. Every surface comes from a role,
/// so a dark theme gets a dark Dock (AGENTS.md: components read roles, never
/// primitives).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tones {
    /// The panel and popup background (`surface`).
    body: Color,
    /// The raised highlight line and the reveal strip (`bevel_light`).
    light: Color,
    /// The shadow edge and the preview cells (`bevel_shadow`).
    shadow: Color,
    /// Frames and tile outlines (`border`).
    outline: Color,
    /// Labels and the running-window dots (`ink`).
    ink: Color,
    /// The placeholder icon's face (`content`).
    content: Color,
    /// Text on a preview cell, whichever of `ink` or `content` reads better.
    on_shadow: Color,
    /// A hovered tile or preview, a step from `surface` toward `bevel_shadow`.
    hover_tile: Color,
    /// A pressed tile, a further step toward `bevel_shadow`.
    active_tile: Color,
}

/// `from` moved `numerator / denominator` of the way toward `to`, per channel,
/// rounded to the nearest value. Integer maths only.
fn toward(from: Color, to: Color, numerator: u32, denominator: u32) -> Color {
    let step = |a: u8, b: u8| {
        let (a, b) = (u32::from(a), u32::from(b));
        let mixed = a * (denominator - numerator) + b * numerator + denominator / 2;
        (mixed / denominator) as u8
    };
    Color {
        red: step(from.red, to.red),
        green: step(from.green, to.green),
        blue: step(from.blue, to.blue),
        alpha: 0xff,
    }
}

fn tones_for(roles: &Palette) -> Tones {
    let on_shadow = if contrast_ratio(roles.ink, roles.bevel_shadow)
        >= contrast_ratio(roles.content, roles.bevel_shadow)
    {
        roles.ink
    } else {
        roles.content
    };
    Tones {
        body: roles.surface,
        light: roles.bevel_light,
        shadow: roles.bevel_shadow,
        outline: roles.border,
        ink: roles.ink,
        content: roles.content,
        on_shadow,
        hover_tile: toward(roles.surface, roles.bevel_shadow, 1, 5),
        active_tile: toward(roles.surface, roles.bevel_shadow, 2, 5),
    }
}

/// The Dock's colours for the theme the process is using now.
fn tones() -> Tones {
    tones_for(slopos_ui::theme::palette())
}

const fn rgb(red: u8, green: u8, blue: u8) -> Color {
    Color {
        red,
        green,
        blue,
        alpha: 0xff,
    }
}

const ROOT_NODE: u64 = 1;
/// The right-click menu's popup.
const MENU_POPUP: u64 = 1;
/// The window previews' popup.
const PREVIEW_POPUP: u64 = 3;
/// The name label that holds the keyboard while the Dock is navigated by key.
const KEY_POPUP: u64 = 4;
/// X keysym of F3: Ctrl+F3 moves the keyboard focus to the Dock.
const XK_F3: u32 = 0xffc0;
/// The menu's accessibility id. Its items are derived from it, so it must not
/// be the root (1) or a tile (100 and up).
const MENU_NODE: u64 = 2;
/// The auto-hide checkbox, always in the tree, so an assistive technology can
/// change the setting without a pointer.
const AUTO_HIDE_NODE: u64 = 3;
/// The open window previews' group. Its thumbnails are `(PREVIEW_NODE << 32) | (n + 1)`.
const PREVIEW_NODE: u64 = 4;
const FIRST_TILE_NODE: u64 = 100;

struct Dock {
    catalog: Vec<DesktopApp>,
    pins: Vec<DesktopApp>,
    snapshot: Snapshot,
    items: Vec<Item>,
    updates: Receiver<Snapshot>,
    icons: IconLookup,
    /// Icons by name, at the current scale.
    icon_cache: HashMap<String, Option<Image>>,
    scale: u32,
    hovered: Option<usize>,
    pressed: Option<(usize, PointerButton)>,
    screen: (u32, u32),
    font: Font,
    auto: AutoHide,
    menu: Menu,
    hover: preview::Hover,
    /// The open window previews, if any.
    preview: Option<Preview>,
    /// Thumbnail pictures by window id; `None` while loading or unavailable.
    thumb_images: HashMap<u32, Option<Image>>,
    thumbs: Option<thumbs::Requests>,
    /// Keyboard navigation, while it is active.
    nav: Option<keys::Navigator>,
    /// Full motion, or reduced (the Dock then jumps instead of sliding).
    motion: MotionPreference,
    /// Read the saved choice before each slide, so Control Panels applies at
    /// once. Off in tests, which set `motion` themselves.
    motion_from_user: bool,
    /// The slide in progress, with when it began.
    sliding: Option<(slide::Slide, Instant)>,
    /// Where the Dock's top edge is now, in screen pixels.
    top: i32,
}

/// The windows shown in the previews popover, top-most first.
struct Preview {
    tile: usize,
    windows: Vec<model::Window>,
    layout: preview::Layout,
    hovered: Option<usize>,
}

impl Dock {
    fn new(updates: Receiver<Snapshot>, screen: (u32, u32), autohide: bool) -> Self {
        let catalog = scan_desktop_apps();
        let pins = pins::load(&catalog);
        let mut dock = Self {
            catalog,
            pins,
            snapshot: Snapshot::default(),
            items: Vec::new(),
            updates,
            icons: IconLookup::from_environment(),
            icon_cache: HashMap::new(),
            scale: 1,
            hovered: None,
            pressed: None,
            screen,
            font: Font::system(18.0).bold(),
            auto: AutoHide::new(autohide),
            menu: Menu::new(MENU_NODE, Vec::new()),
            hover: preview::Hover::new(),
            preview: None,
            thumb_images: HashMap::new(),
            thumbs: None,
            nav: None,
            motion: if slopos_core::motion::reduced_for_user() {
                MotionPreference::Reduced
            } else {
                MotionPreference::Full
            },
            motion_from_user: true,
            sliding: None,
            top: 0,
        };
        dock.top = dock.current_geometry().y;
        dock.rebuild();
        dock
    }

    fn rebuild(&mut self) {
        self.items = model::build_items(&self.pins, &self.snapshot.windows, &self.catalog);
        if self.hovered.is_some_and(|index| index >= self.items.len()) {
            self.hovered = None;
        }
    }

    fn width(&self) -> u32 {
        let separator = if self.has_separator() { SEPARATOR } else { 0 };
        2 * PADDING + TILE * self.items.len().max(1) as u32 + separator
    }

    fn has_separator(&self) -> bool {
        self.items.iter().any(|item| item.pinned) && self.items.iter().any(|item| !item.pinned)
    }

    /// Where the Dock is shown now: its whole height, or only the reveal strip
    /// while auto-hide has it out of view.
    fn current_geometry(&self) -> Rect {
        if self.auto.hidden() {
            self.hidden_geometry()
        } else {
            self.geometry()
        }
    }

    fn hidden_geometry(&self) -> Rect {
        Rect {
            y: self.screen.1.saturating_sub(REVEAL_STRIP) as i32,
            height: REVEAL_STRIP,
            ..self.geometry()
        }
    }

    /// The space the Dock reserves on its edge right now.
    fn strut(&self) -> u32 {
        if self.auto.hidden() {
            0
        } else {
            HEIGHT
        }
    }

    /// Centred on the bottom edge of the screen.
    fn geometry(&self) -> Rect {
        let width = self.width();
        Rect {
            x: (self.screen.0.saturating_sub(width) / 2) as i32,
            y: self.screen.1.saturating_sub(HEIGHT) as i32,
            width,
            height: HEIGHT,
        }
    }

    fn tile_bounds(&self, index: usize) -> Rect {
        let pinned = self.items.iter().take_while(|item| item.pinned).count();
        let separator = if self.has_separator() && index >= pinned {
            SEPARATOR
        } else {
            0
        };
        Rect {
            x: (PADDING + separator + TILE * index as u32) as i32,
            y: PADDING as i32,
            width: TILE,
            height: TILE,
        }
    }

    fn tile_at(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.items.len()).find(|index| self.tile_bounds(*index).contains(x, y))
    }

    fn perform(&self, action: Action) {
        let result = match action {
            Action::Launch(argv) => {
                let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
                slopos_core::process::launch(&argv[0], &args).map(|_| ())
            }
            Action::Activate(window) => windows::activate(window),
            Action::Nothing => Ok(()),
        };
        if let Err(error) = result {
            log::warn!("Dock action failed: {error}");
        }
    }

    fn icon(&mut self, name: &str) -> Option<Image> {
        if !self.icon_cache.contains_key(name) {
            let image = self.icons.load(name, ICON, self.scale).or_else(|| {
                self.icons
                    .load("application-x-executable", ICON, self.scale)
            });
            self.icon_cache.insert(name.to_owned(), image);
        }
        self.icon_cache.get(name).cloned().flatten()
    }

    /// Carry out what auto-hide decided: move, reserve or release the edge,
    /// or arm the hide timer.
    fn apply(&mut self, effect: Effect, control: &mut Control) {
        if effect != Effect::None {
            log::debug!("dock auto-hide: {effect:?}");
        }
        match effect {
            Effect::None => {}
            Effect::Reveal => {
                control.set_strut(HEIGHT);
                self.slide_to(self.geometry().y, control);
            }
            Effect::Hide => {
                control.set_strut(0);
                self.slide_to(self.hidden_geometry().y, control);
            }
            Effect::ScheduleHide(id) => control.start_timer(HIDE_DELAY, id),
        }
    }

    /// Move the Dock's top edge to `target`: a short slide, or at once with
    /// reduced motion. The window is as tall as the Dock while it moves and
    /// shrinks to the reveal strip only after sliding out of view.
    fn slide_to(&mut self, target: i32, control: &mut Control) {
        let from = self.top;
        self.sliding = None;
        if self.motion_from_user {
            self.motion = if slopos_core::motion::reduced_for_user() {
                MotionPreference::Reduced
            } else {
                MotionPreference::Full
            };
        }
        if self.motion == MotionPreference::Reduced || from == target {
            self.top = target;
            control.set_geometry(self.current_geometry());
            control.request_redraw();
            return;
        }
        self.sliding = Some((slide::Slide::new(from, target), Instant::now()));
        self.slide_frame(Duration::ZERO, control);
    }

    /// One frame of the running slide, `elapsed` after it began. Asks for the
    /// next frame only while the slide has further to go.
    fn slide_frame(&mut self, elapsed: Duration, control: &mut Control) {
        let Some((slide, _)) = self.sliding else {
            return;
        };
        let (top, done) = slide.sample(elapsed, self.motion);
        self.top = top;
        if done {
            self.sliding = None;
            control.set_geometry(self.current_geometry());
        } else {
            control.set_geometry(Rect {
                y: top,
                ..self.geometry()
            });
            control.start_timer(slide::FRAME, slide::TIMER);
        }
        control.request_redraw();
    }

    fn open_menu(&mut self, x: i32, control: &mut Control) {
        self.menu.items = vec![
            MenuItem::new("Automatically Hide and Show the Dock").checked(self.auto.enabled())
        ];
        let (width, height) = self.menu.size();
        let size = (width + 2, height + 2);
        self.menu.open_at(0, 0, size);
        // Above the Dock, at the pointer; the platform keeps it on screen.
        control.open_popup(
            MENU_POPUP,
            Rect {
                x,
                y: -(size.1 as i32) - 4,
                width: size.0,
                height: size.1,
            },
            true,
        );
        let effect = self.auto.hold(true);
        self.apply(effect, control);
    }

    fn close_menu(&mut self, control: &mut Control) {
        self.menu.close();
        control.close_popup(MENU_POPUP);
        let effect = self.auto.hold(false);
        self.apply(effect, control);
    }

    /// Apply an auto-hide value that was saved by another process. The value is
    /// already on disk, so this does not write it again.
    fn apply_saved_autohide(&mut self, on: bool, control: &mut Control) {
        if on == self.auto.enabled() {
            return;
        }
        let effect = self.auto.set_enabled(on);
        self.apply(effect, control);
        // An open menu shows the checkbox it was opened with; update it too.
        if self.menu.is_open() {
            self.menu.items =
                vec![MenuItem::new("Automatically Hide and Show the Dock").checked(on)];
        }
        control.request_redraw();
    }

    fn set_autohide(&mut self, on: bool, control: &mut Control) {
        let effect = self.auto.set_enabled(on);
        self.apply(effect, control);
        if let Err(error) = prefs::save_autohide(on) {
            log::warn!("Dock cannot save its auto-hide setting: {error}");
        }
        control.request_redraw();
    }

    fn handle_menu(&mut self, event: &Event, control: &mut Control) {
        match self.menu.handle(event) {
            MenuOutcome::Chosen(_) => {
                self.close_menu(control);
                let on = !self.auto.enabled();
                self.set_autohide(on, control);
            }
            MenuOutcome::Dismissed => self.close_menu(control),
            MenuOutcome::Changed => control.request_redraw(),
            MenuOutcome::Ignored | MenuOutcome::Neighbour(_) => {}
        }
    }

    // ---- Keyboard ------------------------------------------------------

    /// The tile that has the keyboard focus, if any.
    fn focused_tile(&self) -> Option<usize> {
        self.nav.map(|nav| match nav.focus {
            keys::Focus::Tile(tile) | keys::Focus::Preview { tile, .. } => tile,
        })
    }

    /// Ctrl+F3: reveal the Dock and take the keyboard. Starts on the active
    /// tile, or the first.
    fn enter_keyboard(&mut self, control: &mut Control) {
        if self.items.is_empty() || self.nav.is_some() {
            return;
        }
        if self.menu.is_open() {
            self.close_menu(control);
        }
        self.dismiss_preview(control);
        let active = self.snapshot.active;
        let start = self
            .items
            .iter()
            .position(|item| item.is_active(active))
            .unwrap_or(0);
        self.nav = Some(keys::Navigator::at(start));
        let effect = self.auto.show();
        self.apply(effect, control);
        let effect = self.auto.hold(true);
        self.apply(effect, control);
        self.place_key_label(control);
        control.request_redraw();
    }

    fn leave_keyboard(&mut self, control: &mut Control) {
        if self.nav.take().is_none() {
            return;
        }
        self.dismiss_preview(control);
        control.close_popup(KEY_POPUP);
        if !self.menu.is_open() {
            let effect = self.auto.hold(false);
            self.apply(effect, control);
        }
        control.request_redraw();
    }

    /// The label above the focused tile; it is also the popup that holds the
    /// keyboard grab.
    fn place_key_label(&mut self, control: &mut Control) {
        let Some(tile) = self.focused_tile() else {
            return;
        };
        let (width, height) = self.key_label_size(tile);
        let bounds = self.tile_bounds(tile);
        control.open_popup(
            KEY_POPUP,
            Rect {
                x: bounds.x + TILE as i32 / 2 - width as i32 / 2,
                y: -(height as i32) - 4,
                width,
                height,
            },
            true,
        );
    }

    fn key_label_size(&self, tile: usize) -> (u32, u32) {
        let text = self.items.get(tile).map_or("", Item::name);
        let extent = measure(text, &self.label_font());
        (
            extent.width.ceil() as u32 + 16,
            extent.height.ceil() as u32 + 8,
        )
    }

    fn label_font(&self) -> Font {
        Font::system(13.0)
    }

    fn paint_key_label(&self, surface: &RasterSurface) {
        let t = tones();
        let Some(tile) = self.focused_tile() else {
            return;
        };
        let (width, height) = (surface.logical_width(), surface.logical_height());
        let _ = surface.clear(t.body);
        let _ = surface.stroke_rect(
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            t.outline,
        );
        let text = self.items.get(tile).map_or("", Item::name);
        let _ = surface.draw_text(text, 8, 4, &self.label_font(), t.ink);
    }

    fn handle_key_popup(&mut self, event: &Event, control: &mut Control) {
        let Event::KeyPressed { key, modifiers } = event else {
            // A press outside the label, on the Dock or elsewhere, ends it.
            if matches!(event, Event::PointerPressed { .. }) {
                self.leave_keyboard(control);
            }
            return;
        };
        let Some(mut nav) = self.nav else {
            return;
        };
        let outcome = nav.key(key.clone(), *modifiers, &*self);
        self.nav = Some(nav);
        match outcome {
            keys::Outcome::Ignored => {}
            keys::Outcome::Moved => {
                self.show_keyboard_focus(control);
            }
            keys::Outcome::Leave => self.leave_keyboard(control),
            keys::Outcome::Activate(tile) => {
                if let Some(item) = self.items.get(tile) {
                    let action = model::click(item, self.snapshot.active);
                    self.leave_keyboard(control);
                    self.perform(action);
                }
            }
            keys::Outcome::OpenPreview(tile) => {
                self.show_preview(tile, control);
                self.show_keyboard_focus(control);
            }
            keys::Outcome::ClosePreview => {
                self.dismiss_preview(control);
                control.request_redraw();
            }
            keys::Outcome::ActivateWindow { tile, window } => {
                if let Some(id) = self.preview_window(tile, window) {
                    self.leave_keyboard(control);
                    if let Err(error) = windows::activate(id) {
                        log::warn!("Dock cannot reach window {id}: {error}");
                    }
                }
            }
            keys::Outcome::CloseWindow { tile, window } => {
                if let Some(id) = self.preview_window(tile, window) {
                    self.leave_keyboard(control);
                    if let Err(error) = windows::close(id) {
                        log::warn!("Dock cannot close window {id}: {error}");
                    }
                }
            }
            keys::Outcome::Menu(tile) => {
                let x = self.tile_bounds(tile).x + TILE as i32 / 2;
                self.leave_keyboard(control);
                self.open_menu(x, control);
            }
        }
    }

    /// Mirror the keyboard focus into what is drawn: the label follows the
    /// tile, the previews highlight the focused thumbnail.
    fn show_keyboard_focus(&mut self, control: &mut Control) {
        let Some(nav) = self.nav else {
            return;
        };
        match nav.focus {
            keys::Focus::Tile(_) => self.place_key_label(control),
            keys::Focus::Preview { window, .. } => {
                if let Some(preview) = &mut self.preview {
                    preview.hovered = Some(window);
                }
            }
        }
        control.request_redraw();
    }

    /// The window id of thumbnail `window` of `tile`'s open previews.
    fn preview_window(&self, tile: usize, window: usize) -> Option<u32> {
        let preview = self.preview.as_ref().filter(|p| p.tile == tile)?;
        preview.windows.get(window).map(|w| w.id)
    }

    fn apply_preview(&mut self, effect: preview::Effect, control: &mut Control) {
        match effect {
            preview::Effect::None => {}
            preview::Effect::Schedule(delay, id) => control.start_timer(delay, id),
            preview::Effect::Show(tile) => self.show_preview(tile, control),
            preview::Effect::Hide => self.hide_preview(control),
        }
    }

    /// Opens (or moves) the previews popover above `tile`.
    fn show_preview(&mut self, tile: usize, control: &mut Control) {
        let Some(item) = self.items.get(tile) else {
            return;
        };
        // Top-most window first.
        let windows: Vec<model::Window> = item
            .windows
            .iter()
            .rev()
            .take(preview::MAX_THUMBNAILS)
            .cloned()
            .collect();
        if windows.is_empty() {
            return;
        }
        let layout = preview::layout_within(windows.len(), self.screen.0.saturating_sub(8));
        let tile_rect = self.tile_bounds(tile);
        let rect = Rect {
            x: tile_rect.x + TILE as i32 / 2 - layout.size.0 as i32 / 2,
            y: -(layout.size.1 as i32) - 4,
            width: layout.size.0,
            height: layout.size.1,
        };
        if self.preview.is_none() {
            let effect = self.auto.hold(true);
            self.apply(effect, control);
        }
        if let Some(requests) = &self.thumbs {
            let bounds = (preview::THUMB.0 * self.scale, preview::THUMB.1 * self.scale);
            requests.ask(windows.iter().map(|window| window.id).collect(), bounds);
        }
        // Pictures from an earlier showing are replaced when the new ones land.
        self.thumb_images
            .retain(|id, _| windows.iter().any(|w| w.id == *id));
        self.preview = Some(Preview {
            tile,
            windows,
            layout,
            hovered: None,
        });
        control.open_popup(PREVIEW_POPUP, rect, false);
        control.request_redraw();
    }

    fn hide_preview(&mut self, control: &mut Control) {
        if self.preview.take().is_none() {
            return;
        }
        control.close_popup(PREVIEW_POPUP);
        self.thumb_images.clear();
        // Keyboard mode keeps its own hold until `leave_keyboard`.
        if !self.menu.is_open() && self.nav.is_none() {
            let effect = self.auto.hold(false);
            self.apply(effect, control);
        }
    }

    /// Closes the previews at once and forgets any pending open or close.
    fn dismiss_preview(&mut self, control: &mut Control) {
        let effect = self.hover.dismiss();
        self.apply_preview(effect, control);
        self.hide_preview(control);
    }

    /// Pictures that the thumbnail worker has finished.
    fn collect_thumbs(&mut self) -> bool {
        let Some(requests) = &self.thumbs else {
            return false;
        };
        let mut changed = false;
        for (window, thumb) in requests.collect() {
            let shown = self
                .preview
                .as_ref()
                .is_some_and(|preview| preview.windows.iter().any(|w| w.id == window));
            if !shown {
                continue;
            }
            let image = thumb.and_then(|t| Image::from_rgba(t.width, t.height, t.rgba).ok());
            self.thumb_images.insert(window, image);
            changed = true;
        }
        changed
    }

    fn handle_preview_popup(&mut self, event: &Event, control: &mut Control) {
        // Any pointer activity in the popover means the pointer is in it, even
        // when it arrived without moving (the toolkit sends no enter event).
        if !matches!(event, Event::PointerLeft) {
            let effect = self.hover.popup_entered();
            self.apply_preview(effect, control);
        }
        match event {
            Event::PointerMoved { x, y } => {
                let effect = self.hover.popup_entered();
                self.apply_preview(effect, control);
                if let Some(preview) = &mut self.preview {
                    let hovered = preview::hit(&preview.layout, *x, *y);
                    if hovered != preview.hovered {
                        preview.hovered = hovered;
                        control.request_redraw();
                    }
                }
            }
            Event::PointerLeft => {
                let effect = self.hover.popup_left();
                self.apply_preview(effect, control);
                if let Some(preview) = &mut self.preview {
                    if preview.hovered.take().is_some() {
                        control.request_redraw();
                    }
                }
            }
            Event::PointerReleased { x, y, button } => {
                let target = self.preview.as_ref().and_then(|preview| {
                    preview::hit(&preview.layout, *x, *y).map(|i| preview.windows[i].id)
                });
                let Some(window) = target else { return };
                let result = match button {
                    PointerButton::Primary => windows::activate(window),
                    PointerButton::Middle => windows::close(window),
                    _ => return,
                };
                if let Err(error) = result {
                    log::warn!("Dock cannot reach window {window}: {error}");
                }
                self.dismiss_preview(control);
            }
            _ => {}
        }
    }

    fn paint_preview(&self, surface: &RasterSurface) {
        let t = tones();
        let Some(preview) = &self.preview else { return };
        let width = surface.logical_width();
        let height = surface.logical_height();
        let _ = surface.clear(t.body);
        let _ = surface.stroke_rect(
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            t.outline,
        );
        let font = Font::system(12.0);
        for (index, (window, cell)) in preview
            .windows
            .iter()
            .zip(&preview.layout.cells)
            .enumerate()
        {
            if preview.hovered == Some(index) {
                let _ = surface.fill_rect(
                    Rect {
                        x: cell.x - 4,
                        y: cell.y - 4,
                        width: cell.width + 8,
                        height: cell.height + preview::TITLE_HEIGHT + 8,
                    },
                    t.hover_tile,
                );
            }
            let _ = surface.fill_rect(*cell, t.shadow);
            match self.thumb_images.get(&window.id) {
                Some(Some(image)) => {
                    let (iw, ih) = (image.width() / self.scale, image.height() / self.scale);
                    let x = cell.x + (cell.width as i32 - iw as i32) / 2;
                    let y = cell.y + (cell.height as i32 - ih as i32) / 2;
                    let _ = surface.draw_image_scaled(image, x, y, iw, ih);
                }
                other => {
                    let text = if other.is_none() {
                        "Loading..."
                    } else {
                        "No preview"
                    };
                    let _ = surface.draw_text(text, cell.x + 8, cell.y + 8, &font, t.on_shadow);
                }
            }
            let title = preview::fit_text(&window.title, &font, cell.width);
            let _ = surface.draw_text(
                &title,
                cell.x,
                cell.y + cell.height as i32 + 3,
                &font,
                t.ink,
            );
        }
    }

    fn apply_updates(&mut self, control: &mut Control) {
        if RELOAD_AUTOHIDE.swap(false, Ordering::SeqCst) {
            let saved = prefs::autohide();
            self.apply_saved_autohide(saved, control);
        }
        if self.collect_thumbs() {
            control.request_redraw();
        }
        let mut latest = None;
        while let Ok(snapshot) = self.updates.try_recv() {
            latest = Some(snapshot);
        }
        let Some(snapshot) = latest else { return };
        let had = self.items.len();
        let had_separator = self.has_separator();
        // The focused tile keeps its application when an earlier tile goes.
        let focused = self.nav.and_then(|nav| match nav.focus {
            keys::Focus::Tile(tile) | keys::Focus::Preview { tile, .. } => self
                .items
                .get(tile)
                .map(|item| (item.identity().to_owned(), tile)),
        });
        self.snapshot = snapshot;
        self.rebuild();
        if let (Some((identity, old)), Some(nav)) = (focused, self.nav.as_mut()) {
            if let Some(now) = self.items.iter().position(|i| i.identity() == identity) {
                if now != old {
                    nav.focus = keys::Focus::Tile(now);
                }
            }
        }
        // Previews of windows that are gone, or of a tile that moved, close.
        let stale = self.preview.as_ref().is_some_and(|preview| {
            let current: Vec<u32> = self
                .items
                .get(preview.tile)
                .map(|item| {
                    item.windows
                        .iter()
                        .rev()
                        .take(preview::MAX_THUMBNAILS)
                        .map(|w| w.id)
                        .collect()
                })
                .unwrap_or_default();
            current != preview.windows.iter().map(|w| w.id).collect::<Vec<_>>()
        });
        if stale {
            self.dismiss_preview(control);
        }
        if self.items.len() != had || self.has_separator() != had_separator {
            control.set_geometry(self.current_geometry());
        }
        if let Some(mut nav) = self.nav {
            if stale {
                if let keys::Focus::Preview { tile, .. } = nav.focus {
                    nav.focus = keys::Focus::Tile(tile);
                }
            }
            if nav.reconcile(&*self) {
                self.nav = Some(nav);
                self.place_key_label(control);
            } else {
                self.leave_keyboard(control);
            }
        }
        control.request_redraw();
    }
}

impl keys::Layout for Dock {
    fn tiles(&self) -> usize {
        self.items.len()
    }

    fn previews(&self, tile: usize) -> usize {
        self.items
            .get(tile)
            .map_or(0, |item| item.windows.len().min(preview::MAX_THUMBNAILS))
    }
}

impl App for Dock {
    fn event(&mut self, event: &Event, control: &mut Control) {
        if let Some(scale) = control.scale() {
            if scale.factor() != self.scale {
                self.scale = scale.factor();
                self.icon_cache.clear();
            }
        }
        match event {
            Event::Wake => self.apply_updates(control),
            Event::CloseRequested => control.quit(),
            Event::PointerMoved { x, y } => {
                let effect = self.auto.pointer_moved();
                self.apply(effect, control);
                let hovered = self.tile_at(*x, *y);
                if hovered != self.hovered {
                    self.hovered = hovered;
                    control.request_redraw();
                }
                // While the keyboard drives the Dock, the pointer drifting
                // over another tile must not swap the open preview out from
                // under the focused thumbnail.
                if self.nav.is_none() {
                    let effect = match hovered {
                        Some(tile) => {
                            let windows = !self.items[tile].windows.is_empty();
                            self.hover.tile_entered(tile, windows)
                        }
                        None => self.hover.tile_left(),
                    };
                    self.apply_preview(effect, control);
                }
            }
            Event::PointerLeft => {
                let effect = self.auto.pointer_left();
                self.apply(effect, control);
                let effect = self.hover.tile_left();
                self.apply_preview(effect, control);
                if self.hovered.take().is_some() || self.pressed.take().is_some() {
                    control.request_redraw();
                }
            }
            Event::PointerPressed { x, y, button } => {
                // A press on the reveal strip shows the Dock first.
                let effect = self.auto.pointer_moved();
                self.apply(effect, control);
                self.leave_keyboard(control);
                self.dismiss_preview(control);
                if self.menu.is_open() {
                    // A press on the Dock dismisses its menu, as one anywhere else does.
                    self.close_menu(control);
                    return;
                }
                if *button == PointerButton::Secondary {
                    self.open_menu(*x, control);
                    return;
                }
                if let Some(index) = self.tile_at(*x, *y) {
                    self.pressed = Some((index, *button));
                    control.request_redraw();
                }
            }
            Event::Timer(id) if *id == slide::TIMER => {
                if let Some((_, started)) = self.sliding {
                    self.slide_frame(started.elapsed(), control);
                }
            }
            Event::Timer(id) if *id >= preview::TIMER_BASE => {
                let effect = self.hover.timer(*id);
                self.apply_preview(effect, control);
            }
            Event::Timer(id) => {
                let effect = self.auto.timer(*id);
                self.apply(effect, control);
            }
            Event::GlobalKey { keysym, modifiers } if *keysym == XK_F3 && modifiers.control => {
                self.enter_keyboard(control);
            }
            Event::Popup { id, event } if *id == KEY_POPUP => {
                self.handle_key_popup(event, control);
            }
            Event::Popup { id, event } if *id == PREVIEW_POPUP => {
                self.handle_preview_popup(event, control);
            }
            Event::Popup { id, event } if *id == MENU_POPUP => {
                self.handle_menu(event, control);
            }
            Event::PointerReleased { x, y, button } => {
                let pressed = self.pressed.take();
                control.request_redraw();
                let Some((index, pressed_button)) = pressed else {
                    return;
                };
                if pressed_button != *button || self.tile_at(*x, *y) != Some(index) {
                    return;
                }
                let item = &self.items[index];
                let action = match button {
                    PointerButton::Primary => model::click(item, self.snapshot.active),
                    PointerButton::Middle => model::launch(item),
                    _ => Action::Nothing,
                };
                self.perform(action);
            }
            Event::Accessibility(AccessibilityRequest::Click(id)) if *id == AUTO_HIDE_NODE => {
                let on = !self.auto.enabled();
                self.set_autohide(on, control);
            }
            Event::Accessibility(AccessibilityRequest::Click(id)) if id >> 32 == PREVIEW_NODE => {
                let index = (id & 0xffff_ffff).checked_sub(1).map(|n| n as usize);
                let target = self.preview.as_ref().and_then(|preview| {
                    index
                        .and_then(|i| preview.windows.get(i))
                        .map(|window| window.id)
                });
                if let Some(window) = target {
                    if let Err(error) = windows::activate(window) {
                        log::warn!("Dock cannot reach window {window}: {error}");
                    }
                    self.leave_keyboard(control);
                    self.dismiss_preview(control);
                }
            }
            Event::Accessibility(AccessibilityRequest::Click(id)) => {
                let index = id.checked_sub(FIRST_TILE_NODE).map(|index| index as usize);
                if let Some(item) = index.and_then(|index| self.items.get(index)) {
                    self.perform(model::click(item, self.snapshot.active));
                }
            }
            _ => {}
        }
    }

    fn paint_popup(&mut self, id: u64, surface: &RasterSurface) {
        if id == MENU_POPUP {
            let _ = self.menu.paint(surface);
        } else if id == KEY_POPUP {
            self.paint_key_label(surface);
        } else if id == PREVIEW_POPUP {
            self.paint_preview(surface);
        }
    }

    fn paint(&mut self, surface: &RasterSurface) {
        let t = tones();
        if self.auto.hidden() && self.sliding.is_none() {
            // The reveal strip: a light line along the Dock's edge.
            let _ = surface.clear(t.body);
            let _ = surface.fill_rect(
                Rect {
                    x: 0,
                    y: 0,
                    width: surface.logical_width(),
                    height: 1,
                },
                t.light,
            );
            return;
        }
        let width = surface.logical_width();
        let height = surface.logical_height();
        let _ = surface.clear(t.body);
        // Raised Platinum panel: black frame, white top-left, grey bottom-right.
        let line = |x: i32, y: i32, w: u32, h: u32, color: Color| {
            let _ = surface.fill_rect(
                Rect {
                    x,
                    y,
                    width: w,
                    height: h,
                },
                color,
            );
        };
        let _ = surface.stroke_rect(
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            t.outline,
        );
        line(1, 1, width - 2, 1, t.light);
        line(1, 1, 1, height - 2, t.light);
        line(1, height as i32 - 2, width - 2, 1, t.shadow);
        line(width as i32 - 2, 1, 1, height - 2, t.shadow);

        if self.has_separator() {
            let pinned = self.items.iter().take_while(|item| item.pinned).count();
            let x = self.tile_bounds(pinned).x - SEPARATOR as i32 / 2 - 1;
            line(x, PADDING as i32 + 6, 1, TILE - 12, t.shadow);
            line(x + 1, PADDING as i32 + 6, 1, TILE - 12, t.light);
        }

        let active = self.snapshot.active;
        for index in 0..self.items.len() {
            let bounds = self.tile_bounds(index);
            let item = self.items[index].clone();
            let pressed = self.pressed.is_some_and(|(pressed, _)| pressed == index)
                && self.hovered == Some(index);
            if pressed || item.is_active(active) {
                line(
                    bounds.x + 2,
                    bounds.y,
                    bounds.width - 4,
                    bounds.height,
                    t.active_tile,
                );
                line(bounds.x + 2, bounds.y, bounds.width - 4, 1, t.shadow);
                line(bounds.x + 2, bounds.y, 1, bounds.height, t.shadow);
            } else if self.hovered == Some(index) {
                line(
                    bounds.x + 2,
                    bounds.y,
                    bounds.width - 4,
                    bounds.height,
                    t.hover_tile,
                );
            }
            if self.focused_tile() == Some(index) {
                // A black frame marks the keyboard focus.
                let _ = surface.stroke_rect(
                    Rect {
                        x: bounds.x + 1,
                        y: bounds.y - 1,
                        width: bounds.width - 2,
                        height: bounds.height + 2,
                    },
                    t.outline,
                );
            }
            let offset = (TILE - ICON) as i32 / 2 + i32::from(pressed);
            let (icon_x, icon_y) = (bounds.x + offset, bounds.y + offset);
            match self.icon(item.icon()) {
                Some(icon) => {
                    let _ = surface.draw_image_scaled(&icon, icon_x, icon_y, ICON, ICON);
                }
                None => paint_placeholder_icon(surface, icon_x, icon_y, item.name(), &self.font),
            }
            // One dot per window, up to three; amber when asking for attention.
            let dots = item.windows.len().min(3) as i32;
            let color = if item.attention() { ATTENTION } else { t.ink };
            let dots_width = dots * 4 + (dots - 1).max(0) * 3;
            let mut x = bounds.x + (TILE as i32 - dots_width) / 2;
            let y = bounds.y + TILE as i32 + 1;
            for _ in 0..dots {
                line(x, y, 4, 4, color);
                x += 7;
            }
        }
    }

    fn accessibility(&self) -> Option<accesskit::TreeUpdate> {
        use accesskit::{Action as A11yAction, Node, NodeId, Role, TreeId, TreeInfo, TreeUpdate};
        let mut root = Node::new(Role::Toolbar);
        root.set_label("Dock");
        let mut nodes = Vec::new();
        let mut children = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            let id = NodeId(FIRST_TILE_NODE + index as u64);
            let mut node = Node::new(Role::Button);
            let state = match item.windows.len() {
                0 => String::new(),
                1 => ", running".to_owned(),
                count => format!(", {count} windows"),
            };
            node.set_label(format!("{}{state}", item.name()));
            let bounds = self.tile_bounds(index);
            node.set_bounds(accesskit::Rect {
                x0: f64::from(bounds.x),
                y0: f64::from(bounds.y),
                x1: f64::from(bounds.x) + f64::from(bounds.width),
                y1: f64::from(bounds.y) + f64::from(bounds.height),
            });
            node.add_action(A11yAction::Click);
            nodes.push((id, node));
            children.push(id);
        }
        let mut toggle = Node::new(Role::CheckBox);
        toggle.set_label("Dock auto-hide");
        toggle.set_toggled(if self.auto.enabled() {
            accesskit::Toggled::True
        } else {
            accesskit::Toggled::False
        });
        toggle.add_action(A11yAction::Click);
        nodes.push((NodeId(AUTO_HIDE_NODE), toggle));
        children.push(NodeId(AUTO_HIDE_NODE));
        let mut focus = NodeId(ROOT_NODE);
        if let Some(tile) = self.focused_tile() {
            focus = NodeId(FIRST_TILE_NODE + tile as u64);
        }
        if let Some(preview) = &self.preview {
            // The window previews are part of the Dock's tree, one button per
            // window, so an assistive technology can raise a window without a
            // pointer. Their on-screen bounds are not reported.
            let mut group = Node::new(Role::Group);
            let name = self.items.get(preview.tile).map_or("", Item::name);
            group.set_label(format!("Windows of {name}"));
            let mut thumbs = Vec::new();
            for (index, window) in preview.windows.iter().enumerate() {
                let id = NodeId((PREVIEW_NODE << 32) | (index as u64 + 1));
                let mut node = Node::new(Role::Button);
                node.set_label(if window.title.is_empty() {
                    "(untitled)"
                } else {
                    window.title.as_str()
                });
                node.add_action(A11yAction::Click);
                nodes.push((id, node));
                thumbs.push(id);
                if self.nav.is_some_and(|nav| {
                    nav.focus
                        == keys::Focus::Preview {
                            tile: preview.tile,
                            window: index,
                        }
                }) {
                    focus = id;
                }
            }
            group.set_children(thumbs);
            nodes.push((NodeId(PREVIEW_NODE), group));
            children.push(NodeId(PREVIEW_NODE));
        }
        if self.menu.is_open() {
            // The right-click menu (its auto-hide item) is part of the Dock.
            children.push(NodeId(MENU_NODE));
            for (id, node) in self.menu.accessibility_nodes() {
                nodes.push((NodeId(id), node));
            }
            focus = NodeId(self.menu.focus_node());
        }
        root.set_children(children);
        nodes.insert(0, (NodeId(ROOT_NODE), root));
        Some(TreeUpdate {
            nodes,
            tree: Some(TreeInfo::new(NodeId(ROOT_NODE))),
            tree_id: TreeId::ROOT,
            focus,
        })
    }
}

/// A framed tile with the application's initial, for apps whose icon is not
/// installed.
fn paint_placeholder_icon(surface: &RasterSurface, x: i32, y: i32, name: &str, font: &Font) {
    let t = tones();
    let frame = Rect {
        x: x + 4,
        y: y + 4,
        width: ICON - 8,
        height: ICON - 8,
    };
    let _ = surface.fill_rect(frame, t.content);
    let _ = surface.stroke_rect(frame, t.outline);
    let initial: String = name.chars().take(1).flat_map(char::to_uppercase).collect();
    let extent = measure(&initial, font);
    let _ = surface.draw_text(
        &initial,
        frame.x + (frame.width as i32 - extent.width as i32) / 2,
        frame.y + (frame.height as i32 - extent.height as i32) / 2,
        font,
        t.ink,
    );
}

/// Whether a `/proc/<pid>/status` text says the process catches SIGUSR1: the
/// `SigCgt` mask (hex) has bit 9 set, since SIGUSR1 is signal 10.
fn catches_sigusr1(status: &str) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigCgt:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .is_some_and(|mask| mask & (1 << (libc::SIGUSR1 - 1)) != 0)
}

/// Send SIGUSR1 to every other process named `slopos-dock` for this user, so
/// each running Dock re-reads the saved auto-hide value. The CLI is itself a
/// `slopos-dock` process, so its own PID is skipped. Returns how many were
/// signalled. Reads `/proc` once per call; nothing polls.
fn signal_running_docks() -> usize {
    let me = std::process::id() as i32;
    let mut signalled = 0;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == me {
            continue;
        }
        let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        if comm.trim_end() != "slopos-dock" {
            continue;
        }
        // Only a Dock that has installed the handler can take the signal. The
        // default action for SIGUSR1 would end a Dock that is still starting.
        let status = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        if !catches_sigusr1(&status) {
            continue;
        }
        // SAFETY: kill(2) with a valid signal number; a failure (e.g. another
        // user's process) is simply not counted.
        if unsafe { libc::kill(pid, libc::SIGUSR1) } == 0 {
            signalled += 1;
        }
    }
    signalled
}

fn main() {
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = env_logger::try_init();
    }
    if std::env::args().any(|arg| arg == "--pin-defaults") {
        // Write the default pins so the user has a file to edit.
        let catalog = scan_desktop_apps();
        let defaults = pins::resolve(&pins::defaults(&catalog), &catalog);
        if let Err(error) = pins::save(&defaults) {
            eprintln!("slopos-dock: could not save pins: {error}");
            std::process::exit(1);
        }
        return;
    }
    let args: Vec<String> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--autohide") {
        let on = match args.get(index + 1).map(String::as_str) {
            Some("on") => true,
            Some("off") => false,
            _ => {
                eprintln!("usage: slopos-dock --autohide on|off");
                std::process::exit(2);
            }
        };
        if let Err(error) = prefs::save_autohide(on) {
            eprintln!("slopos-dock: could not save the preference: {error}");
            std::process::exit(1);
        }
        let signalled = signal_running_docks();
        // The Docks apply the value asynchronously, and the CLI gets no
        // acknowledgement, so this reports what was sent, not what was applied.
        println!(
            "slopos-dock: auto-hide {}; saved, and {signalled} running Dock(s) notified",
            if on { "on" } else { "off" }
        );
        return;
    }
    let screen = match platform::x11::screen_size() {
        Ok(size) => size,
        Err(error) => {
            eprintln!("slopos-dock: {error}");
            std::process::exit(1);
        }
    };
    let scale = platform::scale_from_environment().factor();
    let logical_screen = (screen.0 / scale, screen.1 / scale);
    let (sender, receiver) = mpsc::channel();
    let (thumb_requests, thumb_worker) = thumbs::channel();
    let mut dock = Dock::new(receiver, logical_screen, prefs::autohide());
    dock.thumbs = Some(thumb_requests);
    let geometry = dock.current_geometry();
    let mut options = WindowOptions::new("SLOPOS Dock", APP_ID, geometry.width, geometry.height);
    options.kind = WindowKind::Dock {
        edge: Edge::Bottom,
        strut: dock.strut(),
    };
    options.resizable = false;
    options.position = Some((geometry.x, geometry.y));
    // Ctrl+F3 moves the keyboard focus to the Dock.
    options.global_keys = vec![(
        XK_F3,
        slopos_ui::event::Modifiers {
            control: true,
            ..Default::default()
        },
    )];
    let reload_reader = install_reload_signal();
    let result = platform::run(options, dock, move |proxy| {
        if let Some(mut reader) = reload_reader {
            let reload_proxy = proxy.clone();
            let spawned = thread::Builder::new()
                .name("dock-reload".into())
                .spawn(move || {
                    let mut byte = [0u8; 1];
                    while reader.read(&mut byte).is_ok_and(|n| n > 0) {
                        reload_proxy.wake();
                    }
                });
            if let Err(error) = spawned {
                log::warn!("Dock cannot follow auto-hide changes: {error}");
            }
        }
        let thumb_proxy = proxy.clone();
        if let Err(error) = thumb_worker.spawn(move || thumb_proxy.wake()) {
            log::warn!("Dock cannot take window previews: {error}");
        }
        let watch = windows::watch(APP_ID, move |snapshot| {
            if sender.send(snapshot).is_ok() {
                proxy.wake();
            }
        });
        if let Err(error) = watch {
            log::warn!("Dock cannot follow windows: {error}");
        }
    });
    if let Err(error) = result {
        eprintln!("slopos-dock: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slopos_ui::foundation::geometry::Scale;

    fn app(id: &str) -> DesktopApp {
        DesktopApp {
            id: id.into(),
            name: id.into(),
            argv: vec!["/bin/true".into()],
            icon: String::new(),
            comment: String::new(),
            terminal: false,
            startup_wm_class: String::new(),
            mime_types: Vec::new(),
            exec: String::new(),
        }
    }

    fn dock(pins: Vec<DesktopApp>, windows: Vec<model::Window>) -> Dock {
        let (_sender, receiver) = mpsc::channel();
        let mut dock = Dock {
            catalog: pins.clone(),
            pins,
            snapshot: Snapshot {
                windows,
                active: Some(2),
            },
            items: Vec::new(),
            updates: receiver,
            icons: IconLookup::new(Vec::new(), "none"),
            icon_cache: HashMap::new(),
            scale: 1,
            hovered: None,
            pressed: None,
            screen: (1280, 800),
            font: Font::system(18.0).bold(),
            auto: AutoHide::new(false),
            menu: Menu::new(MENU_NODE, Vec::new()),
            hover: preview::Hover::new(),
            preview: None,
            thumb_images: HashMap::new(),
            thumbs: None,
            nav: None,
            // Tests step the slide by hand; start with motion off so a
            // geometry change lands at once unless a test opts in.
            motion: MotionPreference::Reduced,
            motion_from_user: false,
            sliding: None,
            top: 0,
        };
        dock.rebuild();
        dock
    }

    fn window(id: u32, class: &str) -> model::Window {
        model::Window {
            id,
            instance: class.to_lowercase(),
            class: class.into(),
            title: String::new(),
            attention: false,
        }
    }

    #[test]
    fn the_dock_is_centred_on_the_bottom_edge_and_grows_with_its_items() {
        let small = dock(vec![app("a")], Vec::new());
        let geometry = small.geometry();
        assert_eq!(geometry.y as u32 + geometry.height, 800);
        assert_eq!(geometry.x * 2 + geometry.width as i32, 1280);
        let bigger = dock(vec![app("a")], vec![window(2, "Other")]);
        assert_eq!(bigger.width(), small.width() + TILE + SEPARATOR);
    }

    #[test]
    fn a_hidden_dock_is_a_strip_on_the_bottom_edge_that_reserves_nothing() {
        let mut dock = dock(vec![app("a")], Vec::new());
        dock.auto = AutoHide::new(true);
        assert!(dock.auto.hidden());
        let strip = dock.current_geometry();
        assert_eq!(strip.height, REVEAL_STRIP);
        assert_eq!(strip.y as u32 + strip.height, 800);
        assert_eq!(strip.width, dock.width());
        assert_eq!(dock.strut(), 0);
        // The pointer reaching the strip shows the whole Dock again.
        let mut control = Control::default();
        dock.event(&Event::PointerMoved { x: 10, y: 1 }, &mut control);
        assert!(!dock.auto.hidden());
        assert_eq!(dock.current_geometry(), dock.geometry());
        assert_eq!(dock.strut(), HEIGHT);
    }

    #[test]
    fn an_open_right_click_menu_with_its_auto_hide_item_is_in_the_tree() {
        const AUTO_HIDE: &str = "Automatically Hide and Show the Dock";
        let mut dock = dock(vec![app("a")], Vec::new());
        let mut control = Control::default();
        let closed = dock.accessibility().expect("the Dock has a tree");
        assert!(!closed
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some(AUTO_HIDE)));
        dock.open_menu(40, &mut control);
        let open = dock.accessibility().expect("the Dock has a tree");
        assert!(open
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some(AUTO_HIDE)));
        assert_eq!(open.focus, accesskit::NodeId(dock.menu.focus_node()));
        dock.close_menu(&mut control);
        let again = dock.accessibility().expect("the Dock has a tree");
        assert!(!again
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some(AUTO_HIDE)));
    }

    #[test]
    fn a_running_dock_with_an_open_menu_shows_the_applied_value() {
        let mut dock = dock(vec![app("a")], Vec::new());
        let mut control = Control::default();
        dock.open_menu(40, &mut control);
        assert!(
            !dock.menu.items[0].checked,
            "menu opened with auto-hide off"
        );
        dock.apply_saved_autohide(true, &mut control);
        assert!(
            dock.menu.items[0].checked,
            "the open menu follows the saved value"
        );
    }

    #[test]
    fn only_a_process_that_catches_sigusr1_is_signalled() {
        // SigCgt bit 9 is SIGUSR1 (signal 10).
        assert!(catches_sigusr1(
            "Name:\tslopos-dock\nSigCgt:\t0000000000000200\n"
        ));
        assert!(!catches_sigusr1("SigCgt:\t0000000000000000\n"));
        assert!(
            !catches_sigusr1("SigCgt:\t0000000000000100\n"),
            "SIGUSR2 alone is not enough"
        );
        assert!(!catches_sigusr1("Name:\tno mask here\n"));
    }

    #[test]
    fn a_preference_saved_by_another_process_is_applied_at_once() {
        let mut dock = dock(vec![app("a")], Vec::new());
        let mut control = Control::default();
        assert!(
            !dock.auto.enabled(),
            "the test Dock starts with auto-hide off"
        );
        dock.apply_saved_autohide(true, &mut control);
        assert!(
            dock.auto.enabled(),
            "saved on: the running Dock turns it on"
        );
        dock.apply_saved_autohide(true, &mut control);
        assert!(
            dock.auto.enabled(),
            "a repeat of the same value changes nothing"
        );
        dock.apply_saved_autohide(false, &mut control);
        assert!(
            !dock.auto.enabled(),
            "saved off: the running Dock turns it off"
        );
    }

    #[test]
    fn the_auto_hide_checkbox_is_always_in_the_tree_and_a_click_toggles_the_dock() {
        use accesskit::{NodeId, Role, Toggled};
        // Toggling saves the preference, so the test points it at a scratch directory.
        let config = std::env::temp_dir().join(format!("slopos-dock-a11y-{}", std::process::id()));
        std::fs::create_dir_all(&config).expect("a scratch config directory");
        std::env::set_var("XDG_CONFIG_HOME", &config);
        let mut dock = dock(vec![app("a")], Vec::new());
        let mut control = Control::default();
        let checkbox = |dock: &Dock| {
            let tree = dock.accessibility().expect("the Dock has a tree");
            tree.nodes
                .iter()
                .find(|(id, _)| *id == NodeId(AUTO_HIDE_NODE))
                .map(|(_, node)| (node.role(), node.toggled()))
                .expect("the auto-hide checkbox is in the tree")
        };
        assert_eq!(checkbox(&dock), (Role::CheckBox, Some(Toggled::False)));
        dock.event(
            &Event::Accessibility(AccessibilityRequest::Click(AUTO_HIDE_NODE)),
            &mut control,
        );
        assert!(dock.auto.enabled());
        assert_eq!(checkbox(&dock), (Role::CheckBox, Some(Toggled::True)));
        let saved = std::fs::read_to_string(config.join("slopos-i/dock.conf"))
            .expect("the saved preference");
        assert!(saved.contains("autohide = true"), "{saved:?}");
        std::fs::remove_dir_all(&config).ok();
    }

    fn open_previews(dock: &mut Dock, tile: usize, control: &mut Control) {
        let at = dock.tile_bounds(tile);
        dock.event(
            &Event::PointerMoved {
                x: at.x + 5,
                y: at.y + 5,
            },
            control,
        );
        let (delay, id) = *control
            .timer_requests()
            .last()
            .expect("hovering a tile with windows starts the open timer");
        assert_eq!(delay, preview::OPEN_DELAY);
        dock.event(&Event::Timer(id), control);
    }

    #[test]
    fn resting_on_a_running_tile_opens_previews_above_it_and_holds_auto_hide() {
        let mut dock = dock(
            vec![app("a")],
            vec![window(2, "A"), window(3, "A"), window(4, "Other")],
        );
        dock.auto = AutoHide::new(true);
        let mut control = Control::default();
        // Reveal the Dock first, as the pointer reaching it does.
        dock.event(&Event::PointerMoved { x: 10, y: 1 }, &mut control);
        open_previews(&mut dock, 0, &mut control);
        let preview = dock.preview.as_ref().expect("previews are open");
        // Top-most window first.
        assert_eq!(
            preview.windows.iter().map(|w| w.id).collect::<Vec<_>>(),
            [3, 2]
        );
        let opened = control
            .popup_requests()
            .iter()
            .find_map(|request| match request {
                platform::PopupRequest::Open { id, rect, grab } if *id == PREVIEW_POPUP => {
                    Some((*rect, *grab))
                }
                _ => None,
            })
            .expect("the popup was opened");
        assert!(opened.0.y < 0, "above the Dock");
        assert!(!opened.1, "previews never grab the pointer");
        assert_eq!(opened.0.width, preview.layout.size.0);
        // Moving off the Dock closes them after the grace period only.
        dock.event(&Event::PointerLeft, &mut control);
        assert!(dock.preview.is_some());
        let (delay, id) = *control.timer_requests().last().unwrap();
        assert_eq!(delay, preview::CLOSE_DELAY);
        dock.event(&Event::Timer(id), &mut control);
        assert!(dock.preview.is_none());
        assert!(control
            .popup_requests()
            .iter()
            .any(|r| matches!(r, platform::PopupRequest::Close { id } if *id == PREVIEW_POPUP)));
    }

    #[test]
    fn a_tile_without_windows_starts_no_preview_timer() {
        let mut dock = dock(vec![app("a"), app("b")], vec![window(2, "A")]);
        let mut control = Control::default();
        let at = dock.tile_bounds(1);
        dock.event(
            &Event::PointerMoved {
                x: at.x + 5,
                y: at.y + 5,
            },
            &mut control,
        );
        assert!(control.timer_requests().is_empty());
        assert!(dock.preview.is_none());
    }

    #[test]
    fn crossing_into_the_popup_keeps_it_and_a_click_on_a_thumbnail_closes_it() {
        let mut dock = dock(vec![app("a")], vec![window(2, "A"), window(3, "A")]);
        let mut control = Control::default();
        open_previews(&mut dock, 0, &mut control);
        dock.event(&Event::PointerLeft, &mut control);
        let close = control.timer_requests().last().unwrap().1;
        let cell = dock.preview.as_ref().unwrap().layout.cells[1];
        let (x, y) = (cell.x + 4, cell.y + 4);
        dock.event(
            &Event::Popup {
                id: PREVIEW_POPUP,
                event: Box::new(Event::PointerMoved { x, y }),
            },
            &mut control,
        );
        assert_eq!(dock.preview.as_ref().unwrap().hovered, Some(1));
        dock.event(&Event::Timer(close), &mut control);
        assert!(dock.preview.is_some(), "closed with the pointer over it");
        // The window manager is not reachable in a test, so only the closing
        // after the click is checked here; the live check covers the raise.
        dock.event(
            &Event::Popup {
                id: PREVIEW_POPUP,
                event: Box::new(Event::PointerReleased {
                    x,
                    y,
                    button: PointerButton::Primary,
                }),
            },
            &mut control,
        );
        assert!(dock.preview.is_none());
    }

    #[test]
    fn a_press_on_the_dock_or_a_changed_window_list_closes_the_previews() {
        let mut dock = dock(vec![app("a")], vec![window(2, "A"), window(3, "A")]);
        let mut control = Control::default();
        open_previews(&mut dock, 0, &mut control);
        dock.event(
            &Event::PointerPressed {
                x: 10,
                y: 10,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        assert!(dock.preview.is_none());
        open_previews(&mut dock, 0, &mut control);
        let (sender, receiver) = mpsc::channel();
        dock.updates = receiver;
        sender
            .send(Snapshot {
                windows: vec![window(2, "A")],
                active: Some(2),
            })
            .unwrap();
        dock.apply_updates(&mut control);
        assert!(dock.preview.is_none(), "a window went away");
    }

    #[test]
    fn previews_paint_pictures_where_they_have_them_and_say_so_where_not() {
        let mut dock = dock(vec![app("a")], vec![window(2, "A"), window(3, "A")]);
        let mut control = Control::default();
        open_previews(&mut dock, 0, &mut control);
        let red = Image::from_rgba(40, 30, [255, 0, 0, 255].repeat(40 * 30)).unwrap();
        dock.thumb_images.insert(3, Some(red));
        dock.thumb_images.insert(2, None);
        let size = dock.preview.as_ref().unwrap().layout.size;
        let surface = RasterSurface::new(size.0, size.1, Scale::new(1).unwrap()).unwrap();
        dock.paint_popup(PREVIEW_POPUP, &surface);
        let cells = dock.preview.as_ref().unwrap().layout.cells.clone();
        let centre = |cell: &Rect| {
            surface.pixel(
                (cell.x + cell.width as i32 / 2) as u32,
                (cell.y + cell.height as i32 / 2) as u32,
            )
        };
        assert_eq!(
            centre(&cells[0]),
            Some(0xffff0000),
            "top-most window's picture"
        );
        assert_ne!(
            centre(&cells[1]),
            Some(0xffff0000),
            "a window without a picture"
        );
    }

    #[test]
    fn a_press_on_the_dock_dismisses_its_open_menu() {
        let mut dock = dock(vec![app("a")], Vec::new());
        let mut control = Control::default();
        dock.open_menu(40, &mut control);
        assert!(dock.menu.is_open());
        dock.event(
            &Event::PointerPressed {
                x: 40,
                y: 40,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        assert!(!dock.menu.is_open());
    }

    #[test]
    fn tiles_are_hit_tested_across_the_separator() {
        let dock = dock(vec![app("a"), app("b")], vec![window(2, "Other")]);
        let third = dock.tile_bounds(2);
        assert_eq!(third.x, (PADDING + SEPARATOR + 2 * TILE) as i32);
        assert_eq!(dock.tile_at(third.x + 1, third.y + 1), Some(2));
        assert_eq!(
            dock.tile_at(dock.tile_bounds(1).x + TILE as i32 + 2, 20),
            None
        );
    }

    #[test]
    fn painting_shows_running_dots_and_the_active_tile() {
        let mut dock = dock(vec![app("a")], vec![window(2, "A"), window(3, "A")]);
        let surface = RasterSurface::new(dock.width(), HEIGHT, Scale::new(1).unwrap()).unwrap();
        dock.paint(&surface);
        let tile = dock.tile_bounds(0);
        // Two dots under the tile, centred.
        let y = (tile.y + TILE as i32 + 2) as u32;
        let dark = (tile.x..tile.x + TILE as i32)
            .filter(|x| surface.pixel(*x as u32, y) == Some(0xff000000))
            .count();
        assert_eq!(dark, 8);
        // Window 2 is active, so the tile is drawn pressed in.
        assert_eq!(
            surface.pixel(tile.x as u32 + 10, tile.y as u32 + 1),
            Some(0xffbbbbbb)
        );
    }

    #[test]
    fn screen_readers_see_each_tile_with_its_window_count() {
        let dock = dock(
            vec![app("Files")],
            vec![window(2, "Files"), window(3, "Files")],
        );
        let tree = dock.accessibility().unwrap();
        let labels: Vec<_> = tree
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label())
            .collect();
        // The Dock, its tiles, then the auto-hide checkbox that is always present.
        assert_eq!(labels, ["Dock", "Files, 2 windows", "Dock auto-hide"]);
    }
    fn ctrl() -> slopos_ui::event::Modifiers {
        slopos_ui::event::Modifiers {
            control: true,
            ..Default::default()
        }
    }

    fn key(dock: &mut Dock, key: slopos_ui::event::Key, control: &mut Control) {
        dock.event(
            &Event::Popup {
                id: KEY_POPUP,
                event: Box::new(Event::KeyPressed {
                    key,
                    modifiers: Default::default(),
                }),
            },
            control,
        );
    }

    fn opened(control: &Control, id: u64) -> Option<(Rect, bool)> {
        control
            .popup_requests()
            .iter()
            .rev()
            .find_map(|request| match request {
                platform::PopupRequest::Open {
                    id: open,
                    rect,
                    grab,
                } if *open == id => Some((*rect, *grab)),
                _ => None,
            })
    }

    fn closed(control: &Control, id: u64) -> bool {
        control
            .popup_requests()
            .iter()
            .any(|r| matches!(r, platform::PopupRequest::Close { id: c } if *c == id))
    }

    #[test]
    fn ctrl_f3_takes_the_keyboard_on_the_active_tile_and_shows_a_hidden_dock() {
        let mut dock = dock(
            vec![app("a"), app("b")],
            vec![window(2, "A"), window(3, "B")],
        );
        dock.auto = AutoHide::new(true);
        assert!(dock.auto.hidden());
        let mut control = Control::default();
        dock.event(
            &Event::GlobalKey {
                keysym: XK_F3,
                modifiers: ctrl(),
            },
            &mut control,
        );
        assert!(!dock.auto.hidden(), "the Dock is shown");
        let (_, grab) = opened(&control, KEY_POPUP).expect("a label popup holds the keys");
        assert!(grab);
        let tree = dock.accessibility().unwrap();
        let tile = dock.snapshot.active.and_then(|_| {
            dock.items
                .iter()
                .position(|i| i.is_active(dock.snapshot.active))
        });
        assert_eq!(
            tree.focus,
            accesskit::NodeId(FIRST_TILE_NODE + tile.unwrap_or(0) as u64)
        );
    }

    #[test]
    fn other_shortcuts_and_an_empty_dock_do_not_start_keyboard_mode() {
        let mut dock = dock(vec![app("a")], Vec::new());
        let mut control = Control::default();
        dock.event(
            &Event::GlobalKey {
                keysym: XK_F3,
                modifiers: Default::default(),
            },
            &mut control,
        );
        assert!(dock.nav.is_none() && opened(&control, KEY_POPUP).is_none());
        let mut empty = Dock {
            items: Vec::new(),
            ..dock
        };
        empty.enter_keyboard(&mut control);
        assert!(empty.nav.is_none());
    }

    #[test]
    fn arrows_move_the_label_and_the_focus_ring_and_enter_leaves() {
        use slopos_ui::event::Key;
        let mut dock = dock(vec![app("a"), app("b"), app("c")], Vec::new());
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        assert_eq!(dock.focused_tile(), Some(0));
        let first = opened(&control, KEY_POPUP).unwrap().0;
        key(&mut dock, Key::Right, &mut control);
        assert_eq!(dock.focused_tile(), Some(1));
        let second = opened(&control, KEY_POPUP).unwrap().0;
        assert!(second.x != first.x, "the label follows the tile");
        key(&mut dock, Key::Enter, &mut control);
        assert!(dock.nav.is_none());
        assert!(closed(&control, KEY_POPUP));
    }

    #[test]
    fn up_opens_the_previews_and_arrows_pick_a_window_then_escape_steps_back() {
        use slopos_ui::event::Key;
        let mut dock = dock(
            vec![app("a")],
            vec![window(2, "A"), window(3, "A"), window(4, "A")],
        );
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        key(&mut dock, Key::Up, &mut control);
        assert!(opened(&control, PREVIEW_POPUP).is_some());
        assert_eq!(dock.preview.as_ref().unwrap().hovered, Some(0));
        key(&mut dock, Key::Right, &mut control);
        assert_eq!(dock.preview.as_ref().unwrap().hovered, Some(1));
        key(&mut dock, Key::Escape, &mut control);
        assert!(dock.preview.is_none(), "the previews closed");
        assert_eq!(dock.focused_tile(), Some(0), "the tile keeps the focus");
        key(&mut dock, Key::Escape, &mut control);
        assert!(dock.nav.is_none());
    }

    #[test]
    fn leaving_releases_auto_hide_so_the_dock_hides_again() {
        use slopos_ui::event::Key;
        let mut dock = dock(vec![app("a")], Vec::new());
        dock.auto = AutoHide::new(true);
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        key(&mut dock, Key::Escape, &mut control);
        assert!(
            !control.timer_requests().is_empty(),
            "a hide is scheduled once the keyboard is done"
        );
    }

    #[test]
    fn the_menu_key_opens_the_context_menu_for_the_tile() {
        use slopos_ui::event::Key;
        let mut dock = dock(vec![app("a")], Vec::new());
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        key(&mut dock, Key::Other(keys::XK_MENU), &mut control);
        assert!(dock.nav.is_none());
        assert!(dock.menu.is_open());
        assert!(opened(&control, MENU_POPUP).is_some());
    }

    #[test]
    fn a_press_on_the_dock_ends_keyboard_mode() {
        let mut dock = dock(vec![app("a")], Vec::new());
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        dock.event(
            &Event::PointerPressed {
                x: 20,
                y: 20,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        assert!(dock.nav.is_none());
    }

    #[test]
    fn a_window_list_that_loses_the_focused_windows_steps_the_focus_back() {
        use slopos_ui::event::Key;
        let mut dock = dock(vec![app("a")], vec![window(2, "A")]);
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        key(&mut dock, Key::Up, &mut control);
        assert!(dock.preview.is_some());
        let (sender, receiver) = mpsc::channel();
        dock.updates = receiver;
        sender.send(Snapshot::default()).unwrap();
        dock.apply_updates(&mut control);
        assert!(dock.preview.is_none());
        assert_eq!(dock.focused_tile(), Some(0));
        assert!(matches!(dock.nav.unwrap().focus, keys::Focus::Tile(0)));
    }
    #[test]
    fn open_previews_are_in_the_tree_and_a_click_on_a_thumbnail_closes_them() {
        use slopos_ui::event::Key;
        let mut dock = dock(vec![app("a")], vec![window(2, "A"), window(3, "A")]);
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        key(&mut dock, Key::Up, &mut control);
        key(&mut dock, Key::Right, &mut control);
        let tree = dock.accessibility().unwrap();
        let group = tree
            .nodes
            .iter()
            .find(|(id, _)| id.0 == PREVIEW_NODE)
            .expect("the previews are in the tree");
        assert_eq!(group.1.children().len(), 2);
        let second = accesskit::NodeId((PREVIEW_NODE << 32) | 2);
        assert_eq!(tree.focus, second, "the focused thumbnail has the focus");
        let thumb = tree.nodes.iter().find(|(id, _)| *id == second).unwrap();
        assert!(thumb.1.label().is_some());
        dock.event(
            &Event::Accessibility(AccessibilityRequest::Click(second.0)),
            &mut control,
        );
        assert!(dock.preview.is_none() && dock.nav.is_none());
        let after = dock.accessibility().unwrap();
        assert!(!after.nodes.iter().any(|(id, _)| id.0 == PREVIEW_NODE));
    }

    #[test]
    fn closing_keyboard_opened_previews_keeps_auto_hide_held_until_keyboard_mode_ends() {
        use slopos_ui::event::Key;
        let mut dock = dock(vec![app("a")], vec![window(2, "A"), window(3, "A")]);
        dock.auto = AutoHide::new(true);
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        key(&mut dock, Key::Up, &mut control);
        assert!(dock.preview.is_some());
        key(&mut dock, Key::Down, &mut control);
        assert!(dock.preview.is_none() && dock.nav.is_some());
        assert!(dock.auto.held(), "the Dock stays up while keys are held");
        dock.leave_keyboard(&mut control);
        assert!(!dock.auto.held());
    }

    #[test]
    fn the_pointer_drifting_over_another_tile_keeps_the_keyboard_preview_open() {
        use slopos_ui::event::Key;
        let mut dock = dock(
            vec![app("a"), app("b")],
            vec![window(2, "A"), window(3, "A"), window(4, "B")],
        );
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        key(&mut dock, Key::Up, &mut control);
        assert!(dock.preview.is_some());
        let before = dock.preview.as_ref().map(|p| p.tile);
        let other = dock.tile_bounds(1);
        let timers = control.timer_requests().len();
        dock.event(
            &Event::PointerMoved {
                x: other.x + 5,
                y: other.y + 5,
            },
            &mut control,
        );
        assert_eq!(
            control.timer_requests().len(),
            timers,
            "hovering must not schedule a preview switch while keys drive the Dock"
        );
        assert_eq!(dock.preview.as_ref().map(|p| p.tile), before);
    }

    #[test]
    fn the_focused_tile_keeps_its_application_when_an_earlier_tile_disappears() {
        use slopos_ui::event::Key;
        let mut dock = dock(
            vec![app("a")],
            vec![window(2, "A"), window(5, "B"), window(6, "C")],
        );
        let (sender, receiver) = mpsc::channel();
        dock.updates = receiver;
        dock.rebuild();
        let mut control = Control::default();
        dock.enter_keyboard(&mut control);
        key(&mut dock, Key::Right, &mut control);
        key(&mut dock, Key::Right, &mut control);
        let focused = match dock.nav.unwrap().focus {
            keys::Focus::Tile(tile) => dock.items[tile].identity().to_owned(),
            other => panic!("unexpected focus {other:?}"),
        };
        // The window of the second tile closes; the focused one moves up.
        sender
            .send(Snapshot {
                windows: vec![window(2, "A"), window(6, "C")],
                active: Some(2),
            })
            .unwrap();
        dock.apply_updates(&mut control);
        match dock.nav.unwrap().focus {
            keys::Focus::Tile(tile) => assert_eq!(dock.items[tile].identity(), focused),
            other => panic!("unexpected focus {other:?}"),
        }
    }

    #[test]
    fn hiding_slides_down_in_frames_then_shrinks_to_the_strip_and_stops_asking_for_frames() {
        let mut dock = dock(vec![app("a")], Vec::new());
        dock.auto = AutoHide::new(true);
        let mut control = Control::default();
        // Reveal first (a jump, motion is off), then turn motion on and leave.
        dock.event(&Event::PointerMoved { x: 10, y: 1 }, &mut control);
        assert_eq!(dock.top, dock.geometry().y);
        dock.motion = MotionPreference::Full;
        let mut control = Control::default();
        dock.event(&Event::PointerLeft, &mut control);
        let (delay, id) = *control.timer_requests().last().unwrap();
        assert_eq!(delay, HIDE_DELAY);
        let mut control = Control::default();
        dock.event(&Event::Timer(id), &mut control);
        assert!(dock.sliding.is_some(), "the hide starts a slide");
        assert_eq!(
            control.strut_request(),
            Some(0),
            "space is released at once"
        );
        let first = control.geometry_request().unwrap();
        assert_eq!(
            first.height, HEIGHT,
            "the window keeps its height while it slides"
        );
        assert_eq!(first.y, dock.geometry().y, "and starts where the Dock was");
        assert_eq!(
            control.timer_requests().last().map(|t| t.1),
            Some(slide::TIMER),
            "the next frame is requested"
        );
        let mut control = Control::default();
        dock.slide_frame(slide::DURATION / 2, &mut control);
        let mid = control.geometry_request().unwrap();
        assert!(
            mid.y > first.y && mid.y < dock.hidden_geometry().y,
            "{mid:?}"
        );
        assert!(dock.sliding.is_some());
        let mut control = Control::default();
        dock.slide_frame(slide::DURATION, &mut control);
        assert_eq!(control.geometry_request(), Some(dock.hidden_geometry()));
        assert!(dock.sliding.is_none());
        assert!(
            control.timer_requests().is_empty(),
            "no frame is requested once the slide is over"
        );
    }

    #[test]
    fn revealing_slides_up_to_the_full_dock_and_reduced_motion_jumps() {
        let mut reduced = dock(vec![app("a")], Vec::new());
        let mut dock = dock(vec![app("a")], Vec::new());
        dock.motion = MotionPreference::Full;
        dock.auto = AutoHide::new(true);
        dock.top = dock.hidden_geometry().y;
        let mut control = Control::default();
        dock.event(&Event::PointerMoved { x: 10, y: 1 }, &mut control);
        assert!(dock.sliding.is_some());
        assert_eq!(control.strut_request(), Some(HEIGHT));
        let mut control = Control::default();
        dock.slide_frame(slide::DURATION, &mut control);
        assert_eq!(control.geometry_request(), Some(dock.geometry()));
        assert!(dock.sliding.is_none());

        reduced.auto = AutoHide::new(true);
        reduced.top = reduced.hidden_geometry().y;
        let mut control = Control::default();
        reduced.event(&Event::PointerMoved { x: 10, y: 1 }, &mut control);
        assert!(reduced.sliding.is_none(), "reduced motion does not slide");
        assert_eq!(control.geometry_request(), Some(reduced.geometry()));
    }

    #[test]
    fn platinum_tones_are_the_colours_the_dock_always_painted() {
        let t = tones_for(&slopos_ui::theme::platinum().palette);
        assert_eq!(t.body, rgb(0xdd, 0xdd, 0xdd));
        assert_eq!(t.light, rgb(0xff, 0xff, 0xff));
        assert_eq!(t.shadow, rgb(0x88, 0x88, 0x88));
        assert_eq!(t.outline, rgb(0x00, 0x00, 0x00));
        assert_eq!(t.ink, rgb(0x00, 0x00, 0x00));
        assert_eq!(t.content, rgb(0xff, 0xff, 0xff));
        assert_eq!(t.hover_tile, rgb(0xcc, 0xcc, 0xcc));
        assert_eq!(t.active_tile, rgb(0xbb, 0xbb, 0xbb));
    }

    #[test]
    fn a_tile_shade_steps_from_the_surface_toward_the_shadow() {
        let surface = rgb(0xdd, 0xdd, 0xdd);
        let shadow = rgb(0x88, 0x88, 0x88);
        assert_eq!(toward(surface, shadow, 0, 5), surface);
        assert_eq!(toward(surface, shadow, 5, 5), shadow);
        // 221 - 85 * 1/5 = 204.0 and 221 - 85 * 2/5 = 187.0, so rounding is exact here.
        assert_eq!(toward(surface, shadow, 1, 5), rgb(0xcc, 0xcc, 0xcc));
        assert_eq!(toward(surface, shadow, 2, 5), rgb(0xbb, 0xbb, 0xbb));
        // Rounds to nearest rather than down: 0 to 255 at 1/2 is 128, not 127.
        assert_eq!(toward(rgb(0, 0, 0), rgb(255, 255, 255), 1, 2).red, 128);
    }

    #[test]
    fn a_dark_theme_paints_a_dark_dock_with_readable_labels() {
        let dark = slopos_ui::theme::theme_by_name("Classic Dark").expect("built in");
        let t = tones_for(&dark.palette);
        assert!(slopos_ui::contrast::relative_luminance(t.body) < 0.05);
        assert_ne!(t.outline, rgb(0x00, 0x00, 0x00), "no fixed black frame");
        assert_ne!(t.body, rgb(0xdd, 0xdd, 0xdd), "no fixed Platinum panel");
        assert!(slopos_ui::contrast::contrast_ratio(t.ink, t.body) >= 4.5);
        assert!(slopos_ui::contrast::contrast_ratio(t.on_shadow, t.shadow) >= 4.5);
    }

    #[test]
    fn every_built_in_theme_keeps_dock_labels_readable() {
        for theme in slopos_ui::theme::builtin_themes() {
            let t = tones_for(&theme.palette);
            let ink = slopos_ui::contrast::contrast_ratio(t.ink, t.body);
            let on_shadow = slopos_ui::contrast::contrast_ratio(t.on_shadow, t.shadow);
            assert!(
                ink >= 4.5,
                "{}: label ink on the Dock is {ink:.2}:1",
                theme.name
            );
            assert!(
                on_shadow >= 4.5,
                "{}: preview text is {on_shadow:.2}:1",
                theme.name
            );
        }
    }
}
