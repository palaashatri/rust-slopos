//! SLOPOS Text Editor: a plain-text editor on the SLOPOS toolkit.
//!
//! The text lives in [`document::Document`], which handles undo, the modified
//! flag, file limits and atomic saves. The window shows it through the
//! toolkit's multi-line [`TextArea`] and keeps the menus, dialogs and status
//! line.

mod document;

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use document::{find, Document, DocumentError, Overwrite, Seen};
use slopos_ui::accessibility::{text_label, window_tree};
use slopos_ui::controls::dialog::{Dialog, DialogOutcome};
use slopos_ui::controls::file_chooser::{ChooserOutcome, FileChooser};
use slopos_ui::controls::menu::{menu_bar_height, MenuBar, MenuBarOutcome, MenuItem};
use slopos_ui::controls::text_area::{TextArea, TextAreaOutcome, TextEdit};
use slopos_ui::event::{Event, Key, Modifiers};
use slopos_ui::foundation::geometry::{Rect, Scale};
use slopos_ui::platform::{self, App, Control, Proxy, WindowOptions};
use slopos_ui::render::{RasterSurface, RenderError};
use slopos_ui::text::{measure, Font};
use slopos_ui::theme::palette;

use document::MAX_FILE_BYTES;

const WIDTH: u32 = 640;
const HEIGHT: u32 = 480;
const STATUS_HEIGHT: u32 = 20;

const MENU_ID: u64 = 10;
const TEXT_ID: u64 = 100;
const STATUS_ID: u64 = 101;
const DIALOG_ID: u64 = 200;
const CHOOSER_ID: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    New,
    Open,
    Save,
    SaveAs,
    Close,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    Find,
    FindNext,
}

/// (label, shortcut, command). An empty label is a separator.
type Entry = (&'static str, &'static str, Option<Command>);

const FILE_MENU: &[Entry] = &[
    ("New", "Ctrl+N", Some(Command::New)),
    ("Open…", "Ctrl+O", Some(Command::Open)),
    ("", "", None),
    ("Save", "Ctrl+S", Some(Command::Save)),
    ("Save As…", "Ctrl+Shift+S", Some(Command::SaveAs)),
    ("", "", None),
    ("Close", "Ctrl+W", Some(Command::Close)),
];

const EDIT_MENU: &[Entry] = &[
    ("Undo", "Ctrl+Z", Some(Command::Undo)),
    ("Redo", "Ctrl+Shift+Z", Some(Command::Redo)),
    ("", "", None),
    ("Cut", "Ctrl+X", Some(Command::Cut)),
    ("Copy", "Ctrl+C", Some(Command::Copy)),
    ("Paste", "Ctrl+V", Some(Command::Paste)),
    ("", "", None),
    ("Select All", "Ctrl+A", Some(Command::SelectAll)),
    ("Find…", "Ctrl+F", Some(Command::Find)),
    ("Find Next", "F3", Some(Command::FindNext)),
];

const MENUS: [&[Entry]; 2] = [FILE_MENU, EDIT_MENU];

/// What to do once a question about unsaved changes is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    New,
    Open,
    Close,
}

/// What an open dialog is asking, which decides how its answer is used.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ask {
    /// Buttons: Cancel, Discard, Save.
    Unsaved(Next),
    /// Buttons: Cancel, Save. The field holds the file name.
    SaveAs(Option<Next>),
    /// Buttons: Cancel, Replace or Overwrite. Holds the existing file, what to
    /// run after a successful save, and which file the answer is about.
    Overwrite(PathBuf, Option<Next>, Overwrite),
    /// Buttons: Cancel, Find Next. The field holds the search text.
    Find,
    /// Button: OK.
    Message,
}

/// The slot where the window's wake proxy is stored once the window exists.
type WakeSlot = Arc<Mutex<Option<Proxy>>>;

/// A file operation running on a worker thread. While one runs, the text is
/// read-only and undo, redo, new, open and save wait for it.
#[derive(Debug)]
enum Busy {
    Opening { path: PathBuf },
    Saving { path: PathBuf, next: Option<Next> },
}

/// A finished worker operation, handed back to the UI thread.
enum Done {
    Opened(Result<Document, DocumentError>),
    Saved(Result<(), DocumentError>),
}

/// Wake the event loop, if the window exists yet.
fn wake(slot: &WakeSlot) {
    if let Ok(guard) = slot.lock() {
        if let Some(proxy) = guard.as_ref() {
            proxy.wake();
        }
    }
}

pub struct TextEditorApp {
    window: (u32, u32),
    menu: MenuBar,
    document: Document,
    area: TextArea,
    chooser: Option<FileChooser>,
    dialog: Option<(Dialog, Ask)>,
    find: String,
    status: String,
    font: Font,
    busy: Option<Busy>,
    done_tx: mpsc::Sender<Done>,
    done_rx: mpsc::Receiver<Done>,
    wake: WakeSlot,
}

impl TextEditorApp {
    pub fn new(path: Option<&Path>) -> Self {
        let mut area = TextArea::new(TEXT_ID, "Document");
        area.max_len = MAX_FILE_BYTES as usize;
        area.focused = true;
        let (done_tx, done_rx) = mpsc::channel();
        let mut app = Self {
            window: (WIDTH, HEIGHT),
            menu: MenuBar::new(
                MENU_ID,
                vec![
                    ("File", menu_items(FILE_MENU)),
                    ("Edit", menu_items(EDIT_MENU)),
                ],
            ),
            document: Document::new(),
            area,
            chooser: None,
            dialog: None,
            find: String::new(),
            status: "Ready".into(),
            font: Font::system(12.0),
            busy: None,
            done_tx,
            done_rx,
            wake: Arc::new(Mutex::new(None)),
        };
        app.layout();
        if let Some(path) = path {
            app.start_open(path.to_owned());
        }
        app.refresh_menus();
        app
    }

    fn layout(&mut self) {
        let (width, height) = self.window;
        self.menu.bounds = Rect {
            x: 0,
            y: 0,
            width,
            height: menu_bar_height(),
        };
        // The menu's height is 0 while the desktop's global menu bar shows
        // the menus, so the document then starts at the top of the window.
        let menu_height = self.menu.height();
        self.area.bounds = Rect {
            x: 0,
            y: menu_height as i32,
            width,
            height: height.saturating_sub(menu_height + STATUS_HEIGHT),
        };
        if let Some((dialog, _)) = &mut self.dialog {
            dialog.layout(self.window);
        }
        if let Some(chooser) = &mut self.chooser {
            chooser.layout(self.window);
        }
    }

    fn status_y(&self) -> i32 {
        self.window.1.saturating_sub(STATUS_HEIGHT) as i32
    }

    fn status_right(&self) -> String {
        let caret = self.area.caret();
        let (line, column) = self.document.line_col(caret);
        format!("Ln {line}, Col {column}")
    }

    fn enabled(&self, command: Command) -> bool {
        match command {
            Command::Undo => self.document.can_undo(),
            Command::Redo => self.document.can_redo(),
            _ => true,
        }
    }

    fn refresh_menus(&mut self) {
        for (menu, entries) in MENUS.iter().enumerate() {
            for (item, (_, _, command)) in entries.iter().enumerate() {
                if let Some(command) = command {
                    let enabled = self.enabled(*command);
                    self.menu.menus[menu].items[item].enabled = enabled;
                }
            }
        }
    }

    fn open_dialog(&mut self, dialog: Dialog, ask: Ask) {
        let mut dialog = dialog;
        dialog.layout(self.window);
        // The release of a drag under way goes to the question, not the area.
        self.area.cancel_drag();
        self.dialog = Some((dialog, ask));
    }

    fn message(&mut self, title: &str, text: &str) {
        self.status = title.to_owned();
        let dialog = Dialog::new(DIALOG_ID, title, text, &["OK"]);
        self.open_dialog(dialog, Ask::Message);
    }

    /// The folder for a new file: the document's folder, else the home folder.
    /// A document opened with a bare file name lives in the current folder.
    fn save_dir(&self) -> PathBuf {
        if let Some(path) = self.document.path() {
            return match path.parent() {
                Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
                _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            };
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"))
    }

    fn open_path(&mut self, path: &Path) {
        match Document::open(path) {
            Ok(document) => {
                self.document = document;
                let text = self.document.text();
                self.area.place_caret(text, 0);
                self.status = format!("Opened {}", self.document.title());
            }
            Err(error) => {
                self.message(
                    "Could not open the file",
                    &format!("{}: {}.", path.display(), error.reason()),
                );
            }
        }
    }

    fn open_chooser(&mut self) {
        let dir = self.save_dir();
        let mut chooser = FileChooser::new(CHOOSER_ID, "Open Text File", &dir, None);
        chooser.layout(self.window);
        self.area.cancel_drag();
        self.chooser = Some(chooser);
    }

    /// Run `next` now, or ask first when the document has unsaved changes.
    fn request(&mut self, next: Next, control: &mut Control) {
        if self.document.is_modified() {
            let title = self.document.title();
            let dialog = Dialog::new(
                DIALOG_ID,
                "Unsaved changes",
                &format!("Save the changes to “{title}” first?"),
                &["Cancel", "Discard", "Save"],
            );
            self.open_dialog(dialog, Ask::Unsaved(next));
        } else {
            self.perform(next, control);
        }
    }

    fn perform(&mut self, next: Next, control: &mut Control) {
        match next {
            Next::New => {
                self.document = Document::new();
                let text = self.document.text();
                self.area.place_caret(text, 0);
                self.status = "New document".into();
            }
            Next::Open => self.open_chooser(),
            Next::Close => control.quit(),
        }
    }

    /// Save the document, or ask for a name first. Runs `next` after a
    /// successful save.
    fn save(&mut self, next: Option<Next>) {
        let Some(path) = self.document.path().map(Path::to_path_buf) else {
            self.save_as_dialog(next);
            return;
        };
        self.start_save(path, next, self.document.own_file());
    }

    /// Tell the user a save did not happen; the document keeps its file and
    /// its unsaved text.
    fn save_failed(&mut self, path: &Path, error: &DocumentError) {
        self.message(
            "Could not save",
            &format!("{}: {}.", path.display(), error.reason()),
        );
    }

    fn save_as_dialog(&mut self, next: Option<Next>) {
        let name = self.document.title();
        let name = if self.document.path().is_some() {
            name
        } else {
            "Untitled.txt".into()
        };
        let dir = self.save_dir();
        let dialog = Dialog::new(
            DIALOG_ID,
            "Save As",
            &format!("Enter a file name. It will be saved in {}.", dir.display()),
            &["Cancel", "Save"],
        )
        .with_field("File name", &name);
        self.open_dialog(dialog, Ask::SaveAs(next));
    }

    fn save_as_name(&mut self, name: &str, next: Option<Next>) {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            self.message("Not saved", "Enter a file name without slashes.");
            return;
        }
        let dir = self.save_dir();
        let path = dir.join(name);
        let same_file = self.document.path() == Some(path.as_path());
        if path.is_dir() {
            self.message(
                "Not saved",
                &format!("{} is a folder. Choose another name.", path.display()),
            );
            return;
        }
        if path.exists() && !same_file {
            // Replacing a file destroys its contents, so the user must say so.
            let dialog = Dialog::new(
                DIALOG_ID,
                "Replace file?",
                &format!(
                    "“{name}” already exists in {}. Replacing it overwrites that file.",
                    dir.display()
                ),
                &["Cancel", "Replace"],
            );
            self.open_dialog(dialog, Ask::Overwrite(path, next, Overwrite::Always));
            return;
        }
        // Saving over the document's own file is a plain save. A new name
        // that is free when checked is still committed without replacing
        // anything, so a file created in the meantime is not overwritten.
        if same_file {
            self.save(next);
        } else {
            self.start_save(path, next, Overwrite::Never);
        }
    }

    /// Ask before writing over what another program put in the file.
    fn ask_about_change(&mut self, path: PathBuf, next: Option<Next>, seen: Seen) {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut dialog = Dialog::new(
            DIALOG_ID,
            "The file changed",
            &format!(
                "“{name}” was changed by another program. Overwriting it loses those changes."
            ),
            &["Cancel", "Overwrite"],
        );
        dialog.set_default(0);
        self.status = "Not saved".into();
        self.open_dialog(dialog, Ask::Overwrite(path, next, Overwrite::IfSame(seen)));
    }

    /// Run `work` on a worker thread. Its result is sent back to the UI thread,
    /// which is woken to apply it. Nothing here waits for the work.
    fn spawn_work(&mut self, work: impl FnOnce() -> Done + Send + 'static) {
        let tx = self.done_tx.clone();
        let slot = self.wake.clone();
        thread::spawn(move || {
            let _ = tx.send(work());
            wake(&slot);
        });
    }

    /// Refuse a file operation while another is running.
    fn refuse_while_busy(&mut self) -> bool {
        if self.busy.is_some() {
            self.status = "Busy: wait for the file operation to finish".into();
            return true;
        }
        false
    }

    /// Open `path` on a worker thread. The current text stays until the file
    /// is read, and it is read-only meanwhile.
    fn start_open(&mut self, path: PathBuf) {
        if self.refuse_while_busy() {
            return;
        }
        self.status = format!("Opening {}…", path.display());
        self.busy = Some(Busy::Opening { path: path.clone() });
        self.area.read_only = true;
        self.spawn_work(move || Done::Opened(Document::open(&path)));
    }

    /// Save the text to `path` on a worker thread. The text is copied first, so
    /// the copy written is the text at the time of the request. `overwrite`
    /// says what may happen to a file already there.
    fn start_save(&mut self, path: PathBuf, next: Option<Next>, overwrite: Overwrite) {
        if self.refuse_while_busy() {
            return;
        }
        let bytes = self.document.text_bytes();
        self.status = format!("Saving {}…", path.display());
        self.busy = Some(Busy::Saving {
            path: path.clone(),
            next,
        });
        self.area.read_only = true;
        self.spawn_work(move || Done::Saved(document::write_file(&path, &bytes, overwrite)));
    }

    /// Apply a worker result on the UI thread. A result that does not match
    /// the running operation is put back for the matching one.
    fn handle_done(&mut self, done: Done, control: &mut Control) {
        let Some(busy) = self.busy.take() else {
            return;
        };
        match (done, busy) {
            (Done::Opened(result), Busy::Opening { path }) => {
                self.area.read_only = false;
                match result {
                    Ok(document) => {
                        self.document = document;
                        let text = self.document.text();
                        self.area.place_caret(text, 0);
                        self.status = format!("Opened {}", self.document.title());
                    }
                    Err(error) => self.message(
                        "Could not open the file",
                        &format!("{}: {}.", path.display(), error.reason()),
                    ),
                }
            }
            (Done::Saved(result), Busy::Saving { path, next }) => {
                self.area.read_only = false;
                match result {
                    Ok(()) => {
                        self.document.commit_save(path);
                        self.status = format!("Saved {}", self.document.title());
                        if let Some(next) = next {
                            self.perform(next, control);
                        }
                    }
                    Err(DocumentError::ChangedOnDisk(seen)) => {
                        self.ask_about_change(path, next, seen)
                    }
                    Err(error) => self.save_failed(&path, &error),
                }
            }
            (_, busy) => self.busy = Some(busy),
        }
    }

    /// Apply the worker's result, if it has finished.
    fn finish_work(&mut self, control: &mut Control) {
        while let Ok(done) = self.done_rx.try_recv() {
            self.handle_done(done, control);
        }
    }

    fn find_dialog(&mut self) {
        let dialog = Dialog::new(
            DIALOG_ID,
            "Find",
            "Find the text:",
            &["Cancel", "Find Next"],
        )
        .with_field("Find", &self.find);
        self.open_dialog(dialog, Ask::Find);
    }

    fn find_next(&mut self) {
        if self.find.is_empty() {
            self.find_dialog();
            return;
        }
        let from = self.area.caret();
        let text = self.document.text();
        match find(text, &self.find, from) {
            Some((start, end)) => {
                self.area.select(text, start, end);
                self.status = format!("Found “{}”", self.find);
            }
            None => self.status = format!("“{}” was not found", self.find),
        }
    }

    fn answer(&mut self, ask: Ask, index: usize, text: Option<String>, control: &mut Control) {
        match ask {
            Ask::Message => {}
            Ask::Unsaved(next) => match index {
                // Cancel: nothing is discarded and the action does not run.
                0 => {}
                1 => self.perform(next, control),
                _ => self.save(Some(next)),
            },
            Ask::SaveAs(next) => {
                if index == 1 {
                    let name = text.unwrap_or_default();
                    self.save_as_name(name.trim(), next);
                }
            }
            Ask::Overwrite(path, next, overwrite) => {
                // Cancel keeps the existing file; the other button writes
                // over it.
                if index == 1 {
                    self.start_save(path, next, overwrite);
                }
            }
            Ask::Find => {
                if index == 1 {
                    self.find = text.unwrap_or_default();
                    self.find_next();
                }
            }
        }
    }

    fn run(&mut self, command: Command, control: &mut Control) {
        if !self.enabled(command) {
            return;
        }
        // Undo, redo and the file commands would change the text, or the file,
        // that a running save or open is working on.
        let changes_document = matches!(
            command,
            Command::New
                | Command::Open
                | Command::Save
                | Command::SaveAs
                | Command::Close
                | Command::Undo
                | Command::Redo
        );
        if changes_document && self.refuse_while_busy() {
            return;
        }
        match command {
            Command::New => self.request(Next::New, control),
            Command::Open => self.request(Next::Open, control),
            Command::Save => self.save(None),
            Command::SaveAs => self.save_as_dialog(None),
            Command::Close => self.request(Next::Close, control),
            Command::Undo => {
                if let Some(caret) = self.document.undo() {
                    let text = self.document.text();
                    self.area.place_caret(text, caret);
                }
            }
            Command::Redo => {
                if let Some(caret) = self.document.redo() {
                    let text = self.document.text();
                    self.area.place_caret(text, caret);
                }
            }
            Command::Cut => self.edit_key('x', control),
            Command::Copy => self.edit_key('c', control),
            Command::Paste => control.request_paste(),
            Command::SelectAll => {
                let text = self.document.text();
                self.area.select_all(text);
            }
            Command::Find => self.find_dialog(),
            Command::FindNext => self.find_next(),
        }
    }

    /// Send Ctrl+`letter` to the text area, as a keyboard shortcut would.
    fn edit_key(&mut self, letter: char, control: &mut Control) {
        let event = Event::KeyPressed {
            key: Key::Character(letter),
            modifiers: Modifiers {
                control: true,
                ..Modifiers::default()
            },
        };
        self.text_event(&event, control);
    }

    fn shortcut(key: &Key, modifiers: Modifiers) -> Option<Command> {
        if matches!(key, Key::Function(3)) {
            return Some(Command::FindNext);
        }
        let Key::Character(c) = key else {
            return None;
        };
        if !modifiers.control || modifiers.alt {
            return None;
        }
        Some(match (c.to_ascii_lowercase(), modifiers.shift) {
            ('n', false) => Command::New,
            ('o', false) => Command::Open,
            ('s', false) => Command::Save,
            ('s', true) => Command::SaveAs,
            ('w', false) => Command::Close,
            ('z', false) => Command::Undo,
            ('z', true) | ('y', false) => Command::Redo,
            ('f', false) => Command::Find,
            ('g', false) => Command::FindNext,
            _ => return None,
        })
    }

    /// Give an event to the text area and apply what it asks for. Returns
    /// whether anything the screen shows may have changed.
    fn text_event(&mut self, event: &Event, control: &mut Control) -> bool {
        let caret_before = self.area.caret();
        match self.area.handle(self.document.text(), event) {
            TextAreaOutcome::Edit(edit) => {
                self.apply(edit, caret_before);
                true
            }
            TextAreaOutcome::Cut { text, edit } => {
                control.set_clipboard(&text);
                self.apply(edit, caret_before);
                true
            }
            TextAreaOutcome::Copy(text) => {
                control.set_clipboard(&text);
                false
            }
            TextAreaOutcome::PasteRequested => {
                control.request_paste();
                false
            }
            TextAreaOutcome::TooLong => {
                self.status = format!(
                    "The document is full: the editor holds up to {MAX_FILE_BYTES} bytes (1 MiB)"
                );
                true
            }
            TextAreaOutcome::Changed | TextAreaOutcome::FocusRequested => true,
            TextAreaOutcome::Ignored => false,
        }
    }

    /// Tell the desktop input method whether the document wants text input and
    /// where its caret is. A question or the file chooser on top owns the
    /// keys, so the document asks for none while one is open.
    fn sync_input_method(&mut self, control: &mut Control) {
        let covered = self.dialog.is_some() || self.chooser.is_some();
        let focused = self.area.focused;
        if covered {
            self.area.focused = false;
        }
        self.area.sync_input_method(self.document.text(), control);
        self.area.focused = focused;
    }

    fn apply(&mut self, edit: TextEdit, caret_before: usize) {
        if let Err(error) = self.document.apply(&edit, caret_before) {
            // The area's caret moved with its edit: put it back.
            self.status = format!("Edit refused: {error}");
            let text = self.document.text();
            self.area.place_caret(text, caret_before);
        }
    }

    fn handle(&mut self, event: &Event, control: &mut Control) -> bool {
        if let Some((dialog, _)) = &mut self.dialog {
            let outcome = dialog.handle(event);
            return match outcome {
                DialogOutcome::Chosen { index, text } => {
                    let (_, ask) = self.dialog.take().expect("dialog is open");
                    self.answer(ask, index, text, control);
                    true
                }
                DialogOutcome::Copy(text) => {
                    control.set_clipboard(&text);
                    true
                }
                DialogOutcome::PasteRequested => {
                    control.request_paste();
                    true
                }
                DialogOutcome::Changed => true,
                DialogOutcome::Ignored => false,
            };
        }
        if let Some(chooser) = &mut self.chooser {
            let outcome = chooser.handle(event, control.modifiers());
            return match outcome {
                ChooserOutcome::Chosen(path) => {
                    self.chooser = None;
                    self.start_open(path);
                    true
                }
                // The editor opens one file, so its chooser never allows several.
                // If one arrives anyway, close the chooser rather than guess.
                ChooserOutcome::Cancelled | ChooserOutcome::ChosenMany(_) => {
                    self.chooser = None;
                    true
                }
                ChooserOutcome::Copy(text) => {
                    control.set_clipboard(&text);
                    false
                }
                ChooserOutcome::PasteRequested => {
                    control.request_paste();
                    false
                }
                ChooserOutcome::Changed => true,
                ChooserOutcome::Ignored => false,
            };
        }
        match self.menu.handle(event, self.window) {
            MenuBarOutcome::Chosen { menu, item } => {
                if let Some(command) = MENUS[menu].get(item).and_then(|entry| entry.2) {
                    self.run(command, control);
                }
                return true;
            }
            MenuBarOutcome::Changed => return true,
            MenuBarOutcome::Ignored => {}
        }
        if let Event::KeyPressed { key, modifiers } = event {
            if let Some(command) = Self::shortcut(key, *modifiers) {
                self.run(command, control);
                return true;
            }
        }
        self.text_event(event, control)
    }

    fn paint_all(&mut self, surface: &RasterSurface) -> Result<(), RenderError> {
        let colors = palette();
        surface.clear(colors.surface)?;
        self.area.paint(surface, self.document.text())?;
        let status = Rect {
            x: 0,
            y: self.status_y(),
            width: self.window.0,
            height: STATUS_HEIGHT,
        };
        surface.fill_rect(status, colors.surface)?;
        let text_y =
            status.y + (STATUS_HEIGHT as i32 - measure("Ag", &self.font).height as i32) / 2;
        surface.draw_text(&self.status, 8, text_y, &self.font, colors.ink)?;
        let right = self.status_right();
        let extent = measure(&right, &self.font);
        let x = self.window.0 as i32 - 8 - extent.width as i32;
        surface.draw_text(&right, x, text_y, &self.font, colors.ink)?;
        self.menu.paint(surface)?;
        if let Some((dialog, _)) = &mut self.dialog {
            dialog.paint(surface)?;
        }
        if let Some(chooser) = &mut self.chooser {
            chooser.paint(surface)?;
        }
        self.menu.paint_menus(surface)
    }

    fn accessibility_tree(&self) -> accesskit::TreeUpdate {
        let mut nodes = self.menu.accessibility_nodes();
        nodes.extend(self.area.accessibility_nodes(self.document.text()));
        let status = format!("{}. {}", self.status, self.status_right());
        nodes.push((STATUS_ID, text_label(status)));
        let focus = if let Some((dialog, _)) = &self.dialog {
            nodes.extend(dialog.accessibility_nodes());
            Some(dialog.focus_node())
        } else if let Some(chooser) = &self.chooser {
            nodes.extend(chooser.accessibility_nodes());
            Some(chooser.focus_node())
        } else {
            self.menu.focus_node().or(Some(self.area.focus_node()))
        };
        window_tree(&self.window_title(), nodes, focus)
    }

    fn window_title(&self) -> String {
        let marker = if self.document.is_modified() { "*" } else { "" };
        format!("{marker}{} - Text Editor", self.document.title())
    }
}

fn menu_items(entries: &[Entry]) -> Vec<MenuItem> {
    entries
        .iter()
        .map(|(label, shortcut, _)| {
            if label.is_empty() {
                MenuItem::separator()
            } else {
                let item = MenuItem::new(label);
                if shortcut.is_empty() {
                    item
                } else {
                    item.shortcut(shortcut)
                }
            }
        })
        .collect()
}

impl App for TextEditorApp {
    fn event(&mut self, event: &Event, control: &mut Control) {
        // A pointer move that changes nothing, such as one over the same
        // caret position, does not repaint the window.
        let mut changed = true;
        match event {
            Event::CloseRequested => {
                // A question left open must not stop the window from closing.
                self.dialog = None;
                self.chooser = None;
                self.request(Next::Close, control);
            }
            Event::Resized { width, height } => {
                self.window = (*width, *height);
                self.layout();
            }
            // Applied even under a dialog: the bar's height changes the layout.
            Event::GlobalMenu(_) => {
                self.menu.handle(event, self.window);
                self.layout();
            }
            Event::Wake => self.finish_work(control),
            _ => changed = self.handle(event, control),
        }
        self.refresh_menus();
        self.sync_input_method(control);
        if changed {
            control.set_title(&self.window_title());
            control.request_redraw();
        }
    }

    fn paint(&mut self, surface: &RasterSurface) {
        if let Err(error) = self.paint_all(surface) {
            eprintln!("slopos-text-editor: paint failed: {error}");
        }
    }

    fn menu_bar(&self) -> Option<&MenuBar> {
        Some(&self.menu)
    }

    fn accessibility(&self) -> Option<accesskit::TreeUpdate> {
        Some(self.accessibility_tree())
    }
}

fn main() {
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = env_logger::try_init();
    }
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref() == Some(std::ffi::OsStr::new("--snapshot")) {
        // `--snapshot OUT [FILE]`: render one frame headless (for QA and docs).
        let out: Option<PathBuf> = args.next().map(Into::into);
        let file: Option<PathBuf> = args.next().map(Into::into);
        let Some(out) = out else {
            eprintln!("usage: slopos-text-editor --snapshot OUT [FILE]");
            std::process::exit(2);
        };
        let mut app = TextEditorApp::new(None);
        // Snapshot mode has no event loop to wait on, so the file is read here.
        // A named file that did not open leaves the editor on an untitled
        // document, and a snapshot of that would not show what was asked for.
        if let Some(file) = file.as_deref() {
            app.open_path(file);
            if app.document.path().is_none() {
                eprintln!(
                    "slopos-text-editor: snapshot failed: could not open {}",
                    file.display()
                );
                std::process::exit(1);
            }
        }
        let surface =
            RasterSurface::new(WIDTH, HEIGHT, Scale::new(1).expect("scale")).expect("surface");
        // Painting errors are reported, not logged and skipped: the PNG must
        // show the frame, or the command fails.
        if let Err(error) = app.paint_all(&surface) {
            eprintln!("slopos-text-editor: snapshot failed: {error}");
            std::process::exit(1);
        }
        if let Err(error) = surface.save_png(&out) {
            eprintln!("slopos-text-editor: snapshot failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    let path = first.map(PathBuf::from);
    let options = WindowOptions::new("Text Editor", "slopos-text-editor", WIDTH, HEIGHT);
    let app = TextEditorApp::new(path.as_deref());
    let slot = app.wake.clone();
    if let Err(error) = platform::run(options, app, move |proxy| {
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(proxy.clone());
        }
        proxy.wake();
    }) {
        eprintln!("slopos-text-editor: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slopos_ui::event::PointerButton;

    fn press(key: Key, modifiers: Modifiers) -> Event {
        Event::KeyPressed { key, modifiers }
    }

    fn ctrl() -> Modifiers {
        Modifiers {
            control: true,
            ..Modifiers::default()
        }
    }

    fn type_text(app: &mut TextEditorApp, control: &mut Control, text: &str) {
        for c in text.chars() {
            let key = if c == '\n' {
                Key::Enter
            } else {
                Key::Character(c)
            };
            app.event(&press(key, Modifiers::default()), control);
        }
    }

    fn temp_file(dir: &tempfile::TempDir, name: &str, text: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Apply the worker's result the way the event loop does, once it arrives.
    fn wait_for_work(app: &mut TextEditorApp, control: &mut Control) {
        let done = app
            .done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the worker finishes");
        app.handle_done(done, control);
    }

    fn ime(event: slopos_ui::input_method::InputMethodEvent) -> Event {
        Event::InputMethod(event)
    }

    #[test]
    fn the_document_asks_for_text_input_and_reports_its_caret() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        app.event(&Event::Wake, &mut control);
        assert_eq!(control.text_input_request(), Some(true));
        assert!(control.input_cursor_request().is_some());
    }

    #[test]
    fn composed_text_reaches_the_document_only_on_commit_and_undoes_as_one_edit() {
        use slopos_ui::input_method::InputMethodEvent::{Commit, Preedit};
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "ab");
        app.event(
            &ime(Preedit {
                text: "かな".into(),
                cursor: 3,
            }),
            &mut control,
        );
        assert_eq!(app.document.text(), "ab");
        assert_eq!(app.area.preedit(), Some(("かな", 3)));
        app.event(&ime(Commit("仮名".into())), &mut control);
        assert_eq!(app.document.text(), "ab仮名");
        assert_eq!(app.area.preedit(), None);
        // Undo goes through the document's own history, as for typed text
        // (which may merge with the typing before it).
        app.event(&press(Key::Character('z'), ctrl()), &mut control);
        assert!(!app.document.text().contains("仮名"));
    }

    #[test]
    fn a_question_on_top_withdraws_the_text_input_request() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        app.event(&Event::Wake, &mut control);
        assert_eq!(control.text_input_request(), Some(true));
        app.dialog = Some((
            Dialog::new(DIALOG_ID, "Question", "Really?", &["OK"]),
            Ask::Find,
        ));
        let mut control = Control::default();
        app.event(&Event::Wake, &mut control);
        assert_eq!(control.text_input_request(), Some(false));
        assert!(app.area.focused, "the document keeps its focus underneath");
    }

    #[test]
    fn typing_edits_the_document_and_tracks_the_modified_flag() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "hi\nthere");
        assert_eq!(app.document.text(), "hi\nthere");
        assert!(app.document.is_modified());
        assert_eq!(app.status_right(), "Ln 2, Col 6");
        assert_eq!(app.window_title(), "*Untitled - Text Editor");
    }

    #[test]
    fn undo_and_redo_shortcuts_restore_text() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "abc");
        app.event(&press(Key::Character('z'), ctrl()), &mut control);
        assert_eq!(app.document.text(), "");
        let redo = Modifiers {
            shift: true,
            ..ctrl()
        };
        app.event(&press(Key::Character('Z'), redo), &mut control);
        assert_eq!(app.document.text(), "abc");
        assert_eq!(app.area.caret(), 3);
    }

    #[test]
    fn save_writes_the_document_file_and_clears_modified() {
        // Only temporary folders are touched: names typed in the Save As
        // dialog resolve against $HOME, so that path is not exercised here.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "draft");
        app.document.save_as(path.clone()).unwrap();
        type_text(&mut app, &mut control, "!");
        app.event(&press(Key::Character('s'), ctrl()), &mut control);
        wait_for_work(&mut app, &mut control);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "draft!");
        assert!(!app.document.is_modified());
    }

    /// An editor with `shared.txt` open and "mine " typed at its start, after
    /// which another program has rewritten the file.
    fn edited_behind_its_back(dir: &tempfile::TempDir) -> (TextEditorApp, Control, PathBuf) {
        let path = temp_file(dir, "shared.txt", "one\n");
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        app.start_open(path.clone());
        wait_for_work(&mut app, &mut control);
        type_text(&mut app, &mut control, "mine ");
        // The same length, so only the contents tell them apart.
        std::fs::write(&path, "two\n").unwrap();
        (app, control, path)
    }

    #[test]
    fn saving_asks_before_overwriting_another_programs_change() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut control, path) = edited_behind_its_back(&dir);
        app.event(&press(Key::Character('s'), ctrl()), &mut control);
        wait_for_work(&mut app, &mut control);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        assert!(app.document.is_modified());
        assert_eq!(app.status, "Not saved");
        let (_, ask) = app.dialog.take().expect("the editor asks");
        assert!(matches!(
            &ask,
            Ask::Overwrite(asked, None, Overwrite::IfSame(_)) if *asked == path
        ));

        // Overwrite is the second button.
        app.answer(ask, 1, None, &mut control);
        wait_for_work(&mut app, &mut control);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine one\n");
        assert!(!app.document.is_modified());
    }

    #[test]
    fn save_as_under_the_same_name_asks_about_the_change_too() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut control, path) = edited_behind_its_back(&dir);
        app.save_as_name("shared.txt", None);
        wait_for_work(&mut app, &mut control);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        assert!(matches!(app.dialog, Some((_, Ask::Overwrite(..)))));
    }

    #[test]
    fn overwrite_asks_again_if_the_file_changed_while_it_was_asking() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut control, path) = edited_behind_its_back(&dir);
        app.event(&press(Key::Character('s'), ctrl()), &mut control);
        wait_for_work(&mut app, &mut control);
        let (_, ask) = app.dialog.take().expect("the editor asks");
        std::fs::write(&path, "a third version\n").unwrap();

        app.answer(ask, 1, None, &mut control);
        wait_for_work(&mut app, &mut control);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a third version\n");
        assert!(app.document.is_modified());

        let (_, again) = app.dialog.take().expect("it asks about the new one");
        app.answer(again, 1, None, &mut control);
        wait_for_work(&mut app, &mut control);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine one\n");
    }

    #[test]
    fn overwrite_does_not_follow_a_link_that_moved_while_it_was_asking() {
        let dir = tempfile::tempdir().unwrap();
        let first = temp_file(&dir, "a.txt", "one\n");
        let second = temp_file(&dir, "b.txt", "keep me\n");
        let link = dir.path().join("notes.txt");
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        app.start_open(link.clone());
        wait_for_work(&mut app, &mut control);
        type_text(&mut app, &mut control, "mine ");
        std::fs::write(&first, "two\n").unwrap();
        app.event(&press(Key::Character('s'), ctrl()), &mut control);
        wait_for_work(&mut app, &mut control);
        let (_, ask) = app.dialog.take().expect("the editor asks");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();

        app.answer(ask, 1, None, &mut control);
        wait_for_work(&mut app, &mut control);
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "keep me\n");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "two\n");
        assert!(app.dialog.is_some());
    }

    #[test]
    fn saving_again_without_an_outside_change_does_not_ask() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "own.txt", "one\n");
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        app.start_open(path.clone());
        wait_for_work(&mut app, &mut control);
        for typed in ["a", "b"] {
            type_text(&mut app, &mut control, typed);
            app.event(&press(Key::Character('s'), ctrl()), &mut control);
            wait_for_work(&mut app, &mut control);
            assert!(app.dialog.is_none());
            assert!(!app.document.is_modified());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "abone\n");
    }

    #[test]
    fn closing_with_unsaved_changes_asks_first() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "x");
        app.event(&Event::CloseRequested, &mut control);
        assert!(!control.quit_requested(), "the close waits for an answer");
        let (dialog, ask) = app.dialog.as_ref().expect("the unsaved dialog is open");
        assert_eq!(*ask, Ask::Unsaved(Next::Close));
        assert_eq!(dialog.buttons.len(), 3);

        // Discard closes the window.
        app.answer(Ask::Unsaved(Next::Close), 1, None, &mut control);
        assert!(control.quit_requested());
    }

    #[test]
    fn cancelling_the_unsaved_question_keeps_the_text() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "keep");
        app.answer(Ask::Unsaved(Next::New), 0, None, &mut control);
        assert_eq!(app.document.text(), "keep");
        assert!(!control.quit_requested());
    }

    #[test]
    fn discarding_then_new_empties_the_document() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "gone");
        app.request(Next::New, &mut control);
        assert!(app.dialog.is_some());
        app.answer(Ask::Unsaved(Next::New), 1, None, &mut control);
        assert_eq!(app.document.text(), "");
        assert!(!app.document.is_modified());
    }

    #[test]
    fn opening_a_large_file_is_refused_with_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.txt");
        std::fs::write(&big, vec![b'a'; MAX_FILE_BYTES as usize + 1]).unwrap();
        let mut app = TextEditorApp::new(Some(&big));
        let mut control = Control::default();
        wait_for_work(&mut app, &mut control);
        assert_eq!(app.document.text(), "");
        let (_, ask) = app.dialog.as_ref().expect("a message dialog");
        assert_eq!(*ask, Ask::Message);
        assert_eq!(app.status, "Could not open the file");
    }

    #[test]
    fn opening_a_file_loads_its_text_with_the_caret_at_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "hello.txt", "first\nsecond");
        let mut app = TextEditorApp::new(Some(&path));
        let mut control = Control::default();
        wait_for_work(&mut app, &mut control);
        assert_eq!(app.document.text(), "first\nsecond");
        assert_eq!(app.area.caret(), 0);
        assert!(!app.document.is_modified());
    }

    #[test]
    fn find_selects_the_next_match_and_reports_misses() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "cat dog cat");
        app.area.place_caret(app.document.text(), 0);
        app.find = "cat".into();
        app.find_next();
        assert_eq!(app.area.selection(), Some((0, 3)));
        app.find_next();
        assert_eq!(app.area.selection(), Some((8, 11)));
        app.find = "bird".into();
        app.find_next();
        assert!(app.status.contains("not found"));
    }

    #[test]
    fn menu_commands_respect_their_enabled_state() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        app.refresh_menus();
        let undo = &app.menu.menus[1].items[0];
        assert!(!undo.enabled, "nothing to undo yet");
        type_text(&mut app, &mut control, "a");
        app.refresh_menus();
        assert!(app.menu.menus[1].items[0].enabled);
    }

    #[test]
    fn select_all_then_cut_and_paste_use_the_clipboard() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "copy me");
        app.run(Command::SelectAll, &mut control);
        app.event(&press(Key::Character('x'), ctrl()), &mut control);
        assert_eq!(control.pending_clipboard(), Some("copy me"));
        assert_eq!(app.document.text(), "");
        app.event(&press(Key::Character('v'), ctrl()), &mut control);
        assert!(control.paste_requested());
        app.event(&Event::Paste("copy me".into()), &mut control);
        assert_eq!(app.document.text(), "copy me");
    }

    #[test]
    fn clicking_in_the_text_places_the_caret() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "one\ntwo");
        let rect = app.area.bounds;
        let y = rect.y + 6;
        let x = rect.x + 4;
        app.event(
            &Event::PointerPressed {
                x,
                y,
                button: PointerButton::Primary,
            },
            &mut control,
        );
        assert_eq!(app.area.caret(), 0);
    }

    #[test]
    fn accessibility_exposes_the_text_and_the_menus() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "spoken");
        let tree = app.accessibility().expect("a tree");
        let text = tree
            .nodes
            .iter()
            .find(|(id, _)| *id == accesskit::NodeId(TEXT_ID))
            .map(|(_, node)| node)
            .expect("text node");
        assert_eq!(text.role(), accesskit::Role::MultilineTextInput);
        assert_eq!(text.value(), Some("spoken"));
        let labels: Vec<_> = tree.nodes.iter().filter_map(|(_, n)| n.label()).collect();
        assert!(labels.contains(&"File"));
        assert!(labels.contains(&"Edit"));
    }

    #[test]
    fn the_window_is_painted_headless() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "hello");
        let surface = RasterSurface::new(WIDTH, HEIGHT, Scale::new(1).unwrap()).unwrap();
        app.paint(&surface);
        let bytes = surface.encode_png().unwrap();
        assert!(bytes.len() > 100);
    }

    #[test]
    fn saving_as_over_an_existing_file_asks_before_replacing() {
        let dir = tempfile::tempdir().unwrap();
        let existing = temp_file(&dir, "other.txt", "keep me");
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        // A new name resolves in the document's folder.
        app.document.save_as(dir.path().join("draft.txt")).unwrap();
        type_text(&mut app, &mut control, "new text");

        app.save_as_name("other.txt", None);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "keep me");
        let (_, ask) = app.dialog.take().expect("the replace question is open");
        assert_eq!(
            ask,
            Ask::Overwrite(existing.clone(), None, Overwrite::Always)
        );

        app.answer(ask, 0, None, &mut control);
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "keep me",
            "Cancel keeps the existing file"
        );
        assert!(app.document.is_modified(), "the unsaved text is kept");

        app.save_as_name("other.txt", None);
        let (_, ask) = app.dialog.take().expect("the question is asked again");
        app.answer(ask, 1, None, &mut control);
        wait_for_work(&mut app, &mut control);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "new text");
        assert_eq!(app.document.path(), Some(existing.as_path()));
        assert!(!app.document.is_modified());
    }

    #[test]
    fn undo_waits_while_a_file_operation_runs() {
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        type_text(&mut app, &mut control, "abc");
        app.busy = Some(Busy::Opening {
            path: PathBuf::from("later.txt"),
        });
        app.area.read_only = true;
        app.run(Command::Undo, &mut control);
        assert_eq!(app.document.text(), "abc", "the undo waits for the file");
        assert!(app.status.starts_with("Busy"));
    }

    #[test]
    fn a_finished_open_replaces_the_text_and_a_failed_one_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(&dir, "later.txt", "loaded");
        let mut app = TextEditorApp::new(None);
        let mut control = Control::default();
        app.busy = Some(Busy::Opening { path: path.clone() });
        app.area.read_only = true;
        app.handle_done(Done::Opened(Document::open(&path)), &mut control);
        assert_eq!(app.document.text(), "loaded");
        assert!(!app.area.read_only, "editing resumes");
        assert!(app.busy.is_none());

        let missing = dir.path().join("gone.txt");
        app.busy = Some(Busy::Opening {
            path: missing.clone(),
        });
        app.handle_done(Done::Opened(Document::open(&missing)), &mut control);
        assert_eq!(app.status, "Could not open the file");
        assert!(app.dialog.is_some(), "the message box is open");
    }

    #[test]
    fn a_failed_save_says_which_file_and_why() {
        let mut app = TextEditorApp::new(None);
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        app.save_failed(Path::new("/srv/note.txt"), &DocumentError::Io(denied));
        assert_eq!(app.status, "Could not save");
        assert!(app.dialog.is_some(), "the message box is open");
    }

    #[test]
    fn shortcuts_map_to_commands() {
        assert_eq!(
            TextEditorApp::shortcut(&Key::Character('s'), ctrl()),
            Some(Command::Save)
        );
        assert_eq!(
            TextEditorApp::shortcut(
                &Key::Character('S'),
                Modifiers {
                    shift: true,
                    ..ctrl()
                }
            ),
            Some(Command::SaveAs)
        );
        assert_eq!(
            TextEditorApp::shortcut(&Key::Function(3), Modifiers::default()),
            Some(Command::FindNext)
        );
        assert_eq!(
            TextEditorApp::shortcut(&Key::Character('s'), Modifiers::default()),
            None
        );
    }
}
