//! SLOPOS Screenshot: captures the whole screen, a window or a dragged region
//! and saves it as PNG. Recording is not available in this build.

mod capture;
mod geometry;
mod model;
mod paths;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use image::RgbaImage;
use slopos_ui::accessibility::text_label;
use slopos_ui::controls::button::{Button, ButtonOutcome};
use slopos_ui::event::{AccessibilityRequest, Event, Key, PointerButton};
use slopos_ui::foundation::color::Color;
use slopos_ui::foundation::geometry::Rect;
use slopos_ui::image::Image;
use slopos_ui::platform::{self, App, Control, WindowOptions};
use slopos_ui::primitives::button_plate::ButtonPlateVariant;
use slopos_ui::render::RasterSurface;
use slopos_ui::text::Font;

use capture::{Backend, CaptureError, X11Backend};
use geometry::{fit_within, Preview};
use model::{Delay, Mode, StartOptions};

const WINDOW_BACKGROUND: Color = Color {
    red: 0xdd,
    green: 0xdd,
    blue: 0xdd,
    alpha: 0xff,
};

const MARGIN: i32 = 12;
const GAP: i32 = 8;
const WIDTH: u32 = 420;
const HEIGHT: u32 = 290;
/// Largest preview of a captured screen in the region picker.
const PICKER_MAX: (u32, u32) = (1024, 720);
/// Height of the picker's button row under the preview.
const TOOLBAR: u32 = 44;

/// Countdown ticks use ids from this base up: the id is the base plus the
/// countdown's generation, so a tick from a cancelled countdown is ignored.
const COUNTDOWN_TIMER_BASE: u64 = 100;
const SETTLE_TIMER: u64 = 2;
const SECOND: Duration = Duration::from_secs(1);
/// Lets the window manager unmap this app's windows before the screen is read.
const SETTLE: Duration = Duration::from_millis(250);
/// When a hidden window is still on screen after [`SETTLE`], look again after
/// this long, at most [`SETTLE_RETRIES`] times, then capture regardless.
const SETTLE_RETRY: Duration = Duration::from_millis(100);
const SETTLE_RETRIES: u32 = 20;
const RESTORE_TIMER: u64 = 3;
/// After asking for the app windows back, check this soon after that they
/// are on screen, and ask again (at most [`RESTORE_RETRIES`] times) if not.
const RESTORE_CHECK: Duration = Duration::from_millis(100);
const RESTORE_RETRIES: u32 = 30;

const ROOT_NODE: u64 = 0;
const STATUS_NODE: u64 = 1;
const NOTICE_NODE: u64 = 2;
const PREVIEW_NODE: u64 = 3;
const FIRST_CONTROL_ID: u64 = 10;

/// Starts a program with one path argument.
type Opener = Box<dyn FnMut(&str, &Path) -> Result<(), String>>;

const NOTICE: &str = "Recording is not available in this build";
const REGION_HINT: &str = "Drag over the screen to select a region";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Mode(Mode),
    Delay(Delay),
    Take,
    SaveSelection,
    CancelRegion,
    /// Open the last saved screenshot in the Image Viewer.
    OpenSaved,
    /// Open the folder the last screenshot was saved in, in Files.
    ShowSaved,
}

struct Item {
    button: Button,
    action: Action,
    accessible_name: &'static str,
}

impl Item {
    fn new(
        id: u64,
        label: &str,
        accessible_name: &'static str,
        action: Action,
        bounds: Rect,
    ) -> Self {
        Self {
            button: Button::new(id, label, ButtonPlateVariant::Regular).with_bounds(bounds),
            action,
            accessible_name,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    /// Seconds left before the capture; the countdown timer is running.
    Countdown {
        remaining: u32,
    },
    /// App windows are hidden and the settle timer is running.
    Settling {
        mode: Mode,
    },
    /// The region picker is showing a captured screen.
    Picking,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Drag {
    anchor: (i32, i32),
    cursor: (i32, i32),
}

/// The region picker: a captured screen scaled to fit, with a drag selection.
struct Picker {
    screen: RgbaImage,
    preview: Preview,
    preview_image: Image,
    items: Vec<Item>,
    drag: Option<Drag>,
    dragging: bool,
}

impl Picker {
    /// The selected rectangle in screen pixels, if the drag covers any area.
    fn selection(&self) -> Option<Rect> {
        let drag = self.drag?;
        self.preview.selection(drag.anchor, drag.cursor)
    }

    /// The selected rectangle in preview pixels, for drawing.
    fn outline(&self) -> Option<Rect> {
        let drag = self.drag?;
        Some(self.preview.outline(drag.anchor, drag.cursor))
    }
}

pub struct ScreenshotApp {
    backend: Box<dyn Backend>,
    pictures: Option<PathBuf>,
    main_items: Vec<Item>,
    mode: Mode,
    delay: Delay,
    phase: Phase,
    picker: Option<Picker>,
    /// How many times the settle check found a hidden window still mapped.
    settle_retries: u32,
    hidden: Vec<u32>,
    /// Windows asked to come back and not yet seen on screen.
    restoring: Vec<u32>,
    restore_retries: u32,
    status: String,
    /// The last screenshot saved by this window, for Open and Show in Files.
    saved: Option<PathBuf>,
    /// Starts a program with one path; replaced in tests.
    opener: Opener,
    /// Begin the capture on the first event (from `--take`).
    pending_take: bool,
    /// A `--take` capture is under way and the window manager may not have
    /// listed this app's windows yet, so an empty hidden list is looked at
    /// again before the grab.
    startup_take: bool,
    startup_retries: u32,
    focused: Option<usize>,
    font: Font,
    /// Counts countdowns started, so each one has its own timer id.
    countdown_generation: u64,
}

impl ScreenshotApp {
    pub fn new(backend: Box<dyn Backend>, pictures: Option<PathBuf>) -> Self {
        let mut main_items = Vec::new();
        let third = (WIDTH as i32 - 2 * MARGIN - 2 * GAP) / 3;
        for (index, mode) in Mode::ALL.into_iter().enumerate() {
            let bounds = Rect {
                x: MARGIN + index as i32 * (third + GAP),
                y: 30,
                width: third as u32,
                height: 26,
            };
            let id = FIRST_CONTROL_ID + main_items.len() as u64;
            main_items.push(Item::new(
                id,
                mode.label(),
                mode.accessible_name(),
                Action::Mode(mode),
                bounds,
            ));
        }
        for (index, delay) in Delay::ALL.into_iter().enumerate() {
            let bounds = Rect {
                x: MARGIN + index as i32 * (third + GAP),
                y: 86,
                width: third as u32,
                height: 26,
            };
            let id = FIRST_CONTROL_ID + main_items.len() as u64;
            main_items.push(Item::new(
                id,
                delay.label(),
                delay.accessible_name(),
                Action::Delay(delay),
                bounds,
            ));
        }
        let id = FIRST_CONTROL_ID + main_items.len() as u64;
        main_items.push(Item::new(
            id,
            "Take Screenshot",
            "Take screenshot",
            Action::Take,
            Rect {
                x: (WIDTH as i32 - 200) / 2,
                y: 126,
                width: 200,
                height: 28,
            },
        ));
        let half = (WIDTH as i32 - 2 * MARGIN - GAP) / 2;
        for (index, (label, name, action)) in [
            (
                "Open",
                "Open the last screenshot in the Image Viewer",
                Action::OpenSaved,
            ),
            (
                "Show in Files",
                "Show the folder of the last screenshot in Files",
                Action::ShowSaved,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let id = FIRST_CONTROL_ID + main_items.len() as u64;
            main_items.push(Item::new(
                id,
                label,
                name,
                action,
                Rect {
                    x: MARGIN + index as i32 * (half + GAP),
                    y: 190,
                    width: half as u32,
                    height: 26,
                },
            ));
        }
        let mut app = Self {
            backend,
            pictures,
            main_items,
            mode: Mode::Screen,
            delay: Delay::Immediate,
            phase: Phase::Idle,
            picker: None,
            settle_retries: 0,
            hidden: Vec::new(),
            restoring: Vec::new(),
            restore_retries: 0,
            status: String::new(),
            saved: None,
            opener: Box::new(open_with_program),
            pending_take: false,
            startup_take: false,
            startup_retries: 0,
            focused: None,
            font: Font::system(13.0),
            countdown_generation: 0,
        };
        app.sync();
        app
    }

    /// The timer id of the countdown that is running now.
    fn countdown_timer(&self) -> u64 {
        COUNTDOWN_TIMER_BASE.wrapping_add(self.countdown_generation)
    }

    fn items(&self) -> &[Item] {
        match &self.picker {
            Some(picker) => &picker.items,
            None => &self.main_items,
        }
    }

    fn items_mut(&mut self) -> &mut Vec<Item> {
        match &mut self.picker {
            Some(picker) => &mut picker.items,
            None => &mut self.main_items,
        }
    }

    fn is_idle(&self) -> bool {
        self.phase == Phase::Idle
    }

    /// Shows the selected mode and delay, and enables what the state allows.
    fn sync(&mut self) {
        let (mode, delay) = (self.mode, self.delay);
        let counting = self.counting();
        let has_saved = self.saved.is_some() && self.picker.is_none();
        let selection = self.picker.as_ref().and_then(Picker::selection).is_some();
        for item in self.items_mut() {
            match item.action {
                Action::Mode(choice) => {
                    item.button.variant = if choice == mode {
                        ButtonPlateVariant::Default
                    } else {
                        ButtonPlateVariant::Regular
                    };
                }
                Action::Delay(choice) => {
                    item.button.variant = if choice == delay {
                        ButtonPlateVariant::Default
                    } else {
                        ButtonPlateVariant::Regular
                    };
                }
                Action::SaveSelection => item.button.enabled = selection,
                // While counting down, the same button cancels the countdown.
                Action::Take => {
                    let (label, name) = if counting {
                        ("Cancel", "Cancel the countdown")
                    } else {
                        ("Take Screenshot", "Take screenshot")
                    };
                    item.button.label = label.into();
                    item.accessible_name = name;
                }
                Action::CancelRegion => {}
                Action::OpenSaved | Action::ShowSaved => item.button.enabled = has_saved,
            }
        }
    }

    fn counting(&self) -> bool {
        matches!(self.phase, Phase::Countdown { .. })
    }

    /// Moves focus to the next (or previous) enabled control, wrapping round;
    /// a disabled button is never a stop.
    fn move_focus(&mut self, forward: bool) {
        let count = self.items().len();
        let mut next = self.focused;
        for _ in 0..count {
            next = Some(match next {
                Some(current) if forward => (current + 1) % count,
                Some(current) => (current + count - 1) % count,
                None if forward => 0,
                None => count - 1,
            });
            if next.is_some_and(|index| self.items()[index].button.enabled) {
                self.set_focus(next);
                return;
            }
        }
    }

    /// Moves keyboard focus. Reports whether the visible focus changed.
    fn set_focus(&mut self, index: Option<usize>) -> bool {
        let mut changed = false;
        for (position, item) in self.items_mut().iter_mut().enumerate() {
            let focused = index == Some(position);
            if item.button.focused != focused {
                item.button.focused = focused;
                changed = true;
            }
        }
        self.focused = index;
        changed
    }

    fn action_for(&self, id: u64) -> Option<Action> {
        self.items()
            .iter()
            .find(|item| item.button.id == id && item.button.enabled)
            .map(|item| item.action)
    }

    fn run(&mut self, action: Action, control: &mut Control) {
        match action {
            Action::Mode(mode) => {
                if self.is_idle() {
                    self.mode = mode;
                }
            }
            Action::Delay(delay) => {
                if self.is_idle() {
                    self.delay = delay;
                }
            }
            Action::Take if self.counting() => self.cancel_countdown(control),
            Action::Take => self.take(control),
            Action::SaveSelection => self.save_selection(control),
            Action::CancelRegion => self.cancel_region(control),
            Action::OpenSaved => self.open_saved(false),
            Action::ShowSaved => self.open_saved(true),
        }
        self.sync();
        control.request_redraw();
    }

    /// Opens the last saved screenshot (or its folder) in the program that
    /// handles it, and says so in the status line when that fails.
    fn open_saved(&mut self, folder: bool) {
        let Some(path) = self.saved.clone() else {
            return;
        };
        let (program, target) = if folder {
            ("slopos-files", path.parent().map(Path::to_path_buf))
        } else {
            ("slopos-image-viewer", Some(path))
        };
        let Some(target) = target else {
            self.status = "The screenshot has no folder to show".into();
            return;
        };
        if let Err(error) = (self.opener)(program, &target) {
            self.status = format!("Could not open it: {error}");
        }
    }

    /// Applies the command-line start options.
    pub fn with_start(mut self, options: StartOptions) -> Self {
        if let Some(mode) = options.mode {
            self.mode = mode;
        }
        self.pending_take = options.take;
        self.sync();
        self
    }

    fn take(&mut self, control: &mut Control) {
        if !self.is_idle() {
            return;
        }
        if self.pictures.is_none() {
            self.status = "No Pictures folder is available".into();
            return;
        }
        let seconds = self.delay.seconds();
        if seconds == 0 {
            self.begin_capture(control);
        } else {
            self.countdown_generation = self.countdown_generation.wrapping_add(1);
            self.phase = Phase::Countdown { remaining: seconds };
            self.status = countdown_text(seconds);
            control.start_timer(SECOND, self.countdown_timer());
        }
        self.sync();
    }

    /// One countdown tick. A tick from an earlier, cancelled countdown is ignored.
    fn tick(&mut self, id: u64, control: &mut Control) {
        let Phase::Countdown { remaining } = self.phase else {
            return;
        };
        if id != self.countdown_timer() {
            return;
        }
        if remaining > 1 {
            self.phase = Phase::Countdown {
                remaining: remaining - 1,
            };
            self.status = countdown_text(remaining - 1);
            control.start_timer(SECOND, self.countdown_timer());
        } else {
            self.begin_capture(control);
        }
        self.sync();
        control.request_redraw();
    }

    /// Stops a running countdown. Nothing is captured or saved.
    fn cancel_countdown(&mut self, control: &mut Control) {
        if !self.counting() {
            return;
        }
        self.phase = Phase::Idle;
        self.status = "Screenshot cancelled".into();
        self.sync();
        control.request_redraw();
    }

    fn begin_capture(&mut self, control: &mut Control) {
        self.phase = Phase::Idle;
        match self.mode {
            Mode::Window => {
                // The app keeps its window: the user chose another one.
                match self.backend.grab_active_window() {
                    Ok(image) => self.save(&image),
                    Err(error) => self.status = failure(&error),
                }
            }
            Mode::Screen | Mode::Region => {
                // A restore check from the capture before this one must not
                // show these windows again while this capture settles.
                self.restoring.clear();
                self.hidden = self.backend.hide_own_windows();
                self.settle_retries = 0;
                self.phase = Phase::Settling { mode: self.mode };
                self.status = "Taking screenshot...".into();
                control.start_timer(SETTLE, SETTLE_TIMER);
            }
        }
        self.sync();
        control.request_redraw();
    }

    fn settled(&mut self, control: &mut Control) {
        let Phase::Settling { mode } = self.phase else {
            return;
        };
        // The window manager may not have unmapped our windows yet. Look
        // again shortly, so the picture never contains this app.
        if self.startup_take && self.hidden.is_empty() {
            // The first event runs before the window manager lists our window.
            // Look again a bounded number of times; a capture that cannot
            // confirm the app is hidden would contain the app, so it stops.
            if self.startup_retries < SETTLE_RETRIES {
                self.startup_retries += 1;
                self.hidden = self.backend.hide_own_windows();
                control.start_timer(SETTLE_RETRY, SETTLE_TIMER);
                return;
            }
            self.startup_take = false;
            self.startup_retries = 0;
            self.phase = Phase::Idle;
            self.status = "Could not hide this window, so nothing was captured.".into();
            self.sync();
            control.request_redraw();
            return;
        }
        self.startup_take = false;
        self.startup_retries = 0;
        if self.backend.any_visible(&self.hidden) {
            if self.settle_retries < SETTLE_RETRIES {
                self.settle_retries += 1;
                // A window manager that was still mapping the window can drop
                // the first iconify request, so ask again.
                self.hidden = self.backend.hide_own_windows();
                control.start_timer(SETTLE_RETRY, SETTLE_TIMER);
                return;
            }
            // Still on screen after every look: a grab would contain this
            // app, so stop, show the windows again and say so.
            self.settle_retries = 0;
            self.phase = Phase::Idle;
            self.status = "This window would not hide, so nothing was captured.".into();
            self.restore_windows(control);
            self.sync();
            control.request_redraw();
            return;
        }
        self.settle_retries = 0;
        let grab = self.backend.grab_screen();
        self.phase = Phase::Idle;
        match grab {
            Err(error) => self.status = failure(&error),
            Ok(screen) if mode == Mode::Region => {
                if let Err(error) = self.enter_picker(screen, control) {
                    self.status = error;
                }
            }
            Ok(screen) => self.save(&screen),
        }
        // Resize first, then restore: asking a window manager to show a
        // window while it is also being resized can leave it iconified.
        self.restore_windows(control);
        self.sync();
        control.request_redraw();
    }

    fn restore_windows(&mut self, control: &mut Control) {
        if !self.hidden.is_empty() {
            self.restoring = std::mem::take(&mut self.hidden);
            self.restore_retries = 0;
            self.backend.show_windows(&self.restoring);
            control.start_timer(RESTORE_CHECK, RESTORE_TIMER);
        }
    }

    /// A window manager can drop a show request that races a resize or the
    /// end of an iconify. Confirm the windows came back; if not, ask again.
    fn restore_checked(&mut self, control: &mut Control) {
        if self.restoring.is_empty() {
            return;
        }
        // Only the windows still missing are asked again: one that came back
        // must not hide the others that did not.
        let backend = &mut self.backend;
        let missing: Vec<u32> = self
            .restoring
            .iter()
            .copied()
            .filter(|&window| !backend.any_visible(&[window]))
            .collect();
        if missing.is_empty() || self.restore_retries >= RESTORE_RETRIES {
            self.restoring.clear();
            return;
        }
        self.restoring = missing;
        self.restore_retries += 1;
        self.backend.show_windows(&self.restoring);
        control.start_timer(RESTORE_CHECK, RESTORE_TIMER);
    }

    fn save(&mut self, image: &RgbaImage) {
        let Some(dir) = self.pictures.clone() else {
            self.status = "No Pictures folder is available".into();
            return;
        };
        self.status = match paths::save_png(image, &dir, unix_now()) {
            Ok(path) => {
                let text = format!(
                    "Saved {}",
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default()
                );
                self.saved = Some(path);
                text
            }
            Err(error) => format!("Could not save the screenshot: {error}"),
        };
    }

    fn enter_picker(&mut self, screen: RgbaImage, control: &mut Control) -> Result<(), String> {
        let (width, height) = screen.dimensions();
        let shown = fit_within((width, height), PICKER_MAX);
        let preview = Preview::new((width, height), shown).ok_or("The screen has no size")?;
        let preview_image = Image::from_rgba(width, height, screen.as_raw().clone())
            .and_then(|image| image.scaled(shown.0, shown.1))
            .map_err(|error| format!("Could not show the screen: {error}"))?;
        let toolbar_y = shown.1 as i32 + 9;
        let items = vec![
            Item::new(
                FIRST_CONTROL_ID,
                "Save selection",
                "Save selection",
                Action::SaveSelection,
                Rect {
                    x: MARGIN,
                    y: toolbar_y,
                    width: 150,
                    height: 26,
                },
            ),
            Item::new(
                FIRST_CONTROL_ID + 1,
                "Cancel",
                "Cancel region selection",
                Action::CancelRegion,
                Rect {
                    x: MARGIN + 150 + GAP,
                    y: toolbar_y,
                    width: 100,
                    height: 26,
                },
            ),
        ];
        control.set_geometry(Rect {
            x: 0,
            y: 0,
            width: shown.0.max(WIDTH),
            height: shown.1 + TOOLBAR,
        });
        self.picker = Some(Picker {
            screen,
            preview,
            preview_image,
            items,
            drag: None,
            dragging: false,
        });
        self.phase = Phase::Picking;
        self.focused = None;
        self.status = REGION_HINT.into();
        Ok(())
    }

    fn leave_picker(&mut self, control: &mut Control) {
        self.picker = None;
        self.phase = Phase::Idle;
        self.focused = None;
        control.set_geometry(Rect {
            x: 0,
            y: 0,
            width: WIDTH,
            height: HEIGHT,
        });
    }

    fn save_selection(&mut self, control: &mut Control) {
        let Some(picker) = self.picker.as_ref() else {
            return;
        };
        let Some(rect) = picker.selection() else {
            self.status = REGION_HINT.into();
            return;
        };
        let cropped = image::imageops::crop_imm(
            &picker.screen,
            rect.x as u32,
            rect.y as u32,
            rect.width,
            rect.height,
        )
        .to_image();
        self.leave_picker(control);
        self.save(&cropped);
        self.sync();
        control.request_redraw();
    }

    fn cancel_region(&mut self, control: &mut Control) {
        if self.picker.is_none() {
            return;
        }
        self.leave_picker(control);
        self.status = "Region selection cancelled".into();
        self.sync();
        control.request_redraw();
    }

    /// Drag handling for the region picker. Reports whether the selection changed.
    fn drag(&mut self, event: &Event) -> bool {
        let Some(picker) = self.picker.as_mut() else {
            return false;
        };
        match *event {
            Event::PointerPressed {
                x,
                y,
                button: PointerButton::Primary,
            } if picker.preview.contains(x, y) => {
                picker.drag = Some(Drag {
                    anchor: (x, y),
                    cursor: (x, y),
                });
                picker.dragging = true;
                true
            }
            Event::PointerMoved { x, y } if picker.dragging => {
                if let Some(drag) = picker.drag.as_mut() {
                    drag.cursor = (x, y);
                }
                true
            }
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Primary,
            } if picker.dragging => {
                picker.dragging = false;
                if let Some(drag) = picker.drag.as_mut() {
                    drag.cursor = (x, y);
                }
                true
            }
            _ => false,
        }
    }

    fn paint_main(&self, surface: &RasterSurface) {
        let _ = surface.clear(WINDOW_BACKGROUND);
        self.text(surface, "Mode", MARGIN, 10);
        self.text(surface, "Delay", MARGIN, 66);
        for item in &self.main_items {
            let _ = item.button.paint(surface, &self.font);
        }
        self.text(surface, &self.status, MARGIN, 170);
        self.text(surface, NOTICE, MARGIN, 230);
        let folder = match &self.pictures {
            Some(path) => format!(
                "Saves to {}",
                paths::shorten(&path.display().to_string(), 52)
            ),
            None => "No Pictures folder is available".into(),
        };
        self.text(surface, &folder, MARGIN, 252);
    }

    fn paint_picker(&self, surface: &RasterSurface, picker: &Picker) {
        let _ = surface.clear(WINDOW_BACKGROUND);
        let _ = surface.draw_image(&picker.preview_image, 0, 0);
        if let Some(outline) = picker.outline() {
            let _ = surface.stroke_rect(outline, Color::BLACK);
            if outline.width > 2 && outline.height > 2 {
                let inner = Rect {
                    x: outline.x + 1,
                    y: outline.y + 1,
                    width: outline.width - 2,
                    height: outline.height - 2,
                };
                let _ = surface.stroke_rect(inner, Color::WHITE);
            }
        }
        for item in &picker.items {
            let _ = item.button.paint(surface, &self.font);
        }
        let size = match picker.selection() {
            Some(rect) => format!("{} x {}", rect.width, rect.height),
            None => "Drag to select".into(),
        };
        self.text(surface, &size, 282, picker.preview.shown.1 as i32 + 14);
    }

    fn text(&self, surface: &RasterSurface, text: &str, x: i32, y: i32) {
        let _ = surface.draw_text(text, x, y, &self.font, Color::BLACK);
    }
}

fn countdown_text(seconds: u32) -> String {
    if seconds == 1 {
        "Capturing in 1 second...".into()
    } else {
        format!("Capturing in {seconds} seconds...")
    }
}

/// What the user sees when a capture fails.
fn failure(error: &CaptureError) -> String {
    match error {
        CaptureError::OwnWindowActive => {
            "Screenshot is the active window. Click the window to capture first".into()
        }
        CaptureError::NoActiveWindow => "No window is active".into(),
        other => format!("Could not take the screenshot: {other}"),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

impl App for ScreenshotApp {
    fn event(&mut self, event: &Event, control: &mut Control) {
        if self.pending_take && !matches!(event, Event::CloseRequested) {
            self.pending_take = false;
            self.startup_take = true;
            self.run(Action::Take, control);
        }
        match event {
            Event::CloseRequested => {
                self.restore_windows(control);
                control.quit();
            }
            Event::Timer(id) if *id >= COUNTDOWN_TIMER_BASE => self.tick(*id, control),
            Event::Timer(SETTLE_TIMER) => self.settled(control),
            Event::Timer(RESTORE_TIMER) => self.restore_checked(control),
            Event::KeyPressed {
                key: Key::Escape, ..
            } if self.counting() => self.cancel_countdown(control),
            Event::KeyPressed {
                key: Key::Escape, ..
            } if self.picker.is_some() => self.cancel_region(control),
            Event::KeyPressed {
                key: Key::Tab,
                modifiers,
            } => {
                self.move_focus(!modifiers.shift);
                control.request_redraw();
            }
            Event::KeyPressed { key, .. } if matches!(key, Key::Enter | Key::Space) => {
                match (self.focused, key) {
                    (Some(index), _) => {
                        let item = &self.items()[index];
                        if item.button.enabled {
                            let action = item.action;
                            self.run(action, control);
                        }
                    }
                    (None, Key::Enter) if self.picker.is_some() => self.save_selection(control),
                    _ => {}
                }
            }
            Event::Accessibility(AccessibilityRequest::Click(id)) => {
                if let Some(action) = self.action_for(*id) {
                    self.run(action, control);
                }
            }
            Event::Accessibility(AccessibilityRequest::Focus(id)) => {
                let index = self.items().iter().position(|item| item.button.id == *id);
                if self.set_focus(index) {
                    control.request_redraw();
                }
            }
            _ => {
                let mut changed = self.drag(event);
                if changed {
                    self.sync();
                }
                let mut activated = None;
                for (index, item) in self.items_mut().iter_mut().enumerate() {
                    match item.button.handle(event) {
                        ButtonOutcome::Activated => activated = Some(index),
                        ButtonOutcome::Changed => changed = true,
                        ButtonOutcome::Ignored => {}
                    }
                }
                if let Some(index) = activated {
                    let action = self.items()[index].action;
                    self.run(action, control);
                }
                if changed {
                    control.request_redraw();
                }
            }
        }
    }

    fn paint(&mut self, surface: &RasterSurface) {
        match &self.picker {
            Some(picker) => self.paint_picker(surface, picker),
            None => self.paint_main(surface),
        }
    }

    fn accessibility(&self) -> Option<accesskit::TreeUpdate> {
        use accesskit::{Node, NodeId, Role, Toggled, TreeId, TreeInfo, TreeUpdate};
        let mut root = Node::new(Role::Window);
        root.set_label("Screenshot");
        let mut nodes = vec![(NodeId(STATUS_NODE), text_label(self.status.clone()))];
        let mut children = vec![NodeId(STATUS_NODE)];
        match &self.picker {
            Some(_) => {
                let mut preview = Node::new(Role::Image);
                preview.set_label("Captured screen. Drag over it to select a region");
                nodes.push((NodeId(PREVIEW_NODE), preview));
                children.push(NodeId(PREVIEW_NODE));
            }
            None => {
                nodes.push((NodeId(NOTICE_NODE), text_label(NOTICE)));
                children.push(NodeId(NOTICE_NODE));
            }
        }
        for item in self.items() {
            let mut node = item.button.accessibility_node();
            node.set_label(item.accessible_name);
            match item.action {
                Action::Mode(mode) => node.set_toggled(if mode == self.mode {
                    Toggled::True
                } else {
                    Toggled::False
                }),
                Action::Delay(delay) => node.set_toggled(if delay == self.delay {
                    Toggled::True
                } else {
                    Toggled::False
                }),
                _ => {}
            }
            nodes.push((NodeId(item.button.id), node));
            children.push(NodeId(item.button.id));
        }
        root.set_children(children);
        nodes.insert(0, (NodeId(ROOT_NODE), root));
        let focus = self
            .focused
            .map(|index| NodeId(self.items()[index].button.id))
            .unwrap_or(NodeId(ROOT_NODE));
        Some(TreeUpdate {
            nodes,
            tree: Some(TreeInfo::new(NodeId(ROOT_NODE))),
            tree_id: TreeId::ROOT,
            focus,
        })
    }
}

/// The Pictures folder for this user, from the environment and `user-dirs.dirs`.
fn pictures_folder() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".config")));
    let user_dirs = config.and_then(|dir| std::fs::read_to_string(dir.join("user-dirs.dirs")).ok());
    paths::pictures_dir(
        std::env::var("XDG_PICTURES_DIR").ok().as_deref(),
        user_dirs.as_deref(),
        home.as_deref(),
    )
}

/// `--capture-screen FILE`: write the whole screen to FILE as PNG and exit.
/// For scripts and QA; it does not show a window.
/// An existing file is refused, never overwritten: there is no prompt on
/// the command line, so the only safe answer is no.
fn capture_screen_to(backend: &mut dyn Backend, path: &Path) -> Result<(), String> {
    if path.exists() {
        return Err(format!(
            "{} already exists and will not be overwritten",
            path.display()
        ));
    }
    let image = backend.grab_screen().map_err(|error| error.to_string())?;
    let bytes = paths::encode_png(&image)?;
    paths::write_new_file(path, &bytes).map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => format!(
            "{} already exists and will not be overwritten",
            path.display()
        ),
        _ => error.to_string(),
    })
}

fn main() {
    env_logger_init();
    if let Some(path) = argument("--capture-screen") {
        if let Err(error) = capture_screen_to(&mut X11Backend::default(), Path::new(&path)) {
            eprintln!("slopos-screenshot: {error}");
            std::process::exit(1);
        }
        return;
    }
    let mut options = WindowOptions::new("Screenshot", capture::APP_ID, WIDTH, HEIGHT);
    options.resizable = false;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let start = match StartOptions::parse(&args) {
        Ok(start) => start,
        Err(error) => {
            eprintln!("slopos-screenshot: {error}");
            std::process::exit(2);
        }
    };
    let app =
        ScreenshotApp::new(Box::new(X11Backend::default()), pictures_folder()).with_start(start);
    if let Err(error) = platform::run(options, app, |_| {}) {
        eprintln!("slopos-screenshot: {error}");
        std::process::exit(1);
    }
}

/// Starts `program` with one path argument, detached.
fn open_with_program(program: &str, path: &Path) -> Result<(), String> {
    slopos_core::process::launch_os(program, &[path.as_os_str()]).map(|_| ())
}

fn argument(name: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == name {
            return args.next();
        }
    }
    None
}

fn env_logger_init() {
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = env_logger::try_init();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::GenericImageView;
    use slopos_ui::event::{Modifiers, PointerButton};
    use slopos_ui::foundation::geometry::Scale;
    use std::cell::RefCell;
    use std::rc::Rc;

    type ShownLog = Rc<RefCell<Vec<u32>>>;

    /// A backend with a fixed screen and window. The app owns it, so the
    /// windows it showed are logged in a shared cell that tests keep.
    struct FakeBackend {
        screen: RgbaImage,
        window: Result<RgbaImage, CaptureError>,
        screen_error: Option<CaptureError>,
        shown: ShownLog,
        /// How many visibility checks still report a mapped window.
        visible_checks: u32,
        /// Calls of `hide_own_windows` that find no window yet.
        unlisted_calls: u32,
    }

    impl FakeBackend {
        fn new(width: u32, height: u32) -> Self {
            Self {
                screen: RgbaImage::from_pixel(width, height, image::Rgba([200, 30, 30, 255])),
                window: Ok(RgbaImage::from_pixel(40, 30, image::Rgba([1, 2, 3, 255]))),
                screen_error: None,
                shown: ShownLog::default(),
                visible_checks: 0,
                unlisted_calls: 0,
            }
        }
    }

    impl Backend for FakeBackend {
        fn grab_screen(&mut self) -> Result<RgbaImage, CaptureError> {
            match self.screen_error.take() {
                Some(error) => Err(error),
                None => Ok(self.screen.clone()),
            }
        }

        fn grab_active_window(&mut self) -> Result<RgbaImage, CaptureError> {
            self.window.clone()
        }

        fn hide_own_windows(&mut self) -> Vec<u32> {
            if self.unlisted_calls > 0 {
                self.unlisted_calls -= 1;
                return Vec::new();
            }
            vec![7]
        }

        fn show_windows(&mut self, windows: &[u32]) {
            self.shown.borrow_mut().extend_from_slice(windows);
        }

        fn any_visible(&mut self, _windows: &[u32]) -> bool {
            if self.visible_checks == 0 {
                return false;
            }
            self.visible_checks -= 1;
            true
        }
    }

    /// Creates a temporary Pictures folder and an app that saves into it.
    fn app_with(backend: FakeBackend) -> (ScreenshotApp, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let app = ScreenshotApp::new(Box::new(backend), Some(dir.path().to_path_buf()));
        (app, dir)
    }

    fn press(app: &mut ScreenshotApp, control: &mut Control, label: &str) {
        let bounds = app
            .items()
            .iter()
            .find(|item| item.button.label == label)
            .map(|item| item.button.bounds)
            .unwrap_or_else(|| panic!("no control labelled {label}"));
        let (x, y) = (bounds.x + 5, bounds.y + 5);
        app.event(&Event::PointerMoved { x, y }, control);
        app.event(
            &Event::PointerPressed {
                x,
                y,
                button: PointerButton::Primary,
            },
            control,
        );
        app.event(
            &Event::PointerReleased {
                x,
                y,
                button: PointerButton::Primary,
            },
            control,
        );
    }

    fn saved_files(dir: &tempfile::TempDir) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        files
    }

    fn timer(app: &mut ScreenshotApp, id: u64) {
        app.event(&Event::Timer(id), &mut Control::default());
    }

    type Opened = Rc<RefCell<Vec<(String, PathBuf)>>>;

    fn recording_opener(app: &mut ScreenshotApp, fail: bool) -> Opened {
        let log = Opened::default();
        let sink = log.clone();
        app.opener = Box::new(move |program, path| {
            sink.borrow_mut()
                .push((program.to_string(), path.to_path_buf()));
            if fail {
                Err("not installed".into())
            } else {
                Ok(())
            }
        });
        log
    }

    fn enabled(app: &ScreenshotApp, label: &str) -> bool {
        app.items()
            .iter()
            .find(|item| item.button.label == label)
            .map(|item| item.button.enabled)
            .unwrap_or_else(|| panic!("no control labelled {label}"))
    }

    #[test]
    fn open_and_show_in_files_wait_for_a_saved_screenshot_then_open_it() {
        let (mut app, dir) = app_with(FakeBackend::new(200, 100));
        let opened = recording_opener(&mut app, false);
        let mut control = Control::default();
        press(&mut app, &mut control, "Window");
        assert!(!enabled(&app, "Open") && !enabled(&app, "Show in Files"));
        press(&mut app, &mut control, "Open");
        assert!(
            opened.borrow().is_empty(),
            "a disabled button opened something"
        );
        press(&mut app, &mut control, "Take Screenshot");
        let saved = saved_files(&dir);
        assert_eq!(saved.len(), 1);
        assert!(enabled(&app, "Open") && enabled(&app, "Show in Files"));
        press(&mut app, &mut control, "Open");
        press(&mut app, &mut control, "Show in Files");
        let opened = opened.borrow();
        assert_eq!(
            opened[0],
            ("slopos-image-viewer".to_string(), saved[0].clone())
        );
        assert_eq!(
            opened[1],
            ("slopos-files".to_string(), dir.path().to_path_buf())
        );
    }

    #[test]
    fn a_program_that_cannot_start_is_reported_in_the_status_line() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        let _ = recording_opener(&mut app, true);
        let mut control = Control::default();
        press(&mut app, &mut control, "Window");
        press(&mut app, &mut control, "Take Screenshot");
        press(&mut app, &mut control, "Open");
        assert_eq!(app.status, "Could not open it: not installed");
    }

    #[test]
    fn start_options_choose_the_mode_and_take_on_the_first_event() {
        let dir = tempfile::tempdir().unwrap();
        let options = StartOptions::parse(&["--mode".to_string(), "window".to_string()]).unwrap();
        let app = ScreenshotApp::new(
            Box::new(FakeBackend::new(200, 100)),
            Some(dir.path().to_path_buf()),
        )
        .with_start(options);
        assert_eq!(app.mode, Mode::Window);
        assert!(!app.pending_take, "--take was not given");

        // Built directly: the command line refuses window mode with --take, but
        // the app's own behaviour on the first event is what is checked here.
        let options = StartOptions {
            mode: Some(Mode::Window),
            take: true,
        };
        let mut app = ScreenshotApp::new(
            Box::new(FakeBackend::new(200, 100)),
            Some(dir.path().to_path_buf()),
        )
        .with_start(options);
        assert!(saved_files(&dir).is_empty(), "captured before the app ran");
        app.event(&Event::PointerLeft, &mut Control::default());
        assert_eq!(saved_files(&dir).len(), 1);
        app.event(&Event::PointerLeft, &mut Control::default());
        assert_eq!(saved_files(&dir).len(), 1, "took a second screenshot");
    }

    #[test]
    fn closing_before_the_first_event_does_not_start_a_capture() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = ScreenshotApp::new(
            Box::new(FakeBackend::new(200, 100)),
            Some(dir.path().to_path_buf()),
        )
        .with_start(StartOptions {
            mode: None,
            take: true,
        });
        app.event(&Event::CloseRequested, &mut Control::default());
        assert!(saved_files(&dir).is_empty());
    }

    #[test]
    fn mode_and_delay_buttons_choose_the_capture() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "Window");
        press(&mut app, &mut control, "10 seconds");
        assert_eq!(app.mode, Mode::Window);
        assert_eq!(app.delay, Delay::Ten);
        press(&mut app, &mut control, "Region");
        assert_eq!(app.mode, Mode::Region);
    }

    #[test]
    fn window_mode_saves_the_active_window_as_png() {
        let mut backend = FakeBackend::new(200, 100);
        backend.window = Ok(RgbaImage::from_pixel(40, 30, image::Rgba([9, 9, 9, 255])));
        let (mut app, dir) = app_with(backend);
        let mut control = Control::default();
        press(&mut app, &mut control, "Window");
        press(&mut app, &mut control, "Take Screenshot");
        let files = saved_files(&dir);
        assert_eq!(files.len(), 1);
        assert_eq!(image::open(&files[0]).unwrap().dimensions(), (40, 30));
        assert!(app.status.starts_with("Saved Screenshot-"));
        assert!(app.hidden.is_empty(), "window mode must not hide the app");
    }

    #[test]
    fn the_screenshot_window_itself_is_not_captured_in_window_mode() {
        let mut backend = FakeBackend::new(200, 100);
        backend.window = Err(CaptureError::OwnWindowActive);
        let (mut app, dir) = app_with(backend);
        let mut control = Control::default();
        press(&mut app, &mut control, "Window");
        press(&mut app, &mut control, "Take Screenshot");
        assert!(saved_files(&dir).is_empty());
        assert!(app.status.contains("Click the window to capture first"));
    }

    #[test]
    fn delayed_screen_capture_counts_down_then_hides_and_saves() {
        let (mut app, dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "Screen");
        press(&mut app, &mut control, "3 seconds");
        press(&mut app, &mut control, "Take Screenshot");
        assert_eq!(app.phase, Phase::Countdown { remaining: 3 });
        countdown_tick(&mut app);
        assert_eq!(app.phase, Phase::Countdown { remaining: 2 });
        countdown_tick(&mut app);
        assert_eq!(app.phase, Phase::Countdown { remaining: 1 });
        countdown_tick(&mut app);
        assert_eq!(app.phase, Phase::Settling { mode: Mode::Screen });
        assert_eq!(
            app.hidden,
            vec![7],
            "the app windows are hidden while settling"
        );
        timer(&mut app, SETTLE_TIMER);
        assert_eq!(app.phase, Phase::Idle);
        assert_eq!(saved_files(&dir).len(), 1);
        assert!(app.hidden.is_empty());
    }

    #[test]
    fn the_grab_waits_until_the_hidden_windows_are_unmapped() {
        let mut backend = FakeBackend::new(200, 100);
        backend.visible_checks = 3;
        let (mut app, dir) = app_with(backend);
        let mut control = Control::default();
        press(&mut app, &mut control, "Take Screenshot");
        for _ in 0..3 {
            timer(&mut app, SETTLE_TIMER);
            assert_eq!(app.phase, Phase::Settling { mode: Mode::Screen });
            assert!(saved_files(&dir).is_empty(), "captured while still mapped");
        }
        timer(&mut app, SETTLE_TIMER);
        assert_eq!(app.phase, Phase::Idle);
        assert_eq!(saved_files(&dir).len(), 1);
        assert_eq!(app.settle_retries, 0);
    }

    #[test]
    fn a_startup_take_waits_until_the_window_manager_lists_the_window() {
        let mut backend = FakeBackend::new(200, 100);
        backend.unlisted_calls = 2;
        let (app, dir) = app_with(backend);
        let mut app = app.with_start(StartOptions {
            mode: Some(Mode::Screen),
            take: true,
        });
        let mut control = Control::default();
        app.event(&Event::Wake, &mut control);
        assert!(app.hidden.is_empty());
        timer(&mut app, SETTLE_TIMER);
        assert!(saved_files(&dir).is_empty(), "no window listed yet");
        timer(&mut app, SETTLE_TIMER);
        assert!(saved_files(&dir).is_empty(), "still not listed");
        timer(&mut app, SETTLE_TIMER);
        assert_eq!(saved_files(&dir).len(), 1);
    }

    #[test]
    fn a_startup_take_that_never_finds_its_window_captures_nothing() {
        let mut backend = FakeBackend::new(200, 100);
        backend.unlisted_calls = u32::MAX;
        let (app, dir) = app_with(backend);
        let mut app = app.with_start(StartOptions {
            mode: Some(Mode::Screen),
            take: true,
        });
        let mut control = Control::default();
        app.event(&Event::Wake, &mut control);
        for _ in 0..=SETTLE_RETRIES {
            timer(&mut app, SETTLE_TIMER);
        }
        assert_eq!(app.phase, Phase::Idle);
        assert!(saved_files(&dir).is_empty());
        assert!(app.status.contains("nothing was captured"));
    }

    #[test]
    fn a_startup_take_that_finds_its_window_on_the_last_look_still_checks_it_is_hidden() {
        let mut backend = FakeBackend::new(200, 100);
        backend.unlisted_calls = SETTLE_RETRIES;
        backend.visible_checks = 1;
        let (app, dir) = app_with(backend);
        let mut app = app.with_start(StartOptions {
            mode: Some(Mode::Screen),
            take: true,
        });
        let mut control = Control::default();
        app.event(&Event::Wake, &mut control);
        for _ in 0..SETTLE_RETRIES {
            timer(&mut app, SETTLE_TIMER);
            assert!(saved_files(&dir).is_empty());
        }
        // Listed now, but still on screen once: one more look, then the grab.
        timer(&mut app, SETTLE_TIMER);
        assert!(saved_files(&dir).is_empty(), "visibility was checked");
        timer(&mut app, SETTLE_TIMER);
        assert_eq!(saved_files(&dir).len(), 1);
    }

    #[test]
    fn a_window_that_never_unmaps_stops_the_capture_and_comes_back() {
        let mut backend = FakeBackend::new(200, 100);
        backend.visible_checks = u32::MAX;
        let (mut app, dir) = app_with(backend);
        let mut control = Control::default();
        press(&mut app, &mut control, "Take Screenshot");
        for _ in 0..SETTLE_RETRIES {
            timer(&mut app, SETTLE_TIMER);
            assert!(saved_files(&dir).is_empty());
        }
        timer(&mut app, SETTLE_TIMER);
        assert_eq!(app.phase, Phase::Idle, "gave up waiting after the bound");
        assert!(saved_files(&dir).is_empty(), "a picture with the app in it");
        assert!(app.status.contains("nothing was captured"));
        assert_eq!(app.hidden.len(), 0, "the windows are being shown again");
    }

    #[test]
    fn a_failed_screen_grab_restores_the_app_windows() {
        let shown = ShownLog::default();
        let mut backend = FakeBackend::new(200, 100);
        backend.screen_error = Some(CaptureError::Display("no server".into()));
        backend.shown = shown.clone();
        let (mut app, dir) = app_with(backend);
        let mut control = Control::default();
        press(&mut app, &mut control, "Take Screenshot");
        timer(&mut app, SETTLE_TIMER);
        assert!(saved_files(&dir).is_empty());
        assert_eq!(app.phase, Phase::Idle);
        assert!(app.status.contains("no server"));
        assert_eq!(*shown.borrow(), vec![7]);
    }

    #[test]
    fn taking_a_screenshot_without_a_pictures_folder_is_refused() {
        let mut app = ScreenshotApp::new(Box::new(FakeBackend::new(200, 100)), None);
        press(&mut app, &mut Control::default(), "Take Screenshot");
        assert_eq!(app.phase, Phase::Idle);
        assert_eq!(app.status, "No Pictures folder is available");
    }

    #[test]
    fn region_drag_crops_the_selected_pixels() {
        let (mut app, dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "Region");
        press(&mut app, &mut control, "Take Screenshot");
        timer(&mut app, SETTLE_TIMER);
        assert_eq!(app.phase, Phase::Picking);
        // The picker shows the whole 200x100 screen unscaled, so preview points map 1:1.
        app.event(
            &Event::PointerPressed {
                x: 10,
                y: 10,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        app.event(&Event::PointerMoved { x: 60, y: 40 }, &mut control);
        app.event(
            &Event::PointerReleased {
                x: 60,
                y: 40,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        let save = app.picker.as_ref().unwrap().items[0].button.enabled;
        assert!(save, "save should be enabled once a region is selected");
        press(&mut app, &mut control, "Save selection");
        let files = saved_files(&dir);
        assert_eq!(files.len(), 1);
        assert_eq!(image::open(&files[0]).unwrap().dimensions(), (50, 30));
        assert_eq!(app.phase, Phase::Idle);
        assert!(app.picker.is_none());
    }

    #[test]
    fn escape_cancels_the_region_picker_without_saving() {
        let (mut app, dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "Region");
        press(&mut app, &mut control, "Take Screenshot");
        timer(&mut app, SETTLE_TIMER);
        app.event(
            &Event::KeyPressed {
                key: Key::Escape,
                modifiers: Modifiers::default(),
            },
            &mut control,
        );
        assert!(app.picker.is_none());
        assert_eq!(app.status, "Region selection cancelled");
        assert!(saved_files(&dir).is_empty());
    }

    #[test]
    fn a_click_without_a_drag_does_not_enable_saving() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "Region");
        press(&mut app, &mut control, "Take Screenshot");
        timer(&mut app, SETTLE_TIMER);
        let (x, y) = (30, 30);
        app.event(
            &Event::PointerPressed {
                x,
                y,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        app.event(
            &Event::PointerReleased {
                x,
                y,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        assert!(!app.picker.as_ref().unwrap().items[0].button.enabled);
    }

    #[test]
    fn keyboard_moves_focus_and_space_activates_it() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        let tab = Event::KeyPressed {
            key: Key::Tab,
            modifiers: Modifiers::default(),
        };
        app.event(&tab, &mut control);
        assert_eq!(app.focused, Some(0));
        app.event(&tab, &mut control);
        assert_eq!(app.focused, Some(1));
        app.event(
            &Event::KeyPressed {
                key: Key::Space,
                modifiers: Modifiers::default(),
            },
            &mut control,
        );
        assert_eq!(app.mode, Mode::Window);
    }

    #[test]
    fn accessibility_names_every_control_and_reports_the_choices() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        press(&mut app, &mut Control::default(), "Window");
        let tree = app.accessibility().expect("tree");
        let nodes: Vec<&accesskit::Node> = tree.nodes.iter().map(|(_, node)| node).collect();
        for node in &nodes {
            if node.role() == accesskit::Role::Button {
                assert!(node.label().is_some(), "every button needs a label");
            }
        }
        let window = tree
            .nodes
            .iter()
            .find(|(id, _)| *id == accesskit::NodeId(FIRST_CONTROL_ID + 1))
            .map(|(_, node)| node)
            .expect("window mode node");
        assert_eq!(window.toggled(), Some(accesskit::Toggled::True));
        assert!(nodes.iter().any(|node| node.value() == Some(NOTICE)));
    }

    #[test]
    fn recording_is_stated_not_offered() {
        let (app, _dir) = app_with(FakeBackend::new(200, 100));
        let tree = app.accessibility().expect("tree");
        assert!(tree
            .nodes
            .iter()
            .all(|(_, node)| node.label().is_none_or(|label| !label.contains("ecord"))));
        assert!(tree
            .nodes
            .iter()
            .any(|(_, node)| node.value() == Some(NOTICE)));
    }

    #[test]
    fn closing_while_windows_are_hidden_shows_them_again() {
        let shown = ShownLog::default();
        let mut backend = FakeBackend::new(200, 100);
        backend.shown = shown.clone();
        let (mut app, _dir) = app_with(backend);
        let mut control = Control::default();
        press(&mut app, &mut control, "Take Screenshot");
        assert_eq!(app.phase, Phase::Settling { mode: Mode::Screen });
        app.event(&Event::CloseRequested, &mut control);
        assert_eq!(*shown.borrow(), vec![7]);
    }

    #[test]
    fn windows_that_do_not_come_back_are_asked_again_a_bounded_number_of_times() {
        let shown = ShownLog::default();
        let mut backend = FakeBackend::new(200, 100);
        backend.shown = shown.clone();
        let (mut app, _dir) = app_with(backend);
        let mut control = Control::default();
        press(&mut app, &mut control, "Take Screenshot");
        timer(&mut app, SETTLE_TIMER);
        assert_eq!(*shown.borrow(), vec![7], "asked once right away");
        // The fake reports the window as not visible, like a dropped request.
        for _ in 0..RESTORE_RETRIES + 5 {
            timer(&mut app, RESTORE_TIMER);
        }
        assert_eq!(
            shown.borrow().len(),
            1 + RESTORE_RETRIES as usize,
            "asks again only RESTORE_RETRIES times"
        );
        assert!(app.restoring.is_empty());
    }

    #[test]
    fn a_new_capture_cancels_the_restore_checks_of_the_one_before() {
        let shown = ShownLog::default();
        let mut backend = FakeBackend::new(200, 100);
        backend.shown = shown.clone();
        let (mut app, _dir) = app_with(backend);
        let mut control = Control::default();
        press(&mut app, &mut control, "Take Screenshot");
        timer(&mut app, SETTLE_TIMER);
        assert_eq!(
            app.restoring,
            vec![7],
            "restore of the first capture pending"
        );
        // A second capture starts before the restore check fires.
        press(&mut app, &mut control, "Take Screenshot");
        assert!(app.restoring.is_empty(), "the old restore is dropped");
        let before = shown.borrow().len();
        timer(&mut app, RESTORE_TIMER);
        assert_eq!(shown.borrow().len(), before, "no window shown mid-capture");
    }

    #[test]
    fn windows_that_came_back_are_not_asked_again() {
        let shown = ShownLog::default();
        let mut backend = FakeBackend::new(200, 100);
        backend.shown = shown.clone();
        let (mut app, _dir) = app_with(backend);
        let mut control = Control::default();
        press(&mut app, &mut control, "Take Screenshot");
        timer(&mut app, SETTLE_TIMER);
        // visible on the check after the show request
        app.backend = Box::new({
            let mut b = FakeBackend::new(200, 100);
            b.shown = shown.clone();
            b.visible_checks = 1;
            b
        });
        timer(&mut app, RESTORE_TIMER);
        timer(&mut app, RESTORE_TIMER);
        assert_eq!(*shown.borrow(), vec![7]);
    }

    fn countdown_tick(app: &mut ScreenshotApp) {
        let id = app.countdown_timer();
        app.event(&Event::Timer(id), &mut Control::default());
    }

    fn key(app: &mut ScreenshotApp, control: &mut Control, key: Key, shift: bool) {
        let modifiers = Modifiers {
            shift,
            ..Modifiers::default()
        };
        app.event(&Event::KeyPressed { key, modifiers }, control);
    }

    fn bounds_of(app: &ScreenshotApp, label: &str) -> Rect {
        app.items()
            .iter()
            .find(|item| item.button.label == label)
            .map(|item| item.button.bounds)
            .unwrap_or_else(|| panic!("no control labelled {label}"))
    }

    /// The region picker over a 200 x 100 screen of solid red, with a 420 x 144 window.
    fn picker_app() -> (ScreenshotApp, tempfile::TempDir) {
        let (mut app, dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "Region");
        press(&mut app, &mut control, "Take Screenshot");
        timer(&mut app, SETTLE_TIMER);
        assert_eq!(app.phase, Phase::Picking);
        (app, dir)
    }

    fn drag(app: &mut ScreenshotApp, from: (i32, i32), to: (i32, i32)) {
        let mut control = Control::default();
        app.event(
            &Event::PointerPressed {
                x: from.0,
                y: from.1,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        app.event(&Event::PointerMoved { x: to.0, y: to.1 }, &mut control);
        app.event(
            &Event::PointerReleased {
                x: to.0,
                y: to.1,
                button: PointerButton::Primary,
            },
            &mut control,
        );
    }

    fn node_labelled<'a>(
        tree: &'a accesskit::TreeUpdate,
        label: &str,
    ) -> Option<&'a accesskit::Node> {
        tree.nodes
            .iter()
            .map(|(_, node)| node)
            .find(|node| node.label() == Some(label))
    }

    const BACKGROUND: u32 = 0xffdd_dddd;
    const RED: u32 = 0xffc8_1e1e;
    const BLACK: u32 = 0xff00_0000;
    const WHITE: u32 = 0xffff_ffff;

    /// Paints the app onto a fresh surface at `scale` (1x or 2x).
    fn render(app: &mut ScreenshotApp, scale: u32, width: u32, height: u32) -> RasterSurface {
        let surface = RasterSurface::new(width, height, Scale::new(scale).unwrap()).unwrap();
        app.paint(&surface);
        surface
    }

    fn point(x: i32, y: i32) -> Rect {
        Rect {
            x,
            y,
            width: 1,
            height: 1,
        }
    }

    fn inside(rect: Rect, x: i32, y: i32) -> bool {
        (rect.x..rect.x + rect.width as i32).contains(&x)
            && (rect.y..rect.y + rect.height as i32).contains(&y)
    }

    /// Every device pixel under a logical rectangle must hold `expected`.
    fn assert_filled(surface: &RasterSurface, scale: u32, rect: Rect, expected: u32) {
        for dy in 0..rect.height * scale {
            for dx in 0..rect.width * scale {
                let x = rect.x as u32 * scale + dx;
                let y = rect.y as u32 * scale + dy;
                assert_eq!(
                    surface.pixel(x, y),
                    Some(expected),
                    "{scale}x: device pixel ({x}, {y}) inside {rect:?}"
                );
            }
        }
    }

    /// Logical pixels whose colour differs between two renders at `scale`. Each
    /// changed logical pixel must be a whole `scale x scale` block in both renders.
    fn changed_pixels(
        before: &RasterSurface,
        after: &RasterSurface,
        scale: u32,
        width: u32,
        height: u32,
    ) -> Vec<(i32, i32)> {
        let mut changed = Vec::new();
        for y in 0..height as i32 {
            for x in 0..width as i32 {
                let origin = (x as u32 * scale, y as u32 * scale);
                let (old, new) = (
                    before.pixel(origin.0, origin.1).unwrap(),
                    after.pixel(origin.0, origin.1).unwrap(),
                );
                if old != new {
                    assert_filled(before, scale, point(x, y), old);
                    assert_filled(after, scale, point(x, y), new);
                    changed.push((x, y));
                }
            }
        }
        changed
    }

    #[test]
    fn the_background_and_plates_are_whole_blocks_at_1x_and_2x() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        let plates = [bounds_of(&app, "Screen"), bounds_of(&app, "Window")];
        let one = render(&mut app, 1, WIDTH, HEIGHT);
        let two = render(&mut app, 2, WIDTH, HEIGHT);
        // An empty patch of window background, clear of every control and label.
        let patch = Rect {
            x: 390,
            y: 140,
            width: 20,
            height: 20,
        };
        assert_filled(&one, 1, patch, BACKGROUND);
        assert_filled(&two, 2, patch, BACKGROUND);
        // The inset corner of each mode plate is one colour at 1x and fills its
        // whole 2x block with that colour.
        for plate in plates {
            let (x, y) = (plate.x + 2, plate.y + 2);
            let value = one.pixel(x as u32, y as u32).unwrap();
            assert_filled(&two, 2, point(x, y), value);
        }
    }

    #[test]
    fn choosing_a_mode_changes_only_the_two_plates_at_1x_and_2x() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        let screen = bounds_of(&app, "Screen");
        let window = bounds_of(&app, "Window");
        let before = [
            render(&mut app, 1, WIDTH, HEIGHT),
            render(&mut app, 2, WIDTH, HEIGHT),
        ];
        press(&mut app, &mut Control::default(), "Window");
        for (index, scale) in [1u32, 2].into_iter().enumerate() {
            let after = render(&mut app, scale, WIDTH, HEIGHT);
            let changed = changed_pixels_loose(&before[index], &after, scale);
            assert!(
                changed.iter().any(|&(x, y)| inside(screen, x, y)),
                "{scale}x: the Screen plate changes when it is deselected"
            );
            assert!(
                changed.iter().any(|&(x, y)| inside(window, x, y)),
                "{scale}x: the Window plate changes when it is selected"
            );
            for (x, y) in changed {
                assert!(
                    inside(screen, x, y) || inside(window, x, y),
                    "{scale}x: ({x}, {y}) changed outside the two plates"
                );
            }
        }
    }

    /// Like [`changed_pixels`] but without the block check, for text areas
    /// whose anti-aliasing legitimately follows the plate colour.
    fn changed_pixels_loose(
        before: &RasterSurface,
        after: &RasterSurface,
        scale: u32,
    ) -> Vec<(i32, i32)> {
        let mut changed = Vec::new();
        for y in 0..HEIGHT as i32 {
            for x in 0..WIDTH as i32 {
                let (dx, dy) = (x as u32 * scale, y as u32 * scale);
                if before.pixel(dx, dy) != after.pixel(dx, dy) {
                    changed.push((x, y));
                }
            }
        }
        changed
    }

    #[test]
    fn the_focus_ring_is_drawn_just_outside_the_focused_plate_at_1x_and_2x() {
        // Both apps share one Pictures folder. The "Saves to" line prints that
        // path, so two folders would differ in text well outside the ring.
        let dir = tempfile::tempdir().unwrap();
        let folder = Some(dir.path().to_path_buf());
        let mut plain = ScreenshotApp::new(Box::new(FakeBackend::new(200, 100)), folder.clone());
        let mut focused = ScreenshotApp::new(Box::new(FakeBackend::new(200, 100)), folder);
        key(&mut focused, &mut Control::default(), Key::Tab, false);
        assert_eq!(focused.focused, Some(0));
        let screen = bounds_of(&plain, "Screen");
        let ring = Rect {
            x: screen.x - 2,
            y: screen.y - 2,
            width: screen.width + 4,
            height: screen.height + 4,
        };
        for scale in [1, 2] {
            let before = render(&mut plain, scale, WIDTH, HEIGHT);
            let after = render(&mut focused, scale, WIDTH, HEIGHT);
            let changed = changed_pixels(&before, &after, scale, WIDTH, HEIGHT);
            assert!(!changed.is_empty(), "{scale}x: the focus ring is drawn");
            for (x, y) in changed {
                assert!(
                    inside(ring, x, y) && !inside(screen, x, y),
                    "{scale}x: ({x}, {y}) changed outside the focus ring"
                );
            }
        }
    }

    #[test]
    fn the_picker_outline_is_one_logical_pixel_wide_at_1x_and_2x() {
        let (mut app, _dir) = picker_app();
        drag(&mut app, (10, 10), (60, 40));
        for scale in [1, 2] {
            let surface = render(&mut app, scale, WIDTH, 144);
            // The selection is (10, 10) to (60, 40): its outer edges are black,
            // the inner edges white, and the red screen shows outside them.
            assert_filled(&surface, scale, point(10, 20), BLACK);
            assert_filled(&surface, scale, point(11, 20), WHITE);
            assert_filled(&surface, scale, point(12, 20), RED);
            assert_filled(&surface, scale, point(59, 20), BLACK);
            assert_filled(&surface, scale, point(60, 20), RED);
            assert_filled(&surface, scale, point(30, 10), BLACK);
            assert_filled(&surface, scale, point(30, 39), BLACK);
            assert_filled(&surface, scale, point(30, 40), RED);
        }
    }

    #[test]
    fn enter_saves_the_picker_selection_when_no_control_has_focus() {
        let (mut app, dir) = picker_app();
        drag(&mut app, (10, 10), (60, 40));
        key(&mut app, &mut Control::default(), Key::Enter, false);
        let files = saved_files(&dir);
        assert_eq!(files.len(), 1);
        assert_eq!(image::open(&files[0]).unwrap().dimensions(), (50, 30));
        assert!(app.picker.is_none());
    }

    #[test]
    fn the_region_picker_exposes_its_preview_and_names_its_controls() {
        let (mut app, _dir) = picker_app();
        let tree = app.accessibility().expect("tree");
        let preview = tree
            .nodes
            .iter()
            .find(|(id, _)| *id == accesskit::NodeId(PREVIEW_NODE))
            .map(|(_, node)| node)
            .expect("preview node");
        assert_eq!(preview.role(), accesskit::Role::Image);
        assert_eq!(
            preview.label(),
            Some("Captured screen. Drag over it to select a region")
        );
        assert!(node_labelled(&tree, "Save selection").is_some());
        assert!(node_labelled(&tree, "Cancel region selection").is_some());
        assert_eq!(tree.focus, accesskit::NodeId(ROOT_NODE));
        key(&mut app, &mut Control::default(), Key::Tab, false);
        let tree = app.accessibility().expect("tree");
        // Save selection is disabled until a region is dragged, so Tab skips
        // it and lands on Cancel.
        assert_eq!(tree.focus, accesskit::NodeId(FIRST_CONTROL_ID + 1));
    }

    #[test]
    fn shift_tab_moves_focus_back_and_enter_presses_the_focused_control() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        key(&mut app, &mut control, Key::Tab, false);
        key(&mut app, &mut control, Key::Tab, false);
        key(&mut app, &mut control, Key::Tab, true);
        assert_eq!(app.focused, Some(0));
        key(&mut app, &mut control, Key::Tab, true);
        assert_eq!(app.focused, Some(6), "Shift+Tab wraps to the last control");
        // Take Screenshot with no delay starts the capture: the windows hide.
        key(&mut app, &mut control, Key::Enter, false);
        assert_eq!(app.phase, Phase::Settling { mode: Mode::Screen });
    }

    #[test]
    fn tab_skips_disabled_buttons_until_a_screenshot_is_saved() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "Window");
        let order = |app: &mut ScreenshotApp, control: &mut Control| {
            let mut labels = Vec::new();
            for _ in 0..app.items().len() {
                key(app, control, Key::Tab, false);
                let index = app.focused.expect("focus");
                labels.push(app.items()[index].button.label.clone());
            }
            labels
        };
        let before = order(&mut app, &mut control);
        assert!(!before.iter().any(|l| l == "Open" || l == "Show in Files"));
        press(&mut app, &mut control, "Take Screenshot");
        let after = order(&mut app, &mut control);
        assert!(after.iter().any(|l| l == "Open"));
        assert!(after.iter().any(|l| l == "Show in Files"));
    }

    #[test]
    fn escape_cancels_a_countdown_and_its_late_tick_does_nothing() {
        let (mut app, dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "3 seconds");
        press(&mut app, &mut control, "Take Screenshot");
        assert_eq!(app.phase, Phase::Countdown { remaining: 3 });
        let late = app.countdown_timer();
        key(&mut app, &mut control, Key::Escape, false);
        assert_eq!(app.phase, Phase::Idle);
        assert_eq!(app.status, "Screenshot cancelled");
        app.event(&Event::Timer(late), &mut control);
        assert_eq!(app.phase, Phase::Idle);
        assert!(app.hidden.is_empty());
        assert!(saved_files(&dir).is_empty());
    }

    #[test]
    fn the_take_button_cancels_a_running_countdown_and_is_named_so() {
        let (mut app, dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "3 seconds");
        press(&mut app, &mut control, "Take Screenshot");
        assert_eq!(app.phase, Phase::Countdown { remaining: 3 });
        let tree = app.accessibility().expect("tree");
        assert!(node_labelled(&tree, "Cancel the countdown").is_some());
        press(&mut app, &mut control, "Cancel");
        assert_eq!(app.phase, Phase::Idle);
        assert_eq!(app.status, "Screenshot cancelled");
        assert!(saved_files(&dir).is_empty());
    }

    #[test]
    fn a_late_tick_from_a_cancelled_countdown_cannot_advance_the_next_one() {
        let (mut app, _dir) = app_with(FakeBackend::new(200, 100));
        let mut control = Control::default();
        press(&mut app, &mut control, "3 seconds");
        press(&mut app, &mut control, "Take Screenshot");
        let first = app.countdown_timer();
        key(&mut app, &mut control, Key::Escape, false);
        press(&mut app, &mut control, "Take Screenshot");
        assert_ne!(app.countdown_timer(), first);
        app.event(&Event::Timer(first), &mut control);
        assert_eq!(app.phase, Phase::Countdown { remaining: 3 });
        countdown_tick(&mut app);
        assert_eq!(app.phase, Phase::Countdown { remaining: 2 });
    }

    #[test]
    fn a_pictures_folder_that_is_a_file_reports_the_save_failure() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("Pictures");
        std::fs::write(&blocker, b"not a folder").unwrap();
        let mut app =
            ScreenshotApp::new(Box::new(FakeBackend::new(200, 100)), Some(blocker.clone()));
        let mut control = Control::default();
        press(&mut app, &mut control, "Window");
        press(&mut app, &mut control, "Take Screenshot");
        assert!(
            app.status.starts_with("Could not save the screenshot:"),
            "{}",
            app.status
        );
        assert_eq!(std::fs::read(&blocker).unwrap(), b"not a folder");
    }

    #[test]
    fn a_window_capture_with_no_active_window_says_so() {
        let mut backend = FakeBackend::new(200, 100);
        backend.window = Err(CaptureError::NoActiveWindow);
        let (mut app, dir) = app_with(backend);
        press(&mut app, &mut Control::default(), "Window");
        press(&mut app, &mut Control::default(), "Take Screenshot");
        assert_eq!(app.status, "No window is active");
        assert!(saved_files(&dir).is_empty());
    }

    #[test]
    fn the_command_line_capture_refuses_to_overwrite_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("screen.png");
        std::fs::write(&path, b"keep me").unwrap();
        let mut backend = FakeBackend::new(20, 10);
        let error = capture_screen_to(&mut backend, &path).unwrap_err();
        assert!(error.contains("will not be overwritten"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
    }

    #[test]
    fn the_command_line_capture_writes_a_new_png() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("screen.png");
        capture_screen_to(&mut FakeBackend::new(20, 10), &path).unwrap();
        assert_eq!(image::open(&path).unwrap().dimensions(), (20, 10));
    }
}
