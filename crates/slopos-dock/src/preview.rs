//! Window previews for a Dock tile: when the popover opens and closes, and
//! where each thumbnail goes. Plain code, no X11 and no pixels.
//!
//! Written from the behaviour a person sees (hover a running application's
//! tile, wait a moment, see its windows; move across to a thumbnail without
//! the popover vanishing; move to another tile and it switches at once). No
//! code from any other project was read or copied.

use std::time::Duration;

use slopos_ui::foundation::geometry::Rect;

/// How long the pointer rests on a tile before its previews open.
pub const OPEN_DELAY: Duration = Duration::from_millis(400);
/// How long the popover stays after the pointer leaves the tile and the
/// popover, so the gap between them can be crossed.
pub const CLOSE_DELAY: Duration = Duration::from_millis(250);
/// Timer ids from this base up belong to previews. The id is the base plus
/// the number of timers asked for, so a late timer is recognised and ignored.
pub const TIMER_BASE: u64 = 1 << 40;

/// Most thumbnails in one popover. More windows than this are still reachable
/// by clicking the tile, which cycles through them.
pub const MAX_THUMBNAILS: usize = 8;
pub const MAX_COLUMNS: usize = 4;
/// Logical size of one thumbnail picture, and the title strip under it.
pub const THUMB: (u32, u32) = (176, 110);
pub const TITLE_HEIGHT: u32 = 20;
pub const GAP: u32 = 8;
pub const PADDING: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    /// Start a timer for this long with this id.
    Schedule(Duration, u64),
    /// Show the popover for this tile (or move it to this tile).
    Show(usize),
    Hide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    /// The pointer is on `tile`; the open timer is running.
    Pending {
        tile: usize,
    },
    /// The popover is open for `tile`.
    Open {
        tile: usize,
    },
    /// The pointer left; the popover closes when the close timer fires.
    Closing {
        tile: usize,
    },
}

/// The hover state machine. It never reads a clock: it asks for timers and is
/// told when they fire.
#[derive(Debug)]
pub struct Hover {
    state: State,
    timers: u64,
}

impl Default for Hover {
    fn default() -> Self {
        Self::new()
    }
}

impl Hover {
    pub fn new() -> Self {
        Self {
            state: State::Idle,
            timers: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        matches!(self.state, State::Open { .. } | State::Closing { .. })
    }

    /// The tile whose popover is showing, if any.
    #[cfg(test)]
    pub fn open_tile(&self) -> Option<usize> {
        match self.state {
            State::Open { tile } | State::Closing { tile } => Some(tile),
            _ => None,
        }
    }

    fn schedule(&mut self, delay: Duration) -> Effect {
        self.timers = self.timers.wrapping_add(1);
        Effect::Schedule(delay, TIMER_BASE.wrapping_add(self.timers))
    }

    /// Cancels any running timer by moving to the next id.
    fn invalidate(&mut self) {
        self.timers = self.timers.wrapping_add(1);
    }

    /// The pointer is over `tile` on the Dock. `has_windows` says whether the
    /// tile has anything to preview; a tile without windows never opens.
    pub fn tile_entered(&mut self, tile: usize, has_windows: bool) -> Effect {
        if !has_windows {
            return self.tile_left();
        }
        match self.state {
            State::Idle => {
                self.state = State::Pending { tile };
                self.schedule(OPEN_DELAY)
            }
            State::Pending { tile: waiting } if waiting == tile => Effect::None,
            State::Pending { .. } => {
                self.state = State::Pending { tile };
                self.schedule(OPEN_DELAY)
            }
            State::Open { tile: shown } | State::Closing { tile: shown } if shown == tile => {
                self.invalidate();
                self.state = State::Open { tile };
                Effect::None
            }
            // Moving along the Dock while previews are open switches at once.
            State::Open { .. } | State::Closing { .. } => {
                self.invalidate();
                self.state = State::Open { tile };
                Effect::Show(tile)
            }
        }
    }

    /// The pointer left the tile without entering another one or the popover.
    pub fn tile_left(&mut self) -> Effect {
        match self.state {
            State::Idle | State::Closing { .. } => Effect::None,
            State::Pending { .. } => {
                self.invalidate();
                self.state = State::Idle;
                Effect::None
            }
            State::Open { tile } => {
                self.state = State::Closing { tile };
                self.schedule(CLOSE_DELAY)
            }
        }
    }

    /// The pointer is over the popover.
    pub fn popup_entered(&mut self) -> Effect {
        if let State::Closing { tile } = self.state {
            self.invalidate();
            self.state = State::Open { tile };
        }
        Effect::None
    }

    /// The pointer left the popover.
    pub fn popup_left(&mut self) -> Effect {
        self.tile_left()
    }

    /// A timer fired. Ids from timers that were cancelled do nothing.
    pub fn timer(&mut self, id: u64) -> Effect {
        if id != TIMER_BASE.wrapping_add(self.timers) {
            return Effect::None;
        }
        match self.state {
            State::Pending { tile } => {
                self.state = State::Open { tile };
                Effect::Show(tile)
            }
            State::Closing { .. } => {
                self.state = State::Idle;
                Effect::Hide
            }
            State::Idle | State::Open { .. } => Effect::None,
        }
    }

    /// Close at once: a click, the Dock hiding, or the windows changing.
    pub fn dismiss(&mut self) -> Effect {
        let was_open = self.is_open();
        self.invalidate();
        self.state = State::Idle;
        if was_open {
            Effect::Hide
        } else {
            Effect::None
        }
    }
}

/// Where the thumbnails of one popover go, in popover coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub size: (u32, u32),
    /// The picture area of each thumbnail; its title strip is directly below.
    pub cells: Vec<Rect>,
}

/// Lays out `count` thumbnails (at most [`MAX_THUMBNAILS`]) in rows of at most
/// [`MAX_COLUMNS`]. A count of zero gives an empty layout.
#[cfg(test)]
pub fn layout(count: usize) -> Layout {
    layout_within(count, u32::MAX)
}

/// As [`layout`], with fewer columns when the popover would be wider than
/// `max_width` (at least one column, so a very narrow screen still gets a
/// popover whose every cell can be reached).
pub fn layout_within(count: usize, max_width: u32) -> Layout {
    let count = count.min(MAX_THUMBNAILS);
    if count == 0 {
        return Layout {
            size: (0, 0),
            cells: Vec::new(),
        };
    }
    let fitting =
        (max_width.saturating_sub(2 * PADDING).saturating_add(GAP) / (THUMB.0 + GAP)).max(1);
    let columns = count.min(MAX_COLUMNS).min(fitting as usize);
    let rows = count.div_ceil(columns);
    let cell_height = THUMB.1 + TITLE_HEIGHT;
    let cells = (0..count)
        .map(|index| {
            let (row, column) = (index / columns, index % columns);
            Rect {
                x: (PADDING + column as u32 * (THUMB.0 + GAP)) as i32,
                y: (PADDING + row as u32 * (cell_height + GAP)) as i32,
                width: THUMB.0,
                height: THUMB.1,
            }
        })
        .collect();
    Layout {
        size: (
            2 * PADDING + columns as u32 * THUMB.0 + (columns as u32 - 1) * GAP,
            2 * PADDING + rows as u32 * cell_height + (rows as u32 - 1) * GAP,
        ),
        cells,
    }
}

/// The largest size with the window's proportions that fits in `bounds`. A
/// window with no area (or a degenerate size) gets the whole bounds.
pub fn fit(window: (u32, u32), bounds: (u32, u32)) -> (u32, u32) {
    let (width, height) = window;
    if width == 0 || height == 0 || bounds.0 == 0 || bounds.1 == 0 {
        return bounds;
    }
    // Compare width/height ratios without floating point.
    if u64::from(width) * u64::from(bounds.1) >= u64::from(height) * u64::from(bounds.0) {
        let h = (u64::from(height) * u64::from(bounds.0) / u64::from(width)).max(1) as u32;
        (bounds.0, h.min(bounds.1))
    } else {
        let w = (u64::from(width) * u64::from(bounds.1) / u64::from(height)).max(1) as u32;
        (w.min(bounds.0), bounds.1)
    }
}

/// `text` shortened with an ellipsis so it is at most `width` wide.
pub fn fit_text(text: &str, font: &slopos_ui::text::Font, width: u32) -> String {
    use slopos_ui::text::measure;
    let fits = |candidate: &str| measure(candidate, font).width <= width as f32;
    if text.is_empty() {
        return "(untitled)".into();
    }
    if fits(text) {
        return text.into();
    }
    let chars: Vec<char> = text.chars().collect();
    // The longest prefix that still fits with the ellipsis (binary search).
    let (mut low, mut high) = (0usize, chars.len());
    while low < high {
        let middle = (low + high).div_ceil(2);
        let candidate: String = chars[..middle].iter().collect::<String>() + "…";
        if fits(&candidate) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    chars[..low].iter().collect::<String>() + "…"
}

/// The index of the thumbnail under `(x, y)`: the picture or its title strip.
pub fn hit(layout: &Layout, x: i32, y: i32) -> Option<usize> {
    layout.cells.iter().position(|cell| {
        x >= cell.x
            && x < cell.x + cell.width as i32
            && y >= cell.y
            && y < cell.y + (cell.height + TITLE_HEIGHT) as i32
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(hover: &Hover) -> u64 {
        TIMER_BASE.wrapping_add(hover.timers)
    }

    #[test]
    fn resting_on_a_tile_opens_its_previews_after_the_delay() {
        let mut hover = Hover::new();
        let effect = hover.tile_entered(2, true);
        assert!(matches!(effect, Effect::Schedule(OPEN_DELAY, _)));
        assert!(!hover.is_open());
        assert_eq!(hover.timer(id(&hover)), Effect::Show(2));
        assert_eq!(hover.open_tile(), Some(2));
    }

    #[test]
    fn a_tile_without_windows_never_opens() {
        let mut hover = Hover::new();
        assert_eq!(hover.tile_entered(0, false), Effect::None);
        assert!(!hover.is_open());
    }

    #[test]
    fn leaving_before_the_delay_cancels_the_open() {
        let mut hover = Hover::new();
        hover.tile_entered(1, true);
        let late = id(&hover);
        assert_eq!(hover.tile_left(), Effect::None);
        assert_eq!(hover.timer(late), Effect::None, "a cancelled timer opened");
        assert!(!hover.is_open());
    }

    #[test]
    fn crossing_to_the_popover_keeps_it_open() {
        let mut hover = Hover::new();
        hover.tile_entered(1, true);
        hover.timer(id(&hover));
        assert!(matches!(
            hover.tile_left(),
            Effect::Schedule(CLOSE_DELAY, _)
        ));
        let close = id(&hover);
        assert_eq!(hover.popup_entered(), Effect::None);
        assert_eq!(hover.timer(close), Effect::None, "closed under the pointer");
        assert!(hover.is_open());
    }

    #[test]
    fn leaving_both_closes_after_the_grace_period() {
        let mut hover = Hover::new();
        hover.tile_entered(1, true);
        hover.timer(id(&hover));
        hover.popup_entered();
        assert!(matches!(
            hover.popup_left(),
            Effect::Schedule(CLOSE_DELAY, _)
        ));
        assert_eq!(hover.timer(id(&hover)), Effect::Hide);
        assert!(!hover.is_open());
    }

    #[test]
    fn coming_back_to_the_tile_in_the_grace_period_keeps_it_open() {
        let mut hover = Hover::new();
        hover.tile_entered(1, true);
        hover.timer(id(&hover));
        hover.tile_left();
        let close = id(&hover);
        assert_eq!(hover.tile_entered(1, true), Effect::None);
        assert_eq!(hover.timer(close), Effect::None);
        assert!(hover.is_open());
    }

    #[test]
    fn moving_to_another_tile_while_open_switches_at_once() {
        let mut hover = Hover::new();
        hover.tile_entered(1, true);
        hover.timer(id(&hover));
        assert_eq!(hover.tile_entered(3, true), Effect::Show(3));
        assert_eq!(hover.open_tile(), Some(3));
        // From a tile with windows to one without: it closes after the grace.
        assert!(matches!(
            hover.tile_entered(4, false),
            Effect::Schedule(CLOSE_DELAY, _)
        ));
        assert_eq!(hover.timer(id(&hover)), Effect::Hide);
    }

    #[test]
    fn dismissing_closes_at_once_and_ignores_late_timers() {
        let mut hover = Hover::new();
        hover.tile_entered(1, true);
        hover.timer(id(&hover));
        hover.tile_left();
        let late = id(&hover);
        assert_eq!(hover.dismiss(), Effect::Hide);
        assert_eq!(hover.timer(late), Effect::None);
        assert_eq!(hover.dismiss(), Effect::None, "nothing was open");
    }

    #[test]
    fn layout_wraps_rows_and_caps_the_thumbnail_count() {
        assert_eq!(layout(0).cells.len(), 0);
        let one = layout(1);
        assert_eq!(one.cells.len(), 1);
        assert_eq!(one.size.0, 2 * PADDING + THUMB.0);
        let many = layout(50);
        assert_eq!(many.cells.len(), MAX_THUMBNAILS);
        let columns = many.cells.iter().filter(|c| c.y == many.cells[0].y).count();
        assert_eq!(columns, MAX_COLUMNS);
        // Every cell sits inside the popover.
        for cell in &many.cells {
            assert!(cell.x >= 0 && cell.y >= 0);
            assert!(cell.x as u32 + cell.width <= many.size.0);
            assert!((cell.y as u32 + cell.height + TITLE_HEIGHT) <= many.size.1);
        }
    }

    #[test]
    fn a_narrow_screen_gets_fewer_columns_and_every_cell_stays_inside() {
        // 320 logical pixels (a 1280-pixel display at scale 4).
        let narrow = layout_within(6, 320);
        assert!(narrow.size.0 <= 320, "popover width {}", narrow.size.0);
        assert_eq!(narrow.cells.len(), 6);
        for cell in &narrow.cells {
            assert!(cell.x as u32 + cell.width <= narrow.size.0);
            assert!((cell.y as u32 + cell.height + TITLE_HEIGHT) <= narrow.size.1);
        }
        // Narrower than one column: still one column, nothing dropped.
        let tiny = layout_within(3, 50);
        assert_eq!(tiny.cells.len(), 3);
        assert!(tiny.cells.iter().all(|c| c.x == PADDING as i32));
        assert_eq!(layout_within(4, 10_000), layout(4));
    }

    #[test]
    fn fit_keeps_proportions_and_survives_degenerate_sizes() {
        assert_eq!(fit((1920, 1080), (176, 110)), (176, 99));
        assert_eq!(fit((400, 800), (176, 110)), (55, 110));
        assert_eq!(fit((0, 600), (176, 110)), (176, 110));
        assert_eq!(fit((800, 0), (176, 110)), (176, 110));
        assert_eq!(
            fit((u32::MAX, u32::MAX), (176, 110)),
            (110, 110),
            "a square"
        );
        assert_eq!(fit((u32::MAX, 1), (176, 110)), (176, 1));
    }

    #[test]
    fn long_titles_are_shortened_to_the_width_and_empty_ones_named() {
        let font = slopos_ui::text::Font::system(12.0);
        let long = "A very long window title that cannot possibly fit in a thumbnail";
        let shortened = fit_text(long, &font, THUMB.0);
        assert!(shortened.ends_with('…') && shortened.chars().count() < long.chars().count());
        assert!(slopos_ui::text::measure(&shortened, &font).width <= THUMB.0 as f32);
        assert_eq!(fit_text("Files", &font, THUMB.0), "Files");
        assert_eq!(fit_text("", &font, THUMB.0), "(untitled)");
        assert_eq!(
            fit_text(long, &font, 1),
            "…",
            "no room still returns something"
        );
    }

    #[test]
    fn hit_finds_the_picture_or_the_title_strip() {
        let layout = layout(3);
        let cell = layout.cells[1];
        assert_eq!(hit(&layout, cell.x + 5, cell.y + 5), Some(1));
        assert_eq!(
            hit(&layout, cell.x + 5, cell.y + cell.height as i32 + 5),
            Some(1)
        );
        assert_eq!(hit(&layout, 0, 0), None);
        assert_eq!(hit(&layout, cell.x + 5, cell.y - 1), None);
    }
}
