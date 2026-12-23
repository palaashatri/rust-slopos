//! Search (Super+Space): type to search applications, settings panels,
//! session actions and files in the home folder; Up/Down to choose, Enter to
//! open, Escape to close. Ranking, the typed providers and keyboard selection
//! live in `slopos_core::launcher_search` and are tested without a display;
//! this module draws the shared model with a toolkit text field and list.
//! The file snapshot is one bounded walk when the launcher opens, so nothing
//! here polls or keeps a watcher running.

use slopos_core::desktop_entry::DesktopApp;
use slopos_core::launcher_search::{
    self as search, ActionProvider, AppProvider, Candidate, FileProvider, Key as SearchKey,
    Outcome as SearchOutcome, PanelProvider, ResultKind, SearchProvider, Target,
};
use slopos_ui::controls::list::{ListOutcome, ListView};
use slopos_ui::controls::text_field::{TextField, TextFieldOutcome};
use slopos_ui::event::{Event, Key, Modifiers};
use slopos_ui::foundation::geometry::Rect;
use slopos_ui::render::{RasterSurface, RenderError};
use slopos_ui::text::{measure, Font};
use slopos_ui::theme::palette;

pub const WIDTH: u32 = 520;
pub const HEIGHT: u32 = 360;
const FIELD_ID: u64 = 500;
const LIST_ID: u64 = 510;
const ROW_HEIGHT: u32 = 36;
/// How deep and how wide the home-folder walk goes when the launcher opens.
const FILE_DEPTH: usize = 3;
const FILE_LIMIT: usize = search::MAX_FILE_CANDIDATES;

/// What the launcher wants the bar to do after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    None,
    Repaint,
    Close,
    /// Run this target now.
    Open(Target),
    /// Ask the user to confirm this target first (Restart, Shut Down, Log Out).
    Confirm(Target),
}

pub struct Launcher {
    pub apps: Vec<DesktopApp>,
    pub field: TextField,
    pub list: ListView,
    model: search::Launcher,
    /// Rows currently shown, copied out of the model so painting borrows once.
    rows: Vec<Candidate>,
    font: Font,
}

/// Candidates for the launcher: applications, panels, actions, then the files
/// of `files` (a snapshot the caller took with [`search::scan_files`]).
pub fn candidates(apps: &[DesktopApp], files: &[std::path::PathBuf]) -> Vec<Candidate> {
    let providers: [&dyn SearchProvider; 4] = [
        &AppProvider { apps },
        &PanelProvider,
        &ActionProvider,
        &FileProvider { paths: files },
    ];
    search::collect(&providers)
}

/// A bounded snapshot of the files under `home` for the file provider.
pub fn scan_home(home: &std::path::Path) -> Vec<std::path::PathBuf> {
    search::scan_files(home, FILE_DEPTH, FILE_LIMIT)
}

impl Launcher {
    pub fn new(apps: Vec<DesktopApp>, files: &[std::path::PathBuf]) -> Self {
        let model = search::Launcher::new(candidates(&apps, files));
        let mut field = TextField::new(FIELD_ID, "Search");
        field.bounds = Rect {
            x: 12,
            y: 34,
            width: WIDTH - 24,
            height: 22,
        };
        field.focused = true;
        let mut list = ListView::new(LIST_ID, "Results", ROW_HEIGHT);
        list.driven_by_field = true;
        list.set_bounds(Rect {
            x: 12,
            y: 64,
            width: WIDTH - 24,
            height: HEIGHT - 64 - 30,
        });
        let mut launcher = Self {
            apps,
            field,
            list,
            model,
            rows: Vec::new(),
            font: Font::system(12.0),
        };
        launcher.refresh();
        launcher
    }

    /// Adds the files of a snapshot taken after the launcher opened. The
    /// query stays; results are ranked again with the files included.
    pub fn set_files(&mut self, files: &[std::path::PathBuf]) {
        self.model = search::Launcher::new(candidates(&self.apps, files));
        self.refresh();
    }

    fn refresh(&mut self) {
        self.model.set_query(self.field.text());
        self.rows = self.model.results().cloned().collect();
        self.list.reset(self.rows.len());
        if !self.rows.is_empty() {
            self.list.select_only(0);
        }
    }

    /// The model's selection follows the list cursor, so Enter and the
    /// accessible labels agree with what is highlighted.
    fn sync_selection(&mut self) {
        let Some(row) = self.list.cursor() else {
            return;
        };
        match self.model.selected() {
            Some(current) if current < row => {
                for _ in current..row {
                    self.model.handle_key(SearchKey::Down);
                }
            }
            Some(current) if current > row => {
                for _ in row..current {
                    self.model.handle_key(SearchKey::Up);
                }
            }
            _ => {}
        }
    }

    fn outcome(outcome: SearchOutcome) -> Outcome {
        match outcome {
            SearchOutcome::Ignored => Outcome::None,
            SearchOutcome::Activate(target) => Outcome::Open(target),
            SearchOutcome::Confirm(target) => Outcome::Confirm(target),
            SearchOutcome::Dismiss => Outcome::Close,
        }
    }

    /// Handle input in launcher coordinates.
    pub fn handle(&mut self, event: &Event, modifiers: Modifiers) -> Outcome {
        if let Event::KeyPressed { key, .. } = event {
            match key {
                Key::Escape => return Outcome::Close,
                Key::Enter => {
                    self.sync_selection();
                    return Self::outcome(self.model.handle_key(SearchKey::Enter));
                }
                // Arrows move through results while typing.
                Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::Home | Key::End => {
                    let names = |_: usize| String::new();
                    self.list.focused = true;
                    self.list.handle(event, modifiers, &names);
                    self.list.focused = false;
                    self.sync_selection();
                    return Outcome::Repaint;
                }
                _ => {}
            }
        }
        // A press outside the launcher closes it.
        if let Event::PointerPressed { x, y, .. } = event {
            if *x < 0 || *y < 0 || *x >= WIDTH as i32 || *y >= HEIGHT as i32 {
                return Outcome::Close;
            }
        }
        match self.field.handle(event) {
            TextFieldOutcome::Edited => {
                self.refresh();
                return Outcome::Repaint;
            }
            TextFieldOutcome::Ignored => {}
            _ => return Outcome::Repaint,
        }
        let names: Vec<String> = self.rows.iter().map(|row| row.title.clone()).collect();
        let label = |row: usize| names.get(row).cloned().unwrap_or_default();
        match self.list.handle(event, modifiers, &label) {
            ListOutcome::Activated(row) => {
                self.list.select_only(row);
                self.sync_selection();
                Self::outcome(self.model.handle_key(SearchKey::Enter))
            }
            ListOutcome::Ignored => Outcome::None,
            _ => {
                self.sync_selection();
                Outcome::Repaint
            }
        }
    }

    pub fn paint(
        &mut self,
        surface: &RasterSurface,
        icon: &mut dyn FnMut(&str) -> Option<slopos_ui::image::Image>,
    ) -> Result<(), RenderError> {
        let colors = palette();
        let bounds = Rect {
            x: 0,
            y: 0,
            width: WIDTH,
            height: HEIGHT,
        };
        surface.fill_rect(bounds, colors.surface)?;
        surface.stroke_rect(bounds, colors.border)?;
        let bold = self.font.clone().bold();
        surface.draw_text("Search", 12, 10, &bold, colors.ink)?;
        self.field.paint(surface)?;
        let icons: Vec<Option<slopos_ui::image::Image>> = self
            .list
            .visible_rows()
            .map(|row| {
                self.rows
                    .get(row)
                    .and_then(|candidate| match &candidate.target {
                        Target::App { id } => self
                            .apps
                            .iter()
                            .find(|app| &app.id == id)
                            .and_then(|app| icon(&app.icon)),
                        Target::Panel { argument } => icon(panel_icon(argument)),
                        Target::Action(_) => icon("system-shutdown"),
                        Target::File { .. } => icon("text-x-generic"),
                    })
            })
            .collect();
        let first = self.list.visible_rows().start;
        let rows = &self.rows;
        let font = &self.font;
        let line = measure("Ag", font).height as i32;
        self.list.paint(surface, |surface, row, rect, selected| {
            let candidate = &rows[row];
            if let Some(Some(image)) = icons.get(row - first) {
                surface.draw_image_scaled(image, rect.x + 6, rect.y + 4, 28, 28)?;
            }
            let (ink, secondary) = if selected {
                (colors.selection_ink, colors.selection_ink)
            } else {
                (colors.ink, colors.ink_secondary)
            };
            surface.draw_text(&candidate.title, rect.x + 42, rect.y + 3, &bold, ink)?;
            let detail = detail_line(candidate);
            surface.draw_text(&detail, rect.x + 42, rect.y + 5 + line, font, secondary)
        })?;
        surface.draw_text(
            &self.model.status_text(),
            12,
            HEIGHT as i32 - 22,
            font,
            colors.ink_secondary,
        )
    }

    pub fn accessibility_nodes(&self) -> Vec<(u64, accesskit::Node)> {
        let mut nodes = vec![(FIELD_ID, self.field.accessibility_node())];
        let label = |row: usize| self.model.accessible_label(row).unwrap_or_default();
        nodes.extend(self.list.accessibility_nodes(&label));
        nodes
    }

    pub fn focus_node(&self) -> u64 {
        FIELD_ID
    }
}

/// The picture of what a settings panel is about.
fn panel_icon(argument: &str) -> &'static str {
    match argument {
        "network" => "network-wireless",
        "sound" => "audio-volume-high",
        "display" => "video-display",
        "bluetooth" => "bluetooth",
        "datetime" => "preferences-system-time",
        "desktop" => "user-desktop",
        "appearance" => "preferences-desktop-theme",
        "keyboard" => "input-keyboard",
        "power" => "battery-good",
        "printers" => "printer",
        "dock" => "preferences-desktop",
        _ => "preferences-system",
    }
}

/// The second line of a row: what kind of thing it is, and where it lives.
fn detail_line(candidate: &Candidate) -> String {
    let kind = match candidate.kind() {
        ResultKind::App => "Application",
        ResultKind::Panel => "Settings",
        ResultKind::Action => "Action",
        ResultKind::File => "File",
    };
    if candidate.subtitle.is_empty() || candidate.subtitle == kind {
        kind.to_owned()
    } else {
        format!("{kind} — {}", candidate.subtitle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slopos_core::launcher_search::Action;
    use std::path::PathBuf;

    fn app(id: &str, name: &str, comment: &str) -> DesktopApp {
        DesktopApp {
            id: id.into(),
            name: name.into(),
            argv: vec![id.into()],
            icon: String::new(),
            comment: comment.into(),
            terminal: false,
            startup_wm_class: String::new(),
            mime_types: Vec::new(),
            exec: id.into(),
        }
    }

    fn key(key: Key) -> Event {
        Event::KeyPressed {
            key,
            modifiers: Modifiers::default(),
        }
    }

    fn type_text(launcher: &mut Launcher, text: &str) {
        for c in text.chars() {
            launcher.handle(&key(Key::Character(c)), Modifiers::default());
        }
    }

    fn launcher() -> Launcher {
        let apps = vec![
            app("slopos-files", "Files", "Browse files"),
            app("slopos-calculator", "Calculator", "Do sums"),
        ];
        let files = vec![
            PathBuf::from("/home/u/Documents/budget.ods"),
            PathBuf::from("/home/u/notes.txt"),
        ];
        Launcher::new(apps, &files)
    }

    #[test]
    fn files_that_arrive_after_opening_join_the_results_and_keep_the_query() {
        let apps = vec![app("slopos-files", "Files", "Browse files")];
        let mut launcher = Launcher::new(apps, &[]);
        assert!(
            launcher
                .rows
                .iter()
                .all(|row| row.kind() != ResultKind::File),
            "no files before the snapshot"
        );
        type_text(&mut launcher, "budget");
        assert!(launcher
            .rows
            .iter()
            .all(|row| row.kind() != ResultKind::File));
        launcher.set_files(&[PathBuf::from("/home/u/Documents/budget.ods")]);
        assert_eq!(launcher.field.text(), "budget", "the typed query stays");
        assert!(
            launcher
                .rows
                .iter()
                .any(|row| row.kind() == ResultKind::File),
            "the late file is found by the query typed before it arrived"
        );
    }

    #[test]
    fn a_row_never_repeats_its_kind_in_the_detail_line() {
        let launcher = launcher();
        let panel = launcher
            .rows
            .iter()
            .find(|row| row.kind() == ResultKind::Panel)
            .unwrap();
        assert_eq!(detail_line(panel), "Settings");
        let file = launcher
            .rows
            .iter()
            .find(|row| row.kind() == ResultKind::File)
            .unwrap();
        assert!(detail_line(file).starts_with("File — /home/u"));
    }

    #[test]
    fn an_empty_query_lists_apps_panels_actions_and_files() {
        let launcher = launcher();
        let kinds: Vec<ResultKind> = launcher.rows.iter().map(Candidate::kind).collect();
        for kind in [
            ResultKind::App,
            ResultKind::Panel,
            ResultKind::Action,
            ResultKind::File,
        ] {
            assert!(kinds.contains(&kind), "no {kind:?} result");
        }
    }

    #[test]
    fn typing_finds_each_kind_of_result() {
        let mut launcher = launcher();
        type_text(&mut launcher, "calc");
        assert_eq!(launcher.rows[0].title, "Calculator");
        let mut launcher = self::launcher();
        type_text(&mut launcher, "wifi");
        assert_eq!(
            launcher.rows[0].target,
            Target::Panel {
                argument: "network"
            }
        );
        let mut launcher = self::launcher();
        type_text(&mut launcher, "budget");
        assert_eq!(
            launcher.rows[0].target,
            Target::File {
                path: PathBuf::from("/home/u/Documents/budget.ods")
            }
        );
        let mut launcher = self::launcher();
        type_text(&mut launcher, "reboot");
        assert_eq!(launcher.rows[0].target, Target::Action(Action::Restart));
    }

    #[test]
    fn arrows_move_and_enter_opens_the_highlighted_row() {
        let mut launcher = launcher();
        type_text(&mut launcher, "s");
        let second = launcher.rows[1].target.clone();
        assert_eq!(
            launcher.handle(&key(Key::Down), Modifiers::default()),
            Outcome::Repaint
        );
        match launcher.handle(&key(Key::Enter), Modifiers::default()) {
            Outcome::Open(target) | Outcome::Confirm(target) => assert_eq!(target, second),
            other => panic!("Enter gave {other:?}"),
        }
    }

    #[test]
    fn actions_that_end_the_session_ask_first_and_lock_does_not() {
        let mut launcher = launcher();
        type_text(&mut launcher, "shut down");
        assert_eq!(
            launcher.handle(&key(Key::Enter), Modifiers::default()),
            Outcome::Confirm(Target::Action(Action::ShutDown))
        );
        let mut launcher = self::launcher();
        type_text(&mut launcher, "lock screen");
        assert_eq!(
            launcher.handle(&key(Key::Enter), Modifiers::default()),
            Outcome::Open(Target::Action(Action::Lock))
        );
    }

    #[test]
    fn escape_and_a_press_outside_close_and_a_missing_match_does_nothing() {
        let mut launcher = launcher();
        assert_eq!(
            launcher.handle(&key(Key::Escape), Modifiers::default()),
            Outcome::Close
        );
        let outside = Event::PointerPressed {
            x: -5,
            y: 10,
            button: slopos_ui::event::PointerButton::Primary,
        };
        assert_eq!(
            launcher.handle(&outside, Modifiers::default()),
            Outcome::Close
        );
        type_text(&mut launcher, "zzzzqq");
        assert!(launcher.rows.is_empty());
        assert_eq!(
            launcher.handle(&key(Key::Enter), Modifiers::default()),
            Outcome::None
        );
        assert!(launcher.model.status_text().contains("No results"));
    }

    #[test]
    fn accessible_labels_name_kind_position_and_confirmation() {
        let mut launcher = launcher();
        type_text(&mut launcher, "restart");
        let label = launcher.model.accessible_label(0).unwrap();
        assert!(label.contains("Restart, Action, 1 of"), "{label}");
        assert!(label.ends_with("asks for confirmation"), "{label}");
        let nodes = launcher.accessibility_nodes();
        assert!(nodes.iter().any(|(id, _)| *id == FIELD_ID));
    }

    #[test]
    fn the_home_walk_is_bounded_and_skips_hidden_files_and_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b/c/d")).unwrap();
        std::fs::write(dir.path().join("top.txt"), b"x").unwrap();
        std::fs::write(dir.path().join(".hidden"), b"x").unwrap();
        std::fs::write(dir.path().join("a/b/c/deep.txt"), b"x").unwrap();
        std::fs::write(dir.path().join("a/b/c/d/too-deep.txt"), b"x").unwrap();
        let files = scan_home(dir.path());
        let names: Vec<String> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"top.txt".to_string()));
        assert!(!names.contains(&".hidden".to_string()));
        assert!(!names.contains(&"too-deep.txt".to_string()), "{names:?}");
    }

    #[test]
    fn every_settings_panel_has_its_own_picture_in_the_icon_theme() {
        let theme = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../themes/platinum/icon-theme/scalable");
        let mut seen = std::collections::HashSet::new();
        let mut candidates = Vec::new();
        search::SearchProvider::candidates(&search::PanelProvider, &mut candidates);
        assert!(!candidates.is_empty());
        for candidate in candidates {
            let Target::Panel { argument } = candidate.target else {
                continue;
            };
            let name = panel_icon(argument);
            assert_ne!(name, "preferences-system", "{argument} has no picture");
            assert!(seen.insert(name), "{name} is used twice");
            assert!(
                ["apps", "devices", "places", "status"]
                    .iter()
                    .any(|dir| theme.join(dir).join(format!("{name}.svg")).is_file()),
                "{name} is not in the icon theme"
            );
        }
    }
}
