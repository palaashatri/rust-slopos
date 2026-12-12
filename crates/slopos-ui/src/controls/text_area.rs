//! Multi-line text area: caret, selection, scrolling and editing over a text
//! that the caller owns.
//!
//! Like [`super::text_field::TextField`] this is a state machine: feed it
//! events with [`TextArea::handle`] and paint it with [`TextArea::paint`].
//! Unlike `TextField` it does not own the text. Each call takes the current
//! text, and every change comes back as a [`TextEdit`] that the caller applies
//! to its own buffer. That keeps undo history, file state and size limits in
//! the app, where they can be tested without a window.
//!
//! Lines are not wrapped: long lines scroll horizontally, and the view
//! scrolls vertically through [`ScrollState`]. The caret does not blink, so an
//! idle editor needs no timer. Tab inserts a tab character, so keyboard focus
//! must leave the area another way.

use crate::controls::scroll::{ScrollOutcome, ScrollState};
use crate::event::{Event, Key, Modifiers, PointerButton};
use crate::foundation::geometry::Rect;
use crate::input_method::{InputMethodEvent, InputMethodStatus};
use crate::platform::Control;
use crate::render::{RasterSurface, RenderError};
use crate::style::style;
use crate::text::{caret_stops, hit_test, measure, Font};
use crate::theme::palette;
use unicode_segmentation::UnicodeSegmentation;

/// A replacement of the bytes `start..end` with `inserted`. An insertion has
/// `start == end`; a deletion has an empty `inserted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub start: usize,
    pub end: usize,
    pub inserted: String,
}

impl TextEdit {
    /// The caret position once this edit has been applied.
    pub fn caret_after(&self) -> usize {
        self.start + self.inserted.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextAreaOutcome {
    /// The event did not concern this area.
    Ignored,
    /// Caret, selection, scroll or focus changed; repaint.
    Changed,
    /// The caller must replace this range of its text.
    Edit(TextEdit),
    /// Cut: `text` goes to the clipboard and `edit` removes it from the text.
    Cut { text: String, edit: TextEdit },
    /// Ctrl+C: put this text on the clipboard.
    Copy(String),
    /// Ctrl+V: request clipboard text and pass it back as [`Event::Paste`].
    PasteRequested,
    /// A pointer press landed in the area; give it keyboard focus.
    FocusRequested,
    /// The edit would make the text longer than [`TextArea::max_len`], so it
    /// was refused and nothing changed. Callers can tell the user why.
    TooLong,
}

/// The shaped caret stops of the line the caret is on, kept between paints.
/// It is reused only while the line's start, its content and the font are the
/// same, so a stale layout is never drawn.
#[derive(Debug, Clone)]
struct CaretLayout {
    start: usize,
    key: u64,
    stops: Vec<(usize, f32)>,
}

/// The most lines the accessibility tree describes at once. A longer text
/// exposes the window of lines around the caret.
pub const MAX_ACCESSIBLE_LINES: usize = 2048;

#[derive(Debug, Clone)]
pub struct TextArea {
    pub id: u64,
    pub bounds: Rect,
    pub enabled: bool,
    pub focused: bool,
    /// Edits are refused; selection, copy and caret keys still work.
    pub read_only: bool,
    /// Accessible name, e.g. "Document".
    pub label: String,
    /// The largest text, in bytes, that an edit may produce.
    pub max_len: usize,
    pub font: Font,
    caret: usize,
    anchor: Option<usize>,
    /// The column Up and Down try to keep, in logical pixels.
    goal_x: Option<f32>,
    /// Horizontal scroll, in logical pixels.
    hoffset: f32,
    scroll: ScrollState,
    dragging: bool,
    caret_layout: Option<CaretLayout>,
    /// Set by an edit. The caller applies the edit after [`TextArea::handle`]
    /// returns, so the view is scrolled to the caret on the next call that
    /// sees the committed text, not against the text from before the edit.
    reveal_pending: bool,
    /// The input method's composition at the caret: its text and the byte
    /// offset of the insertion point inside it. It is not part of the
    /// caller's text until the input method commits it.
    preedit: Option<(String, usize)>,
    /// True from the first preedit until the input method commits or hides it.
    ime_composing: bool,
    /// Whether the window's input method was last told this area wants text.
    ime_requested: bool,
}

impl TextArea {
    pub fn new(id: u64, label: &str) -> Self {
        Self {
            id,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 320,
                height: 200,
            },
            enabled: true,
            focused: false,
            read_only: false,
            label: label.to_owned(),
            max_len: usize::MAX,
            font: Font::monospace(12.0),
            caret: 0,
            anchor: None,
            goal_x: None,
            hoffset: 0.0,
            scroll: ScrollState::default(),
            dragging: false,
            caret_layout: None,
            reveal_pending: false,
            preedit: None,
            ime_composing: false,
            ime_requested: false,
        }
    }

    pub fn with_bounds(mut self, bounds: Rect) -> Self {
        self.bounds = bounds;
        self
    }

    /// The caret's byte offset into the text.
    pub fn caret(&self) -> usize {
        self.caret
    }

    /// The selected byte range, ordered, if there is a selection.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let anchor = self.anchor?;
        (anchor != self.caret).then(|| (anchor.min(self.caret), anchor.max(self.caret)))
    }

    pub fn selected_text<'a>(&self, text: &'a str) -> Option<&'a str> {
        self.selection()
            .and_then(|(start, end)| text.get(start..end))
    }

    /// Move the caret without selecting. Used after the caller undoes or
    /// redoes an edit. The index is clamped to a char boundary.
    pub fn place_caret(&mut self, text: &str, index: usize) {
        self.caret = floor_index(text, index);
        self.anchor = None;
        self.goal_x = None;
        self.reveal(text);
    }

    /// Select `start..end` and put the caret at `end`.
    pub fn select(&mut self, text: &str, start: usize, end: usize) {
        self.anchor = Some(floor_index(text, start));
        self.caret = floor_index(text, end);
        self.goal_x = None;
        self.reveal(text);
    }

    pub fn select_all(&mut self, text: &str) {
        self.select(text, 0, text.len());
    }

    /// The vertical scroll offset in logical pixels.
    pub fn scroll_offset(&self) -> u64 {
        self.scroll.offset()
    }

    /// Stop a pointer drag in progress, keeping the selection as it is. Call
    /// this when a modal question opens over the area, because the release
    /// will go to the question and never reach the area.
    pub fn cancel_drag(&mut self) {
        self.dragging = false;
    }

    /// Handle one event. `text` is the caller's current text.
    pub fn handle(&mut self, text: &str, event: &Event) -> TextAreaOutcome {
        self.sync(text);
        if !self.enabled {
            return TextAreaOutcome::Ignored;
        }
        if self.scroll.handle(event) == ScrollOutcome::Scrolled {
            return TextAreaOutcome::Changed;
        }
        match event {
            Event::PointerPressed {
                x,
                y,
                button: PointerButton::Primary,
            } if self.text_rect().contains(*x, *y) => {
                // A click moves the caret away from the composition: drop it
                // here; `sync_input_method` then resets the daemon.
                self.preedit = None;
                let line = self.line_for_y(text, *y);
                let index = self.index_at(text, line, *x as f32 - self.text_left());
                self.caret = index;
                self.anchor = Some(index);
                self.goal_x = None;
                self.dragging = true;
                if self.focused {
                    TextAreaOutcome::Changed
                } else {
                    TextAreaOutcome::FocusRequested
                }
            }
            Event::PointerMoved { x, y } if self.dragging => {
                let line = self.line_for_y(text, *y);
                let index = self.index_at(text, line, *x as f32 - self.text_left());
                if index != self.caret {
                    self.caret = index;
                    self.goal_x = None;
                    TextAreaOutcome::Changed
                } else {
                    TextAreaOutcome::Ignored
                }
            }
            Event::PointerReleased {
                button: PointerButton::Primary,
                ..
            } if self.dragging => {
                self.dragging = false;
                TextAreaOutcome::Ignored
            }
            Event::KeyPressed { key, modifiers } if self.focused => self.key(text, key, *modifiers),
            Event::Paste(pasted) if self.focused => self.insert(text, pasted),
            Event::InputMethod(InputMethodEvent::Preedit {
                text: composed,
                cursor,
            }) if self.focused => {
                let outcome = self.set_preedit(composed, *cursor);
                self.ime_composing = self.preedit.is_some();
                outcome
            }
            Event::InputMethod(InputMethodEvent::Commit(committed)) if self.focused => {
                // The daemon ends its composition with the commit.
                self.ime_composing = false;
                let composing = self.preedit.take().is_some();
                match self.insert(text, committed) {
                    TextAreaOutcome::Ignored if composing => TextAreaOutcome::Changed,
                    outcome => outcome,
                }
            }
            Event::InputMethod(InputMethodEvent::PreeditHidden) if self.focused => {
                self.ime_composing = false;
                self.cancel_preedit()
            }
            // The input method is gone, so an unfinished composition can no
            // longer be committed: drop it and let keys reach the area.
            Event::InputMethodStatus(InputMethodStatus::Unavailable(_)) => {
                self.ime_composing = false;
                self.cancel_preedit()
            }
            _ => TextAreaOutcome::Ignored,
        }
    }

    /// The composition in progress and the byte offset of the insertion point
    /// inside it, if an input method is composing.
    pub fn preedit(&self) -> Option<(&str, usize)> {
        self.preedit
            .as_ref()
            .map(|(composed, cursor)| (composed.as_str(), *cursor))
    }

    /// Show `composed` as the composition at the caret. Empty text, or an
    /// area that cannot be edited, ends the composition without committing.
    /// Line breaks are not composed text and are removed.
    fn set_preedit(&mut self, composed: &str, cursor: usize) -> TextAreaOutcome {
        if !self.enabled || self.read_only {
            return TextAreaOutcome::Ignored;
        }
        let mut at = cursor.min(composed.len());
        while !composed.is_char_boundary(at) {
            at -= 1;
        }
        let clean = composed.replace(['\r', '\n'], "");
        if clean.is_empty() {
            return self.cancel_preedit();
        }
        let cursor = composed[..at]
            .replace(['\r', '\n'], "")
            .len()
            .min(clean.len());
        self.preedit = Some((clean, cursor));
        TextAreaOutcome::Changed
    }

    /// End the composition without committing it.
    fn cancel_preedit(&mut self) -> TextAreaOutcome {
        match self.preedit.take() {
            Some(_) => TextAreaOutcome::Changed,
            None => TextAreaOutcome::Ignored,
        }
    }

    /// Whether this area needs the desktop's input method: it is enabled,
    /// focused and editable.
    pub fn wants_text_input(&self) -> bool {
        self.enabled && self.focused && !self.read_only
    }

    /// Tell the window's input method what this area needs, as requests on
    /// `control` for the host to apply after the event: text input while the
    /// area is focused, and the caret's place for the candidate window. When
    /// it stops needing input it says so once, and if a composition ended
    /// here without the input method, the daemon is reset first. Call it
    /// after the event that may have changed the area, with the current text.
    pub fn sync_input_method(&mut self, text: &str, control: &mut Control) {
        if !self.wants_text_input() {
            self.preedit = None;
        }
        if self.ime_composing && self.preedit.is_none() {
            self.ime_composing = false;
            control.reset_input_method();
        }
        if self.wants_text_input() {
            control.set_text_input(true);
            control.set_input_cursor(self.caret_bounds(text));
            self.ime_requested = true;
        } else if self.ime_requested {
            control.set_text_input(false);
            self.ime_requested = false;
        }
    }

    /// [`Self::handle`], then [`Self::sync_input_method`] on `control`. The
    /// text passed is the text before the event; an edit's outcome changes it,
    /// so the caller applies the edit and calls [`Self::sync_input_method`]
    /// again with the new text when it needs the caret bounds to follow.
    pub fn handle_with_input(
        &mut self,
        text: &str,
        event: &Event,
        control: &mut Control,
    ) -> TextAreaOutcome {
        let outcome = self.handle(text, event);
        self.sync_input_method(text, control);
        outcome
    }

    /// The caret as a 1-pixel-wide rectangle in logical pixels, for the input
    /// method's candidate window. The composition is included, and the
    /// vertical scroll of the last paint applies.
    pub fn caret_bounds(&self, text: &str) -> Rect {
        let lh = self.line_height();
        let (line, start) = line_of(text, self.caret);
        let end = line_end(text, start);
        let content = &text[start..end];
        let offset = self.caret - start;
        let x = match &self.preedit {
            None => self.x_in_line(content, offset),
            Some((composed, cursor)) => {
                let mut shown = String::with_capacity(content.len() + composed.len());
                shown.push_str(&content[..offset.min(content.len())]);
                shown.push_str(composed);
                shown.push_str(&content[offset.min(content.len())..]);
                self.x_in_line(&shown, offset + cursor)
            }
        };
        Rect {
            x: (self.text_left() + x).round() as i32,
            y: self.text_rect().y + style().text_padding - self.scroll.offset() as i32
                + line as i32 * lh,
            width: 1,
            height: lh as u32,
        }
    }

    fn key(&mut self, text: &str, key: &Key, modifiers: Modifiers) -> TextAreaOutcome {
        // While composing, the input method owns the keys. Escape is the one
        // the area handles itself: it cancels the composition.
        if self.preedit.is_some() {
            return match key {
                Key::Escape => self.cancel_preedit(),
                _ => TextAreaOutcome::Ignored,
            };
        }
        let Modifiers {
            shift,
            control,
            alt,
            logo,
        } = modifiers;
        let vertical = matches!(key, Key::Up | Key::Down | Key::PageUp | Key::PageDown);
        if !vertical {
            self.goal_x = None;
        }
        if control && !alt && !logo {
            if let Key::Character(c) = key {
                return match c.to_ascii_lowercase() {
                    'a' => {
                        self.select_all(text);
                        TextAreaOutcome::Changed
                    }
                    'c' => self.copy(text),
                    'x' => self.cut(text),
                    'v' if !self.read_only => TextAreaOutcome::PasteRequested,
                    _ => TextAreaOutcome::Ignored,
                };
            }
        }
        if alt || logo {
            return TextAreaOutcome::Ignored;
        }
        let caret = self.caret;
        match key {
            Key::Character(c) if !control => self.insert(text, c.encode_utf8(&mut [0; 4])),
            Key::Space if !control => self.insert(text, " "),
            Key::Enter if !control => self.insert(text, "\n"),
            Key::Tab if !control => self.insert(text, "\t"),
            Key::Backspace | Key::Delete => {
                let (start, end) = match self.selection() {
                    Some(range) => range,
                    None => {
                        let forward = *key == Key::Delete;
                        let target = match (forward, control) {
                            (false, false) => prev_char(text, caret),
                            (false, true) => prev_word(text, caret),
                            (true, false) => next_char(text, caret),
                            (true, true) => next_word(text, caret),
                        };
                        (caret.min(target), caret.max(target))
                    }
                };
                if start == end {
                    return TextAreaOutcome::Ignored;
                }
                self.replace(text, start, end, "")
            }
            Key::Left | Key::Right => {
                let target = match (key, control, self.selection()) {
                    (Key::Left, false, Some((start, _))) if !shift => start,
                    (Key::Right, false, Some((_, end))) if !shift => end,
                    (Key::Left, false, _) => prev_char(text, caret),
                    (Key::Right, false, _) => next_char(text, caret),
                    (Key::Left, true, _) => prev_word(text, caret),
                    _ => next_word(text, caret),
                };
                self.move_to(target, shift);
                self.reveal(text);
                TextAreaOutcome::Changed
            }
            Key::Home | Key::End => {
                let target = if control {
                    if *key == Key::Home {
                        0
                    } else {
                        text.len()
                    }
                } else {
                    let (_, start) = line_of(text, caret);
                    if *key == Key::Home {
                        start
                    } else {
                        line_end(text, start)
                    }
                };
                self.move_to(target, shift);
                self.reveal(text);
                TextAreaOutcome::Changed
            }
            Key::Up | Key::Down | Key::PageUp | Key::PageDown => {
                let (line, x) = self.caret_position(text);
                let last = line_count(text) - 1;
                let page = (self.text_rect().height as i64 / self.line_height() as i64).max(1);
                let step = match key {
                    Key::Up => -1,
                    Key::Down => 1,
                    Key::PageUp => -page,
                    _ => page,
                };
                // Up on the first line goes to the start, Down on the last to the end.
                let target = if step < 0 && line == 0 {
                    0
                } else if step > 0 && line == last {
                    text.len()
                } else {
                    let target_line = (line as i64 + step).clamp(0, last as i64) as usize;
                    self.index_at(text, target_line, self.goal_x.unwrap_or(x))
                };
                self.goal_x = Some(self.goal_x.unwrap_or(x));
                self.move_to(target, shift);
                self.reveal(text);
                TextAreaOutcome::Changed
            }
            _ => TextAreaOutcome::Ignored,
        }
    }

    fn move_to(&mut self, target: usize, extend: bool) {
        if extend {
            self.anchor.get_or_insert(self.caret);
        } else {
            self.anchor = None;
        }
        self.caret = target;
    }

    fn copy(&self, text: &str) -> TextAreaOutcome {
        match self.selected_text(text) {
            Some(selected) => TextAreaOutcome::Copy(selected.to_owned()),
            None => TextAreaOutcome::Ignored,
        }
    }

    fn cut(&mut self, text: &str) -> TextAreaOutcome {
        let Some((start, end)) = self.selection() else {
            return TextAreaOutcome::Ignored;
        };
        let selected = text[start..end].to_owned();
        if self.read_only {
            return TextAreaOutcome::Copy(selected);
        }
        match self.replace(text, start, end, "") {
            TextAreaOutcome::Edit(edit) => TextAreaOutcome::Cut {
                text: selected,
                edit,
            },
            other => other,
        }
    }

    /// Type or paste `input` in place of the selection.
    fn insert(&mut self, text: &str, input: &str) -> TextAreaOutcome {
        let (start, end) = self.selection().unwrap_or((self.caret, self.caret));
        let clean = clean(input);
        self.replace(text, start, end, &clean)
    }

    /// Replace `start..end` with `inserted`, if the area may change.
    fn replace(&mut self, text: &str, start: usize, end: usize, inserted: &str) -> TextAreaOutcome {
        if !self.enabled || self.read_only || (start == end && inserted.is_empty()) {
            return TextAreaOutcome::Ignored;
        }
        let size = text.len() - (end - start) + inserted.len();
        if size > self.max_len {
            return TextAreaOutcome::TooLong;
        }
        let edit = TextEdit {
            start,
            end,
            inserted: inserted.to_owned(),
        };
        self.caret = edit.caret_after();
        self.anchor = None;
        self.goal_x = None;
        self.reveal_pending = true;
        TextAreaOutcome::Edit(edit)
    }

    /// Keep the caret inside the field's stored state (after the caller changed
    /// the text) and refresh the scroll range. A caret inside a grapheme
    /// cluster that an edit has just formed moves to the cluster's start, so
    /// the next command never acts on half a character. After an edit, the
    /// view is scrolled to the caret once the committed text is seen.
    fn sync(&mut self, text: &str) {
        self.scroll.area = self.bounds;
        let lh = self.line_height() as u64;
        let content = line_count(text) as u64 * lh + 2 * style().text_padding as u64;
        self.scroll.set_content(content);
        self.caret = grapheme_floor(text, self.caret);
        self.anchor = self.anchor.map(|anchor| grapheme_floor(text, anchor));
        if std::mem::take(&mut self.reveal_pending) {
            self.reveal(text);
        }
    }

    /// The text rectangle: the bounds without the scrollbar.
    fn text_rect(&self) -> Rect {
        self.scroll.content_area()
    }

    fn line_height(&self) -> i32 {
        (measure("Ag", &self.font).height as i32).max(1)
    }

    /// The x of the text's left edge in logical pixels (after the scroll).
    fn text_left(&self) -> f32 {
        (self.text_rect().x + style().text_padding) as f32 - self.hoffset
    }

    fn line_for_y(&self, text: &str, y: i32) -> usize {
        // Widened before any arithmetic: a pointer far outside the control
        // (a drag can leave it) must not overflow the subtraction.
        let top = i64::from(self.text_rect().y) + i64::from(style().text_padding);
        let relative = i64::from(y) - top + self.scroll.offset() as i64;
        let last = line_count(text) as i64 - 1;
        let line = (relative.max(0) / i64::from(self.line_height())).min(last);
        line as usize
    }

    /// The x of byte `offset` within one line's text.
    fn x_in_line(&self, line: &str, offset: usize) -> f32 {
        let stops = caret_stops(line, &self.font);
        stops
            .iter()
            .find(|stop| stop.0 == offset)
            .or(stops.last())
            .map_or(0.0, |stop| stop.1)
    }

    /// The caret's line number and its x within the line.
    fn caret_position(&self, text: &str) -> (usize, f32) {
        let (line, start) = line_of(text, self.caret);
        let end = line_end(text, start);
        (line, self.x_in_line(&text[start..end], self.caret - start))
    }

    /// [`Self::caret_position`], with the caret line's shaped stops reused
    /// between paints. Shaping a long line is the costly part; the key hashes
    /// the line's content, so an unchanged line costs one hash, not a reshape.
    fn caret_position_cached(&mut self, text: &str) -> (usize, f32) {
        let (line, start) = line_of(text, self.caret);
        let end = line_end(text, start);
        let content = &text[start..end];
        let key = self.layout_key(content);
        let fresh = matches!(
            &self.caret_layout,
            Some(layout) if layout.start == start && layout.key == key
        );
        if !fresh {
            self.caret_layout = Some(CaretLayout {
                start,
                key,
                stops: caret_stops(content, &self.font),
            });
        }
        let stops: &[(usize, f32)] = match &self.caret_layout {
            Some(layout) => &layout.stops,
            None => &[],
        };
        let offset = self.caret - start;
        let x = stops
            .iter()
            .find(|stop| stop.0 == offset)
            .or(stops.last())
            .map_or(0.0, |stop| stop.1);
        (line, x)
    }

    /// A fingerprint of everything the shaped stops depend on.
    fn layout_key(&self, content: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        content.hash(&mut hasher);
        format!("{:?}", self.font).hash(&mut hasher);
        hasher.finish()
    }

    /// The byte index nearest to column `x` on `line`.
    fn index_at(&self, text: &str, line: usize, x: f32) -> usize {
        let (start, end) = line_range(text, line);
        // hit_test picks the nearest glyph stop, and a stop can fall inside a
        // multi-scalar cluster (a letter and its combining mark). Snap it to
        // the cluster boundary, as the keyboard movement does.
        grapheme_floor(text, start + hit_test(&text[start..end], &self.font, x))
    }

    /// Scroll so that the caret's line and column are visible.
    fn reveal(&mut self, text: &str) {
        let lh = self.line_height();
        let (line, x) = self.caret_position(text);
        self.scroll.reveal(line as u64 * lh as u64, lh as u64);
        let inner = (self.text_rect().width as f32 - 2.0 * style().text_padding as f32).max(1.0);
        if x - self.hoffset > inner {
            self.hoffset = x - inner;
        } else if x < self.hoffset {
            self.hoffset = x;
        }
        self.hoffset = self.hoffset.max(0.0);
    }

    /// Paint the area. `text` is the caller's current text.
    pub fn paint(&mut self, surface: &RasterSurface, text: &str) -> Result<(), RenderError> {
        self.sync(text);
        let colors = palette();
        let bounds = self.bounds;
        surface.fill_rect(bounds, colors.content)?;
        surface.stroke_rect(
            bounds,
            if self.enabled {
                colors.bevel_shadow
            } else {
                colors.ink_disabled
            },
        )?;
        if self.focused && self.enabled {
            // Classic keyboard focus: a second, darker inner border.
            surface.stroke_rect(inset(bounds, 1), colors.focus)?;
        }
        let area = self.text_rect();
        let lh = self.line_height();
        let (caret_line, caret_x) = self.caret_position_cached(text);
        let first = ((self.scroll.offset() / lh as u64) as usize).min(line_count(text) - 1);
        let visible = area.height as usize / lh as usize + 2;
        let left = self.text_left();
        let top = area.y + style().text_padding - self.scroll.offset() as i32;
        // A composition shifts the caret line's text, so no selection is shown
        // while one is in progress; the commit replaces the selection.
        let selection = self.selection().filter(|_| self.preedit.is_none());
        let ink = if self.enabled {
            colors.ink
        } else {
            colors.ink_disabled
        };
        let space = measure(" ", &self.font).width;
        surface.with_clip(inset(area, 2), || {
            let skipped: usize = text.split('\n').take(first).map(|l| l.len() + 1).sum();
            let mut start = skipped;
            for (n, line) in text[skipped..].split('\n').take(visible).enumerate() {
                let line_no = first + n;
                let y = top + line_no as i32 * lh;
                let end = start + line.len();
                if let Some((s, e)) = selection {
                    if s <= end && e > start {
                        let x0 = if s > start {
                            self.x_in_line(line, s - start)
                        } else {
                            0.0
                        };
                        let x1 = if e <= end {
                            self.x_in_line(line, e - start)
                        } else {
                            // The selection includes this line's newline.
                            self.x_in_line(line, line.len()) + space
                        };
                        if x1 > x0 {
                            surface.fill_rect(
                                Rect {
                                    x: (left + x0).round() as i32,
                                    y,
                                    width: (x1 - x0).round().max(1.0) as u32,
                                    height: lh as u32,
                                },
                                if self.focused {
                                    colors.selection
                                } else {
                                    colors.selection_inactive
                                },
                            )?;
                        }
                    }
                }
                let composing = line_no == caret_line && self.preedit.is_some();
                if composing {
                    // The composition sits at the caret, underlined, and the
                    // rest of the line follows it. It is drawn, not stored.
                    let (composed, cursor) = self.preedit.clone().unwrap_or_default();
                    let at = (self.caret - start).min(line.len());
                    let mut shown = String::with_capacity(line.len() + composed.len());
                    shown.push_str(&line[..at]);
                    shown.push_str(&composed);
                    shown.push_str(&line[at..]);
                    surface.draw_text(&shown, left.round() as i32, y, &self.font, ink)?;
                    let from = self.x_in_line(&shown, at);
                    let to = self.x_in_line(&shown, at + composed.len());
                    surface.fill_rect(
                        Rect {
                            x: (left + from).round() as i32,
                            y: y + lh - 1,
                            width: (to - from).round().max(1.0) as u32,
                            height: 1,
                        },
                        ink,
                    )?;
                    if self.focused && self.enabled {
                        let caret_at = self.x_in_line(&shown, at + cursor);
                        surface.fill_rect(
                            Rect {
                                x: (left + caret_at).round() as i32,
                                y,
                                width: 1,
                                height: lh as u32,
                            },
                            ink,
                        )?;
                    }
                } else if !line.is_empty() {
                    surface.draw_text(line, left.round() as i32, y, &self.font, ink)?;
                }
                if !composing
                    && self.focused
                    && self.enabled
                    && selection.is_none()
                    && line_no == caret_line
                {
                    surface.fill_rect(
                        Rect {
                            x: (left + caret_x).round() as i32,
                            y,
                            width: 1,
                            height: lh as u32,
                        },
                        ink,
                    )?;
                }
                start = end + 1;
            }
            Ok(())
        })?;
        self.scroll.paint(surface)
    }

    /// The id of the `TextRun` child for `line`. The top bit is set and the
    /// control id sits above the line number, so no two controls, and no two
    /// lines, share an id.
    fn run_node_id(&self, line: usize) -> u64 {
        (1 << 63) | ((self.id & 0x7fff_ffff) << 32) | (line as u64 & 0xffff_ffff)
    }

    /// The area's accessibility nodes: the text input, whose value is the
    /// whole text and whose text selection is the caret or selected range,
    /// and one `TextRun` child per line. Each run holds its line's text,
    /// including the line break, and its unit lengths. Hard line breaks start
    /// new visual lines, so runs are not linked with the on-line relations.
    /// For a text longer than [`MAX_ACCESSIBLE_LINES`], only the window of
    /// lines around the caret is described; a selection end outside the
    /// window is reported at the window's edge.
    pub fn accessibility_nodes(&self, text: &str) -> Vec<(u64, accesskit::Node)> {
        let total = line_count(text);
        let window = MAX_ACCESSIBLE_LINES.min(total);
        let caret_line = line_of(text, self.caret).0;
        let first = caret_line.saturating_sub(window / 2).min(total - window);

        let mut runs: Vec<(usize, usize, usize)> = Vec::with_capacity(window);
        let mut start = line_range(text, first).0;
        for line in first..first + window {
            let end = text[start..]
                .find('\n')
                .map_or(text.len(), |newline| start + newline + 1);
            runs.push((line, start, end));
            start = end;
        }

        let position = |byte: usize| -> accesskit::TextPosition {
            let line = line_of(text, byte).0;
            let (line, index) = if line < first {
                (runs[0].0, 0)
            } else if line >= first + window {
                let (line, s, e) = runs[window - 1];
                (line, accessibility_unit_lengths(&text[s..e]).len())
            } else {
                let (line, s, e) = runs[line - first];
                let lengths = accessibility_unit_lengths(&text[s..e]);
                (line, accessibility_unit_index(&lengths, byte - s))
            };
            accesskit::TextPosition {
                node: accesskit::NodeId(self.run_node_id(line)),
                character_index: index,
            }
        };
        let focus = position(self.caret);
        let anchor = match self.anchor {
            Some(anchor) => position(anchor),
            None => focus,
        };

        let mut node = accesskit::Node::new(accesskit::Role::MultilineTextInput);
        node.set_label(self.label.as_str());
        node.set_value(text);
        node.set_bounds(super::bounds_of(self.bounds));
        node.set_children(
            runs.iter()
                .map(|&(line, _, _)| accesskit::NodeId(self.run_node_id(line)))
                .collect::<Vec<_>>(),
        );
        node.set_text_selection(accesskit::TextSelection { anchor, focus });
        if self.enabled {
            // SetValue is not advertised: the caller does not apply it yet,
            // and an action that does nothing would mislead assistive tools.
            node.add_action(accesskit::Action::Focus);
        } else {
            node.set_disabled();
        }

        let mut nodes = Vec::with_capacity(window + 1);
        nodes.push((self.id, node));
        for &(line, s, e) in &runs {
            let run_text = &text[s..e];
            let mut run = accesskit::Node::new(accesskit::Role::TextRun);
            run.set_value(run_text);
            run.set_character_lengths(accessibility_unit_lengths(run_text));
            nodes.push((self.run_node_id(line), run));
        }
        nodes
    }

    pub fn focus_node(&self) -> u64 {
        self.id
    }
}

fn inset(rect: Rect, by: u32) -> Rect {
    Rect {
        x: rect.x + by as i32,
        y: rect.y + by as i32,
        width: rect.width.saturating_sub(2 * by),
        height: rect.height.saturating_sub(2 * by),
    }
}

/// Normalise pasted or typed text: CR and CRLF become LF, and control
/// characters other than newline and tab are dropped.
pub fn clean(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The number of characters the caret steps over in `text`: grapheme
/// clusters, the same units that Left, Right and Backspace move by.
pub fn unit_count(text: &str) -> usize {
    text.graphemes(true).count()
}

/// The number of lines: one more than the number of newlines.
pub fn line_count(text: &str) -> usize {
    text.matches('\n').count() + 1
}

/// The byte range of `line` without its newline. A line past the end gives
/// the last line.
pub fn line_range(text: &str, line: usize) -> (usize, usize) {
    let mut start = 0;
    for _ in 0..line {
        match text[start..].find('\n') {
            Some(newline) => start += newline + 1,
            None => break,
        }
    }
    (start, line_end(text, start))
}

/// The line number and start offset of the line holding byte `index`.
fn line_of(text: &str, index: usize) -> (usize, usize) {
    let before = &text[..floor_index(text, index)];
    let line = before.matches('\n').count();
    let start = before.rfind('\n').map_or(0, |newline| newline + 1);
    (line, start)
}

/// The offset where the line starting at `start` visibly ends: the newline's
/// offset, or before the carriage return of a CRLF break (the pair is one
/// line break, so the caret must not stop between its two bytes). Or the
/// text's length.
fn line_end(text: &str, start: usize) -> usize {
    match text[start..].find('\n') {
        Some(newline) => {
            let end = start + newline;
            if end > start && text.as_bytes()[end - 1] == b'\r' {
                end - 1
            } else {
                end
            }
        }
        None => text.len(),
    }
}

/// The nearest grapheme-cluster boundary at or before `index`. An index at the
/// end of its line, or at the end of the text, is already a boundary. Only the
/// line holding `index` is scanned: a line break always ends a cluster.
fn grapheme_floor(text: &str, index: usize) -> usize {
    let index = floor_index(text, index);
    let (_, start) = line_of(text, index);
    let end = line_end(text, start);
    let offset = index - start;
    let length = end - start;
    if offset == length {
        // Before the line break, or at the end of the text: a boundary.
        return index;
    }
    if offset > length {
        // Between the CR and the LF of a CRLF break: back to before the CR.
        return end;
    }
    let line = &text[start..end];
    let mut boundary = 0;
    for (at, _) in line.grapheme_indices(true) {
        if at > offset {
            break;
        }
        boundary = at;
    }
    start + boundary
}

/// Move `index` back to a char boundary within the text.
pub fn floor_index(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// The start of the grapheme cluster before `from`. A base letter and its
/// combining marks are one unit, so one Backspace removes them together.
fn prev_char(text: &str, from: usize) -> usize {
    let from = floor_index(text, from);
    text[..from]
        .graphemes(true)
        .next_back()
        .map_or(0, |cluster| from - cluster.len())
}

/// The end of the grapheme cluster after `from`.
fn next_char(text: &str, from: usize) -> usize {
    text[from..]
        .graphemes(true)
        .next()
        .map_or(from, |cluster| from + cluster.len())
}

/// The lengths, in UTF-8 bytes, of the units that assistive technology sees:
/// the grapheme clusters the caret moves over. AccessKit stores each length
/// in a `u8`, so a cluster longer than 255 bytes is split into its scalar
/// values for that view only.
fn accessibility_unit_lengths(text: &str) -> Vec<u8> {
    let mut lengths = Vec::new();
    for cluster in text.graphemes(true) {
        if cluster.len() <= usize::from(u8::MAX) {
            lengths.push(cluster.len() as u8);
        } else {
            lengths.extend(cluster.chars().map(|c| c.len_utf8() as u8));
        }
    }
    lengths
}

/// The number of units that start before byte `byte`: the unit index of a
/// caret there. A caret inside a unit counts that unit as passed.
fn accessibility_unit_index(lengths: &[u8], byte: usize) -> usize {
    let mut start = 0;
    let mut index = 0;
    for &length in lengths {
        if start >= byte {
            break;
        }
        start += usize::from(length);
        index += 1;
    }
    index
}

/// A grapheme cluster is a word character when its first scalar is
/// alphanumeric, so a letter with combining marks moves and deletes whole.
fn is_word_cluster(cluster: &str) -> bool {
    cluster.chars().next().is_some_and(char::is_alphanumeric)
}

/// The start of the word before `from`, moving over clusters so that a word
/// boundary never falls inside a grapheme cluster.
fn prev_word(text: &str, from: usize) -> usize {
    let from = floor_index(text, from);
    let mut seen_word = false;
    for (offset, cluster) in text[..from].grapheme_indices(true).rev() {
        if is_word_cluster(cluster) {
            seen_word = true;
        } else if seen_word {
            return offset + cluster.len();
        }
    }
    0
}

/// The end of the word after `from`, moving over clusters so that a word
/// boundary never falls inside a grapheme cluster.
fn next_word(text: &str, from: usize) -> usize {
    let from = floor_index(text, from);
    let mut seen_word = false;
    for (offset, cluster) in text[from..].grapheme_indices(true) {
        if is_word_cluster(cluster) {
            seen_word = true;
        } else if seen_word {
            return from + offset;
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Modifiers;
    use crate::foundation::geometry::Scale;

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

    fn with_shift(key: Key) -> Event {
        Event::KeyPressed {
            key,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        }
    }

    fn with_control(key: Key) -> Event {
        Event::KeyPressed {
            key,
            modifiers: Modifiers {
                control: true,
                ..Modifiers::default()
            },
        }
    }

    fn focused(text: &str, caret: usize) -> TextArea {
        let mut area = TextArea::new(7, "Document").with_bounds(Rect {
            x: 0,
            y: 0,
            width: 200,
            height: 120,
        });
        area.focused = true;
        area.place_caret(text, caret);
        area
    }

    fn edit(outcome: TextAreaOutcome) -> TextEdit {
        match outcome {
            TextAreaOutcome::Edit(edit) => edit,
            other => panic!("expected an edit, got {other:?}"),
        }
    }

    #[test]
    fn typing_inserts_at_the_caret_and_moves_it() {
        let mut area = focused("ab", 1);
        let result = edit(area.handle("ab", &key(Key::Character('X'))));
        assert_eq!(
            result,
            TextEdit {
                start: 1,
                end: 1,
                inserted: "X".into()
            }
        );
        assert_eq!(area.caret(), 2);
    }

    #[test]
    fn enter_splits_a_line_and_tab_inserts_a_tab() {
        let mut area = focused("abc", 1);
        let split = edit(area.handle("abc", &key(Key::Enter)));
        assert_eq!(split.inserted, "\n");
        assert_eq!(area.caret(), 2);
        let mut area = focused("abc", 0);
        assert_eq!(edit(area.handle("abc", &key(Key::Tab))).inserted, "\t");
    }

    #[test]
    fn backspace_at_a_line_start_removes_the_newline() {
        let mut area = focused("ab\ncd", 3);
        let result = edit(area.handle("ab\ncd", &key(Key::Backspace)));
        assert_eq!(
            result,
            TextEdit {
                start: 2,
                end: 3,
                inserted: String::new()
            }
        );
        assert_eq!(area.caret(), 2);
    }

    #[test]
    fn delete_and_backspace_at_the_ends_do_nothing() {
        let mut area = focused("ab", 0);
        assert_eq!(
            area.handle("ab", &key(Key::Backspace)),
            TextAreaOutcome::Ignored
        );
        let mut area = focused("ab", 2);
        assert_eq!(
            area.handle("ab", &key(Key::Delete)),
            TextAreaOutcome::Ignored
        );
    }

    #[test]
    fn up_and_down_keep_the_column_across_short_lines() {
        let text = "abcd\nxy\nqwer";
        let mut area = focused(text, 3);
        area.handle(text, &key(Key::Down));
        // "xy" is too short for column 3: the caret goes to its end.
        assert_eq!(area.caret(), 7);
        area.handle(text, &key(Key::Down));
        assert_eq!(
            area.caret(),
            11,
            "the goal column comes back on the long line"
        );
        area.handle(text, &key(Key::Up));
        area.handle(text, &key(Key::Up));
        assert_eq!(area.caret(), 3);
    }

    #[test]
    fn up_on_the_first_line_goes_to_the_start_and_down_on_the_last_to_the_end() {
        let text = "one\ntwo";
        let mut area = focused(text, 5);
        area.handle(text, &key(Key::Up));
        assert_eq!(area.caret(), 1);
        area.handle(text, &key(Key::Up));
        assert_eq!(area.caret(), 0);
        area.handle(text, &key(Key::Down));
        area.handle(text, &key(Key::Down));
        assert_eq!(area.caret(), text.len());
    }

    #[test]
    fn home_end_and_document_ends() {
        let text = "one\ntwo";
        let mut area = focused(text, 5);
        area.handle(text, &key(Key::End));
        assert_eq!(area.caret(), 7);
        area.handle(text, &key(Key::Home));
        assert_eq!(area.caret(), 4);
        area.handle(text, &with_control(Key::Home));
        assert_eq!(area.caret(), 0);
        area.handle(text, &with_control(Key::End));
        assert_eq!(area.caret(), 7);
    }

    #[test]
    fn shift_arrows_select_and_copy_returns_the_selection() {
        let text = "hello";
        let mut area = focused(text, 0);
        for _ in 0..3 {
            area.handle(text, &with_shift(Key::Right));
        }
        assert_eq!(area.selection(), Some((0, 3)));
        assert_eq!(
            area.handle(text, &ctrl('c')),
            TextAreaOutcome::Copy("hel".into())
        );
        // A plain arrow collapses the selection to its end.
        area.handle(text, &key(Key::Right));
        assert_eq!(area.selection(), None);
        assert_eq!(area.caret(), 3);
    }

    #[test]
    fn cut_removes_the_selection_and_returns_its_text() {
        let text = "hello";
        let mut area = focused(text, 0);
        area.select(text, 0, 3);
        match area.handle(text, &ctrl('x')) {
            TextAreaOutcome::Cut { text: cut, edit } => {
                assert_eq!(cut, "hel");
                assert_eq!(
                    edit,
                    TextEdit {
                        start: 0,
                        end: 3,
                        inserted: String::new()
                    }
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(area.caret(), 0);
    }

    #[test]
    fn typing_replaces_the_selection() {
        let text = "hello";
        let mut area = focused(text, 0);
        area.select(text, 1, 4);
        let result = edit(area.handle(text, &key(Key::Character('i'))));
        assert_eq!((result.start, result.end), (1, 4));
        assert_eq!(result.caret_after(), 2);
    }

    #[test]
    fn paste_requests_clipboard_then_inserts_normalised_text() {
        let mut area = focused("", 0);
        assert_eq!(area.handle("", &ctrl('v')), TextAreaOutcome::PasteRequested);
        let result = edit(area.handle("", &Event::Paste("a\r\nb\rc".into())));
        assert_eq!(result.inserted, "a\nb\nc");
    }

    #[test]
    fn read_only_refuses_edits_but_allows_copy_and_movement() {
        let text = "abc";
        let mut area = focused(text, 0);
        area.read_only = true;
        assert_eq!(
            area.handle(text, &key(Key::Character('x'))),
            TextAreaOutcome::Ignored
        );
        assert_eq!(area.handle(text, &ctrl('v')), TextAreaOutcome::Ignored);
        area.handle(text, &key(Key::End));
        assert_eq!(area.caret(), 3);
        area.select_all(text);
        assert_eq!(
            area.handle(text, &ctrl('c')),
            TextAreaOutcome::Copy("abc".into())
        );
    }

    #[test]
    fn edits_that_would_exceed_max_len_are_refused() {
        let mut area = focused("abc", 3);
        area.max_len = 3;
        assert_eq!(
            area.handle("abc", &key(Key::Character('d'))),
            TextAreaOutcome::TooLong,
            "a refused edit says why"
        );
        // Replacing a selection does not grow the text.
        area.select("abc", 0, 1);
        let result = edit(area.handle("abc", &key(Key::Character('z'))));
        assert_eq!(result.inserted, "z");
    }

    #[test]
    fn unfocused_areas_ignore_keys() {
        let mut area = TextArea::new(1, "Document");
        assert_eq!(
            area.handle("abc", &key(Key::Character('x'))),
            TextAreaOutcome::Ignored
        );
    }

    #[test]
    fn pointer_places_the_caret_on_the_clicked_line() {
        let text = "alpha\nbeta";
        let mut area = focused(text, 0);
        let lh = area.line_height();
        let y = area.text_rect().y + style().text_padding + lh + lh / 2;
        let x = area.text_rect().x + style().text_padding;
        let outcome = area.handle(
            text,
            &Event::PointerPressed {
                x,
                y,
                button: PointerButton::Primary,
            },
        );
        assert_eq!(outcome, TextAreaOutcome::Changed);
        assert_eq!(area.caret(), 6, "start of 'beta'");
        area.handle(
            text,
            &Event::PointerReleased {
                x,
                y,
                button: PointerButton::Primary,
            },
        );
    }

    #[test]
    fn a_press_in_an_unfocused_area_asks_for_focus() {
        let text = "abc";
        let mut area = TextArea::new(1, "Document").with_bounds(Rect {
            x: 0,
            y: 0,
            width: 200,
            height: 120,
        });
        let outcome = area.handle(
            text,
            &Event::PointerPressed {
                x: 10,
                y: 10,
                button: PointerButton::Primary,
            },
        );
        assert_eq!(outcome, TextAreaOutcome::FocusRequested);
    }

    #[test]
    fn caret_movement_scrolls_the_view_to_the_caret() {
        let text: String = (0..40).map(|n| format!("line {n}\n")).collect();
        let mut area = focused(&text, 0);
        area.bounds.height = 60;
        area.handle(&text, &with_control(Key::End));
        let lh = area.line_height() as u64;
        let line = line_count(&text) as u64 - 1;
        let offset = area.scroll_offset();
        assert!(offset > 0, "the view scrolled down");
        assert!(offset <= line * lh);
        assert!(line * lh + lh <= offset + area.scroll.viewport());
    }

    #[test]
    fn page_down_moves_by_a_viewport_of_lines() {
        let text: String = (0..60).map(|n| format!("{n}\n")).collect();
        let mut area = focused(&text, 0);
        area.bounds.height = 60;
        let page = area.bounds.height as usize / area.line_height() as usize;
        area.handle(&text, &key(Key::PageDown));
        let (line, _) = area.caret_position(&text);
        assert_eq!(line, page, "moved one viewport of lines");
        area.handle(&text, &key(Key::PageUp));
        assert_eq!(area.caret_position(&text).0, 0);
    }

    #[test]
    fn scroll_wheel_scrolls_without_moving_the_caret() {
        let text: String = (0..60).map(|n| format!("{n}\n")).collect();
        let mut area = focused(&text, 0);
        area.bounds.height = 60;
        area.hover_for_test(&text);
        let outcome = area.handle(&text, &Event::Scroll { dx: 0, dy: 3 });
        assert_eq!(outcome, TextAreaOutcome::Changed);
        assert!(area.scroll_offset() > 0);
        assert_eq!(area.caret(), 0);
    }

    #[test]
    fn multi_byte_text_moves_by_characters() {
        let text = "é€x";
        let mut area = focused(text, 0);
        area.handle(text, &key(Key::Right));
        assert_eq!(area.caret(), 2);
        area.handle(text, &key(Key::Right));
        assert_eq!(area.caret(), 5);
        area.handle(text, &key(Key::Backspace));
        assert_eq!(area.caret(), 2);
    }

    #[test]
    fn accessibility_node_exposes_the_whole_text_as_the_value() {
        let area = TextArea::new(9, "Document");
        let nodes = area.accessibility_nodes("one\ntwo");
        let (id, node) = &nodes[0];
        assert_eq!(*id, 9);
        assert_eq!(node.role(), accesskit::Role::MultilineTextInput);
        assert_eq!(node.value(), Some("one\ntwo"));
        assert_eq!(node.label(), Some("Document"));
        assert_eq!(area.focus_node(), 9);
    }

    #[test]
    fn caller_edits_are_reflected_after_sync() {
        // The caller replaced the text out of band; the caret stays on a
        // char boundary inside the new text.
        let mut area = focused("héllo", 2);
        let outcome = area.handle("h", &key(Key::Character('!')));
        let result = edit(outcome);
        assert!(result.start <= 1);
        assert!(result.end <= 1);
    }

    #[test]
    fn clean_normalises_newlines_and_drops_control_characters() {
        assert_eq!(clean("a\r\nb\rc\u{7}d\te"), "a\nb\ncd\te");
    }

    #[test]
    fn line_helpers_handle_empty_and_past_the_end_lines() {
        assert_eq!(line_count(""), 1);
        assert_eq!(line_count("a\n\nb"), 3);
        assert_eq!(line_range("a\n\nb", 1), (2, 2));
        assert_eq!(line_range("a\n\nb", 9), (3, 4));
        assert_eq!(line_of("ab\ncd", 4), (1, 3));
    }

    #[test]
    fn paint_shows_focus_and_caret_and_survives_malformed_geometry() {
        let text = "hi\nthere";
        let scale = Scale::new(1).unwrap();
        let surface = RasterSurface::new(200, 120, scale).unwrap();
        let mut unfocused = TextArea::new(1, "Document").with_bounds(Rect {
            x: 0,
            y: 0,
            width: 200,
            height: 120,
        });
        unfocused.paint(&surface, text).unwrap();
        let plain = surface.data().to_vec();

        let surface = RasterSurface::new(200, 120, scale).unwrap();
        let mut focused_area = focused(text, 1);
        focused_area.paint(&surface, text).unwrap();
        assert_ne!(
            surface.data().to_vec(),
            plain,
            "focus ring and caret are drawn"
        );

        // Zero-sized and off-surface bounds must not panic.
        for bounds in [
            Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            Rect {
                x: -500,
                y: -500,
                width: 4,
                height: 2,
            },
        ] {
            let mut area = focused(text, 3).with_bounds(bounds);
            let _ = area.paint(&surface, text);
        }
    }

    #[test]
    fn a_base_letter_and_its_combining_marks_move_and_delete_as_one() {
        // "e" + U+0301 COMBINING ACUTE ACCENT is one character, three bytes.
        let text = "e\u{301}x";
        let mut area = focused(text, 0);
        area.handle(text, &key(Key::Right));
        assert_eq!(area.caret(), 3, "one Right passes the whole cluster");
        let removed = edit(area.handle(text, &key(Key::Backspace)));
        assert_eq!(
            (removed.start, removed.end, removed.inserted.as_str()),
            (0, 3, "")
        );
        assert_eq!(area.caret(), 0);
    }

    #[test]
    fn a_multi_scalar_emoji_is_one_character_for_selection_and_delete() {
        // Thumbs up with a skin-tone modifier: two scalars, eight bytes, one cluster.
        // The caret sits after the emoji, before the "!".
        let text = "\u{1F44D}\u{1F3FD}!";
        let mut area = focused(text, 8);
        area.handle(text, &with_shift(Key::Left));
        assert_eq!(
            area.selection(),
            Some((0, 8)),
            "Shift+Left over the emoji takes the whole cluster"
        );
        assert_eq!(area.selected_text(text), Some("\u{1F44D}\u{1F3FD}"));
        match area.handle(text, &ctrl('x')) {
            TextAreaOutcome::Cut { text: cut, edit } => {
                assert_eq!(cut, "\u{1F44D}\u{1F3FD}");
                assert_eq!(edit.caret_after(), 0);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn selection_over_accented_and_cjk_text_stays_on_char_boundaries() {
        let text = "日本é";
        let mut area = focused(text, 0);
        for _ in 0..2 {
            area.handle(text, &with_shift(Key::Right));
        }
        assert_eq!(area.selection(), Some((0, 6)));
        assert_eq!(area.selected_text(text), Some("日本"));
        let result = edit(area.handle(text, &key(Key::Character('ö'))));
        assert_eq!((result.start, result.end), (0, 6));
        assert_eq!(result.inserted, "ö");
        assert_eq!(area.caret(), 2);
    }

    #[test]
    fn forward_delete_removes_a_whole_cluster() {
        let text = "a\u{301}b";
        let mut area = focused(text, 0);
        let removed = edit(area.handle(text, &key(Key::Delete)));
        assert_eq!((removed.start, removed.end), (0, 3));
    }

    #[test]
    fn accessibility_nodes_expose_the_caret_and_selection_as_unit_positions() {
        // "a" (1 byte), "日" (3 bytes), "e" + U+0301 (3 bytes): three units.
        let text = "a日e\u{301}";
        let mut area = focused(text, 0);
        area.select(text, 1, 4);
        let nodes = area.accessibility_nodes(text);
        let (_, input) = &nodes[0];
        let (run_id, run) = &nodes[1];
        assert_eq!(input.role(), accesskit::Role::MultilineTextInput);
        assert_eq!(input.children(), &[accesskit::NodeId(*run_id)]);
        assert_eq!(run.role(), accesskit::Role::TextRun);
        assert_eq!(run.value(), Some(text));
        assert_eq!(run.character_lengths(), &[1, 3, 3]);
        let selection = input.text_selection().expect("a text selection");
        assert_eq!(selection.anchor.node, accesskit::NodeId(*run_id));
        assert_eq!(selection.anchor.character_index, 1);
        assert_eq!(selection.focus.character_index, 2);

        // With no selection, the caret is both ends, and at the end of the text it is the unit count.
        area.place_caret(text, text.len());
        let nodes = area.accessibility_nodes(text);
        let selection = nodes[0].1.text_selection().unwrap();
        assert_eq!(selection.anchor, selection.focus);
        assert_eq!(selection.focus.character_index, 3);
    }

    #[test]
    fn accessibility_units_sum_to_the_text_length_even_for_huge_clusters() {
        // One base letter with 130 combining marks: a 261-byte cluster that
        // a u8 length cannot hold, so it is split into scalar values for AT.
        let text = format!("a{}", "\u{301}".repeat(130));
        let lengths = accessibility_unit_lengths(&text);
        assert_eq!(lengths.len(), 131);
        assert_eq!(
            lengths.iter().map(|&n| usize::from(n)).sum::<usize>(),
            text.len()
        );
        assert!(lengths.iter().all(|&n| n == 1 || n == 2));
        let mut area = focused(&text, text.len());
        area.place_caret(&text, text.len());
        let node = &area.accessibility_nodes(&text)[0].1;
        assert_eq!(node.text_selection().unwrap().focus.character_index, 131);
    }

    /// The ARGB value of an opaque palette colour, as `RasterSurface::pixel` reports it.
    #[test]
    fn an_edit_scrolls_to_the_caret_of_the_committed_text() {
        let mut area = focused("", 0);
        let pasted = "line\n".repeat(100);
        let applied = edit(area.handle("", &Event::Paste(pasted.clone())));
        assert_eq!(applied.inserted, pasted);
        // The caller applies the edit; the next call sees the committed text,
        // and only then is the caret's line scrolled into view.
        area.handle(&pasted, &Event::PointerMoved { x: 0, y: 0 });
        assert!(area.scroll_offset() > 0, "the caret's line is in view");
    }

    #[test]
    fn end_stops_before_the_carriage_return_of_a_crlf_break() {
        let text = "ab\r\ncd";
        let mut area = focused(text, 0);
        area.handle(text, &key(Key::End));
        assert_eq!(area.caret(), 2, "before the CR, not between CR and LF");
        let removed = edit(area.handle(text, &key(Key::Delete)));
        assert_eq!((removed.start, removed.end), (2, 4), "the whole break goes");
    }

    #[test]
    fn a_caret_left_inside_a_newly_formed_cluster_moves_to_its_start() {
        let mut area = focused("ex", 1);
        // The caller inserted a combining mark after 'e', so the caret at 1
        // now sits inside the cluster "e\u{301}".
        area.handle("e\u{301}x", &Event::PointerMoved { x: 0, y: 0 });
        assert_eq!(area.caret(), 0);
    }

    #[test]
    fn word_deletion_keeps_combining_marks_with_their_letter() {
        let text = "e\u{301} x";
        let mut area = focused(text, 0);
        let removed = edit(area.handle(text, &with_control(Key::Delete)));
        assert_eq!(
            (removed.start, removed.end),
            (0, 3),
            "the letter and its mark"
        );
        assert!(removed.inserted.is_empty());
    }

    #[test]
    fn a_pointer_never_places_the_caret_inside_a_cluster() {
        // Boundaries of "e" + combining acute + "x": 0, 3 and 4 bytes.
        let text = "e\u{301}x";
        let area = focused(text, 0);
        for x in 0..400 {
            let index = area.index_at(text, 0, x as f32);
            assert!(
                [0, 3, 4].contains(&index),
                "x = {x} placed the caret at byte {index}"
            );
        }
    }

    #[test]
    fn a_drag_far_outside_the_area_does_not_overflow() {
        let text = "one\ntwo";
        let mut area = focused(text, 0);
        let x = area.text_rect().x + style().text_padding;
        let y = area.text_rect().y + style().text_padding;
        area.handle(
            text,
            &Event::PointerPressed {
                x,
                y,
                button: PointerButton::Primary,
            },
        );
        // Subtracting the padding from i32::MIN must not overflow.
        area.handle(text, &Event::PointerMoved { x, y: i32::MIN });
        assert_eq!(area.caret(), 0);
    }

    fn argb(color: crate::foundation::color::Color) -> u32 {
        0xff00_0000
            | u32::from(color.red) << 16
            | u32::from(color.green) << 8
            | u32::from(color.blue)
    }

    #[test]
    fn classic_frame_focus_ring_and_caret_are_painted_at_1x_and_2x() {
        let colors = palette();
        for factor in [1u32, 2] {
            let scale = Scale::new(factor).unwrap();
            // Logical 200 x 120 at this scale. The caret sits at the text's left edge.
            let surface = RasterSurface::new(200, 120, scale).unwrap();
            surface.clear(colors.content).unwrap();
            let mut area = focused("", 0).with_bounds(Rect {
                x: 0,
                y: 0,
                width: 200,
                height: 120,
            });
            area.paint(&surface, "").unwrap();
            let f = factor;
            // The outer border is the shadow colour, the inner ring is focus black.
            assert_eq!(
                surface.pixel(0, 0),
                Some(argb(colors.bevel_shadow)),
                "{f}x border"
            );
            assert_eq!(
                surface.pixel(f, f),
                Some(argb(colors.focus)),
                "{f}x focus ring"
            );
            // The caret: a one-logical-pixel column at the text's left edge, centred on the line.
            let left = 4;
            let middle = 4 + area.line_height() as u32 / 2;
            assert_eq!(
                surface.pixel(left * f, middle * f),
                Some(argb(colors.ink)),
                "{f}x caret"
            );
            // Away from the caret the content is the content colour.
            assert_eq!(
                surface.pixel(100 * f, 60 * f),
                Some(argb(colors.content)),
                "{f}x content"
            );
        }
    }

    #[test]
    fn the_caret_is_absent_when_unfocused_and_the_selection_paints_at_1x_and_2x() {
        let colors = palette();
        for factor in [1u32, 2] {
            let scale = Scale::new(factor).unwrap();
            let surface = RasterSurface::new(200, 120, scale).unwrap();
            surface.clear(colors.content).unwrap();
            let mut area = TextArea::new(1, "Document").with_bounds(Rect {
                x: 0,
                y: 0,
                width: 200,
                height: 120,
            });
            area.paint(&surface, "").unwrap();
            let f = factor;
            let left = 4;
            // Empty text has no glyph ink, so only a caret could darken this cell.
            let middle = 4 + area.line_height() as u32 / 2;
            assert_eq!(
                surface.pixel(left * f, middle * f),
                Some(argb(colors.content)),
                "{f}x no caret when unfocused"
            );

            // Select all of "abc\n". The selection runs past the last letter into
            // the newline's cell, which holds no glyph ink. Sample inside that cell
            // and just past it.
            let text = "abc\n";
            let surface = RasterSurface::new(200, 120, scale).unwrap();
            surface.clear(colors.content).unwrap();
            let mut area = focused(text, 0).with_bounds(Rect {
                x: 0,
                y: 0,
                width: 200,
                height: 120,
            });
            area.select_all(text);
            area.paint(&surface, text).unwrap();
            let row = 4 + area.line_height() as u32 / 2;
            // `measure` already rounds widths up to whole pixels.
            let letters = measure("abc", &area.font).width as u32;
            let space = measure(" ", &area.font).width as u32;
            assert_eq!(
                surface.pixel((left + letters + 1) * f, row * f),
                Some(argb(colors.selection)),
                "{f}x selection covers the newline cell"
            );
            assert_eq!(
                surface.pixel((left + letters + space + 2) * f, row * f),
                Some(argb(colors.content)),
                "{f}x past the selection"
            );
        }
    }

    impl TextArea {
        /// Test helper: mark the area hovered so wheel events reach it.
        fn hover_for_test(&mut self, text: &str) {
            let x = self.text_rect().x + 10;
            let y = self.text_rect().y + 10;
            self.handle(text, &Event::PointerMoved { x, y });
        }
    }
    fn preedit(text: &str, cursor: usize) -> Event {
        Event::InputMethod(InputMethodEvent::Preedit {
            text: text.into(),
            cursor,
        })
    }

    #[test]
    fn a_preedit_is_shown_but_changes_no_text_until_it_commits() {
        let mut area = focused("ab", 1);
        assert_eq!(
            area.handle("ab", &preedit("かな", 3)),
            TextAreaOutcome::Changed
        );
        assert_eq!(area.preedit(), Some(("かな", 3)));
        assert_eq!(area.caret(), 1);
        let result = edit(area.handle(
            "ab",
            &Event::InputMethod(InputMethodEvent::Commit("仮名".into())),
        ));
        assert_eq!(
            result,
            TextEdit {
                start: 1,
                end: 1,
                inserted: "仮名".into()
            }
        );
        assert_eq!(area.preedit(), None);
    }

    #[test]
    fn keys_belong_to_the_input_method_while_composing_except_escape() {
        let mut area = focused("ab", 1);
        area.handle("ab", &preedit("x", 1));
        assert_eq!(
            area.handle("ab", &key(Key::Character('q'))),
            TextAreaOutcome::Ignored
        );
        assert_eq!(area.handle("ab", &key(Key::Left)), TextAreaOutcome::Ignored);
        assert_eq!(area.caret(), 1);
        assert_eq!(
            area.handle("ab", &key(Key::Escape)),
            TextAreaOutcome::Changed
        );
        assert_eq!(area.preedit(), None);
        assert_eq!(area.handle("ab", &key(Key::Left)), TextAreaOutcome::Changed);
    }

    #[test]
    fn a_read_only_or_unfocused_area_does_not_compose() {
        let mut area = focused("ab", 1);
        area.read_only = true;
        assert_eq!(
            area.handle("ab", &preedit("x", 1)),
            TextAreaOutcome::Ignored
        );
        assert_eq!(area.preedit(), None);
        let mut area = focused("ab", 1);
        area.focused = false;
        assert_eq!(
            area.handle("ab", &preedit("x", 1)),
            TextAreaOutcome::Ignored
        );
    }

    #[test]
    fn composed_text_has_no_line_breaks_and_empty_preedit_ends_the_composition() {
        let mut area = focused("ab", 1);
        area.handle("ab", &preedit("a\r\nb", 3));
        assert_eq!(area.preedit(), Some(("ab", 1)));
        assert_eq!(area.handle("ab", &preedit("", 0)), TextAreaOutcome::Changed);
        assert_eq!(area.preedit(), None);
    }

    #[test]
    fn a_hidden_preedit_or_a_lost_input_method_drops_the_composition() {
        let mut area = focused("ab", 1);
        area.handle("ab", &preedit("x", 1));
        assert_eq!(
            area.handle("ab", &Event::InputMethod(InputMethodEvent::PreeditHidden)),
            TextAreaOutcome::Changed
        );
        area.handle("ab", &preedit("x", 1));
        assert_eq!(
            area.handle(
                "ab",
                &Event::InputMethodStatus(InputMethodStatus::Unavailable("gone".into()))
            ),
            TextAreaOutcome::Changed
        );
        assert_eq!(area.preedit(), None);
    }

    #[test]
    fn a_click_during_a_composition_resets_the_input_method() {
        let mut area = focused("ab", 1);
        let mut control = Control::default();
        area.handle_with_input("ab", &preedit("x", 1), &mut control);
        assert!(!control.input_reset_requested());
        let mut control = Control::default();
        area.handle_with_input(
            "ab",
            &Event::PointerPressed {
                x: area.bounds.x + 20,
                y: area.bounds.y + 8,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        assert_eq!(area.preedit(), None);
        assert!(control.input_reset_requested());
    }

    #[test]
    fn a_focused_editable_area_asks_for_text_input_and_reports_its_caret() {
        let mut area = focused("ab\ncd", 4);
        let mut control = Control::default();
        area.sync_input_method("ab\ncd", &mut control);
        assert_eq!(control.text_input_request(), Some(true));
        let caret = control.input_cursor_request().expect("caret rectangle");
        let first_line = area.caret_bounds("ab\ncd");
        assert_eq!(caret, first_line);
        // Caret on the second line is below the top of the text.
        let mut top = focused("ab\ncd", 0);
        top.sync_input_method("ab\ncd", &mut Control::default());
        assert!(caret.y > top.caret_bounds("ab\ncd").y);
        // Losing focus withdraws the request once.
        area.focused = false;
        let mut control = Control::default();
        area.sync_input_method("ab\ncd", &mut control);
        assert_eq!(control.text_input_request(), Some(false));
        let mut control = Control::default();
        area.sync_input_method("ab\ncd", &mut control);
        assert_eq!(control.text_input_request(), None);
    }

    #[test]
    fn a_read_only_area_never_asks_for_text_input() {
        let mut area = focused("ab", 1);
        area.read_only = true;
        let mut control = Control::default();
        area.sync_input_method("ab", &mut control);
        assert_eq!(control.text_input_request(), None);
    }

    #[test]
    fn the_caret_rectangle_follows_the_composition() {
        let mut area = focused("ab", 1);
        let before = area.caret_bounds("ab");
        area.handle("ab", &preedit("wide", 4));
        assert!(area.caret_bounds("ab").x > before.x);
    }

    #[test]
    fn a_composition_paints_an_underline_and_leaves_the_text_alone() {
        let mut area = focused("ab", 1);
        let surface = RasterSurface::new(320, 200, Scale::new(1).unwrap()).unwrap();
        area.paint(&surface, "ab").unwrap();
        area.handle("ab", &preedit("wide", 4));
        area.paint(&surface, "ab").unwrap();
        let lh = area.line_height();
        let row = (area.text_rect().y + style().text_padding + lh - 1) as u32;
        let x = (area.text_left() + area.x_in_line("abwide", 3)).round() as u32;
        assert_ne!(
            surface.pixel(x, row),
            surface.pixel(x, row.saturating_sub(lh as u32 / 2)),
            "underline row differs from the glyph row above it"
        );
        assert_eq!(area.selected_text("ab"), None);
    }
}
