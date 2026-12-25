//! The text document: the buffer, undo and redo, the modified flag, loading,
//! atomic saving and search. Nothing here touches a window, so it is tested
//! directly.

use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use slopos_fileops::ops::{rename_exchange, rename_no_replace};
use slopos_ui::controls::text_area::{unit_count, TextEdit};

/// The largest file the editor opens or saves: 1 MiB. Every edit is checked
/// against it, so the text can never grow past what the editor can handle.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// The most text, in bytes, that undo and redo history may hold across all
/// of its steps. The oldest applied steps are dropped first, so memory stays
/// bounded however long the editing session runs. A single step can hold up
/// to two documents' worth of text, so the cap is kept above that.
pub const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub enum DocumentError {
    /// The text or file is larger than [`MAX_FILE_BYTES`].
    TooLarge {
        size: u64,
    },
    /// The file is not UTF-8 text, or contains NUL bytes.
    NotText,
    /// The path is neither a file nor a folder (a pipe or a device). It is
    /// refused without being opened, because opening a pipe can block.
    NotRegular,
    /// The edit's range does not lie on char boundaries of the text.
    Invalid,
    /// Another program changed the file since it was read or written here.
    ChangedOnDisk(Seen),
    Io(io::Error),
}

impl fmt::Display for DocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { size } => write!(
                f,
                "the file is {size} bytes; the editor opens files up to {MAX_FILE_BYTES} bytes (1 MiB)"
            ),
            Self::NotText => write!(
                f,
                "the file is not UTF-8 text, or it contains NUL bytes"
            ),
            Self::NotRegular => write!(f, "it is not a regular file"),
            Self::Invalid => write!(f, "the edit does not match the text"),
            Self::ChangedOnDisk(_) => write!(f, "another program changed it"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DocumentError {}

impl From<io::Error> for DocumentError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl DocumentError {
    /// Why the file could not be read or written, in words for a message box.
    pub fn reason(&self) -> String {
        match self {
            Self::Io(error) => match error.kind() {
                io::ErrorKind::PermissionDenied => "you do not have permission to use it".into(),
                io::ErrorKind::NotFound => "it does not exist".into(),
                io::ErrorKind::AlreadyExists => {
                    "a file with that name was created meanwhile, and it was left alone".into()
                }
                _ => error.to_string(),
            },
            other => other.to_string(),
        }
    }
}

/// What a file held when it was read or written: enough to tell whether it
/// still does. The contents are compared rather than the time stamp, which
/// can be as coarse as two seconds (FAT).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contents {
    len: u64,
    hash: u64,
}

impl Contents {
    fn of(bytes: &[u8]) -> Self {
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        Self {
            len: bytes.len() as u64,
            hash: hasher.finish(),
        }
    }
}

/// The file a save found in its way. The answer to the question about it holds
/// for this file and this version of it, not for whatever the name leads to by
/// the time the user answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    file: (u64, u64),
    len: u64,
    modified: (i64, i64),
}

impl Seen {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            file: identity(metadata),
            len: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }
}

/// What a save may do with a file that is already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overwrite {
    /// The name must be free.
    Never,
    /// Replace whatever is there: the user said so.
    Always,
    /// Replace the file only if it still holds this.
    IfUnchanged(Contents),
    /// Replace the file only if it is still the one the user was asked about.
    IfSame(Seen),
}

/// One applied edit, kept so it can be undone and redone. Undo puts `removed`
/// back where `inserted` now is.
#[derive(Debug, Clone)]
struct Record {
    start: usize,
    removed: String,
    inserted: String,
    caret_before: usize,
}

impl Record {
    fn bytes(&self) -> usize {
        self.removed.len() + self.inserted.len()
    }
}

#[derive(Debug, Clone)]
pub struct Document {
    path: Option<PathBuf>,
    text: String,
    history: Vec<Record>,
    /// How many records are applied; records past it are redo steps.
    applied: usize,
    /// The history position of the last load or save. `None` once that point
    /// can no longer be reached, so the document counts as modified.
    saved_at: Option<usize>,
    /// What the file held at the last load or save.
    on_disk: Option<Contents>,
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

impl Document {
    /// An empty, untitled document.
    pub fn new() -> Self {
        Self {
            path: None,
            text: String::new(),
            history: Vec::new(),
            applied: 0,
            saved_at: Some(0),
            on_disk: None,
        }
    }

    /// Read a UTF-8 text file. Larger files and binary files are refused.
    pub fn open(path: &Path) -> Result<Self, DocumentError> {
        let metadata = fs::metadata(path)?;
        // Pipes, sockets and devices are refused before they are opened: a
        // pipe with no writer would block the window.
        if !(metadata.is_file() || metadata.is_dir()) {
            return Err(DocumentError::NotRegular);
        }
        let size = metadata.len();
        if size > MAX_FILE_BYTES {
            return Err(DocumentError::TooLarge { size });
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(DocumentError::TooLarge {
                size: bytes.len() as u64,
            });
        }
        if bytes.contains(&0) {
            return Err(DocumentError::NotText);
        }
        let text = String::from_utf8(bytes).map_err(|_| DocumentError::NotText)?;
        let on_disk = Some(Contents::of(text.as_bytes()));
        Ok(Self {
            path: Some(path.to_owned()),
            text,
            history: Vec::new(),
            applied: 0,
            saved_at: Some(0),
            on_disk,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The file name, or "Untitled".
    pub fn title(&self) -> String {
        self.path.as_deref().and_then(Path::file_name).map_or_else(
            || "Untitled".into(),
            |name| name.to_string_lossy().into_owned(),
        )
    }

    /// True when the text differs from the last loaded or saved state.
    pub fn is_modified(&self) -> bool {
        self.saved_at != Some(self.applied)
    }

    pub fn can_undo(&self) -> bool {
        self.applied > 0
    }

    pub fn can_redo(&self) -> bool {
        self.applied < self.history.len()
    }

    /// Apply an edit from the text area. `caret_before` is where the caret
    /// was before the edit, and undo puts it back there. Returns the caret
    /// after the edit.
    ///
    /// Consecutive typing (single insertions with no newline, each starting
    /// where the last one ended) is merged into one undo step.
    pub fn apply(&mut self, edit: &TextEdit, caret_before: usize) -> Result<usize, DocumentError> {
        if edit.start > edit.end
            || edit.end > self.text.len()
            || !self.text.is_char_boundary(edit.start)
            || !self.text.is_char_boundary(edit.end)
        {
            return Err(DocumentError::Invalid);
        }
        let size = self.text.len() - (edit.end - edit.start) + edit.inserted.len();
        if size as u64 > MAX_FILE_BYTES {
            return Err(DocumentError::TooLarge { size: size as u64 });
        }

        // Replacing text with the same text changes nothing: the history and
        // the modified flag stay as they were.
        if self.text[edit.start..edit.end] == *edit.inserted {
            return Ok(edit.caret_after());
        }

        // Redo steps are discarded by a new edit, and so is the save point
        // if it was among them.
        self.history.truncate(self.applied);
        if self.saved_at.is_some_and(|saved| saved > self.applied) {
            self.saved_at = None;
        }

        let removed = self.text[edit.start..edit.end].to_owned();
        self.text
            .replace_range(edit.start..edit.end, &edit.inserted);
        let caret_after = edit.caret_after();

        let typing =
            removed.is_empty() && !edit.inserted.is_empty() && !edit.inserted.contains('\n');
        let merged = match self.history.last_mut() {
            Some(last)
                if typing
                    && last.removed.is_empty()
                    && !last.inserted.is_empty()
                    && !last.inserted.contains('\n')
                    && last.start + last.inserted.len() == edit.start =>
            {
                last.inserted.push_str(&edit.inserted);
                true
            }
            _ => false,
        };
        if merged {
            // The merged step no longer matches the save point.
            if self.saved_at == Some(self.applied) {
                self.saved_at = None;
            }
        } else {
            self.history.push(Record {
                start: edit.start,
                removed,
                inserted: edit.inserted.clone(),
                caret_before,
            });
            self.applied += 1;
        }
        self.trim_history();
        Ok(caret_after)
    }

    /// Keep the history within [`MAX_HISTORY_BYTES`]. The oldest applied step
    /// goes first; when none is left to drop, the newest redo step goes. The
    /// save point is forgotten once its step is gone, so the document then
    /// counts as modified rather than matching a state it can no longer reach.
    fn trim_history(&mut self) {
        let mut bytes: usize = self.history.iter().map(Record::bytes).sum();
        while bytes > MAX_HISTORY_BYTES {
            if self.applied > 1 {
                bytes -= self.history[0].bytes();
                self.history.remove(0);
                self.applied -= 1;
                self.saved_at = self.saved_at.and_then(|saved| saved.checked_sub(1));
            } else if self.history.len() > self.applied {
                let dropped = self.history.pop().expect("a redo step is present");
                bytes -= dropped.bytes();
                if self
                    .saved_at
                    .is_some_and(|saved| saved > self.history.len())
                {
                    self.saved_at = None;
                }
            } else {
                break;
            }
        }
    }

    /// Undo the last step. Returns the caret position to restore.
    pub fn undo(&mut self) -> Option<usize> {
        if !self.can_undo() {
            return None;
        }
        self.applied -= 1;
        let record = &self.history[self.applied];
        let end = record.start + record.inserted.len();
        self.text.replace_range(record.start..end, &record.removed);
        Some(record.caret_before)
    }

    /// Redo the step undone last. Returns the caret position after it.
    pub fn redo(&mut self) -> Option<usize> {
        if !self.can_redo() {
            return None;
        }
        let record = &self.history[self.applied];
        let end = record.start + record.removed.len();
        self.text.replace_range(record.start..end, &record.inserted);
        self.applied += 1;
        Some(record.start + record.inserted.len())
    }

    /// Save to the document's file. Fails with `Io` (kind `InvalidInput`) if
    /// the document has no file yet; use [`Self::save_as`] then.
    // The app saves on a worker through `write_file` and `commit_save`. These
    // run the same write in tests, so they exist only for them.
    #[cfg(test)]
    pub fn save(&mut self) -> Result<(), DocumentError> {
        let path = match self.path.clone() {
            Some(path) => path,
            None => return Err(io::Error::from(io::ErrorKind::InvalidInput).into()),
        };
        write_atomic(&path, self.text.as_bytes(), self.own_file())?;
        self.commit_save(path);
        Ok(())
    }

    /// Save to `path` and make it the document's file, replacing whatever is
    /// there. The caller must have asked the user about that replacement.
    // The app saves on a worker through `write_file` and `commit_save`. These
    // run the same write in tests, so they exist only for them.
    #[cfg(test)]
    pub fn save_as(&mut self, path: PathBuf) -> Result<(), DocumentError> {
        write_atomic(&path, self.text.as_bytes(), Overwrite::Always)?;
        self.commit_save(path);
        Ok(())
    }

    /// Save to `path` only if nothing is there. A file that exists when the
    /// save commits is never replaced: the save fails with `AlreadyExists`
    /// and the document keeps its file and its text.
    // The app saves on a worker through `write_file` and `commit_save`. These
    // run the same write in tests, so they exist only for them.
    #[cfg(test)]
    pub fn save_as_new(&mut self, path: PathBuf) -> Result<(), DocumentError> {
        write_atomic(&path, self.text.as_bytes(), Overwrite::Never)?;
        self.commit_save(path);
        Ok(())
    }

    /// How a plain save may treat the document's own file: replace it only if
    /// no other program has changed it.
    pub fn own_file(&self) -> Overwrite {
        self.on_disk
            .map_or(Overwrite::Always, Overwrite::IfUnchanged)
    }

    /// A copy of the text as bytes, for writing on a worker thread. The
    /// caller keeps the document unchanged until [`Self::commit_save`].
    pub fn text_bytes(&self) -> Vec<u8> {
        self.text.as_bytes().to_vec()
    }

    /// Record that the text was saved to `path`, which is now the document's
    /// file. Used when a background save of [`Self::text_bytes`] completes.
    /// The text must not have changed since the snapshot was taken.
    pub fn commit_save(&mut self, path: PathBuf) {
        self.path = Some(path);
        self.saved_at = Some(self.applied);
        self.on_disk = Some(Contents::of(self.text.as_bytes()));
    }

    /// The 1-based line and column of byte `caret`. The column counts the
    /// characters the caret steps over (grapheme clusters), so an accented
    /// letter written with a combining mark is one column.
    pub fn line_col(&self, caret: usize) -> (usize, usize) {
        let before = &self.text[..caret.min(self.text.len())];
        let line = before.matches('\n').count() + 1;
        let start = before.rfind('\n').map_or(0, |newline| newline + 1);
        (line, unit_count(&before[start..]) + 1)
    }
}

/// The byte range of the next match of `needle` at or after `from`, wrapping
/// to the start of the text. Matching is case-sensitive.
pub fn find(text: &str, needle: &str, from: usize) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    let from = from.min(text.len());
    let from = (from..=text.len()).find(|&index| text.is_char_boundary(index))?;
    let at = text[from..]
        .find(needle)
        .map(|index| from + index)
        .or_else(|| text.find(needle))?;
    Some((at, at + needle.len()))
}

/// Write `bytes` to a new temporary file in the same folder, then publish it
/// at `path`. The file is either the old one or the complete new one, never a
/// partial write.
///
/// `overwrite` says what may happen to a file already there. With
/// [`Overwrite::Never`] the temporary file is renamed without replacing
/// anything, which fails if something is there. With
/// [`Overwrite::IfUnchanged`] or [`Overwrite::IfSame`] a file another program
/// changed is left alone, also if it changed while this save was running (see
/// [`replace_expected`]); one that was deleted is written again.
///
/// A symbolic link at `path` is followed: its target is replaced and the link
/// is kept. The temporary file is created owner-only, so its contents are not
/// readable by others while they are written; it takes the target's mode (or
/// 0644 for a new file) before it is published. Permissions of an existing
/// file are kept.
fn write_atomic(path: &Path, bytes: &[u8], overwrite: Overwrite) -> Result<(), DocumentError> {
    let target = resolve_save_target(path)?;
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let folder = match target.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    let (temp, file) = create_staging_file(folder, name)?;
    let staging = identity(&file.metadata()?);
    let result = (|| -> Result<(), DocumentError> {
        let mut file = file;
        file.write_all(bytes)?;
        file.sync_all()?;
        let mode = match fs::metadata(&target) {
            Ok(metadata) => Some(metadata.permissions()),
            Err(_) => new_file_permissions(),
        };
        if let Some(mode) = mode {
            file.set_permissions(mode)?;
        }
        drop(file);
        let replace = match overwrite {
            Overwrite::Never => false,
            Overwrite::Always => true,
            expected => match holds(&target, expected) {
                Ok(true) => true,
                Ok(false) => return Err(changed(&target)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            },
        };
        let replaced = if overwrite == Overwrite::Always {
            fs::rename(&temp, &target)?;
            true
        } else {
            replace && replace_expected(&temp, &target, overwrite)?
        };
        if !replaced {
            settle_new(rename_no_replace(&temp, &target), &target, staging)?;
        }
        // Make the rename itself durable. Best effort: not every filesystem
        // allows syncing a folder.
        if let Ok(dir) = fs::File::open(folder) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    // Remove the staging name only while it is still this save's own file:
    // after a swap that could not be undone it holds somebody else's data.
    if fs::symlink_metadata(&temp).is_ok_and(|found| identity(&found) == staging) {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Which file this is, however it is named.
fn identity(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// Put `temp` in the place of `target`, which has to be what `expected` says.
/// The two names are swapped, and what was displaced is looked at: if another
/// program got in after the check, its file is swapped back. A filesystem that
/// cannot swap names is left with the check made just before. Returns false,
/// leaving `temp`, if there is no longer a target to replace.
fn replace_expected(
    temp: &Path,
    target: &Path,
    expected: Overwrite,
) -> Result<bool, DocumentError> {
    match rename_exchange(temp, target) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
            ) =>
        {
            fs::rename(temp, target)?;
            return Ok(true);
        }
        // Deleted since the check.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    let displaced = holds(temp, expected);
    if matches!(displaced, Ok(true)) {
        let _ = fs::remove_file(temp);
        return Ok(true);
    }
    rename_exchange(temp, target)?;
    match displaced {
        Err(error) => Err(error.into()),
        Ok(_) => Err(changed(target)),
    }
}

/// Whether the file at `path` is one that `expected` allows replacing.
fn holds(path: &Path, expected: Overwrite) -> io::Result<bool> {
    match expected {
        Overwrite::Never => Ok(false),
        Overwrite::Always => Ok(true),
        Overwrite::IfUnchanged(contents) => still_holds(path, contents),
        Overwrite::IfSame(seen) => Ok(Seen::of(&fs::symlink_metadata(path)?) == seen),
    }
}

/// The refusal to replace `target`, saying which file was found there.
fn changed(target: &Path) -> DocumentError {
    match fs::symlink_metadata(target) {
        Ok(metadata) => DocumentError::ChangedOnDisk(Seen::of(&metadata)),
        Err(error) => error.into(),
    }
}

/// The outcome of publishing a new name.
/// Where a filesystem cannot rename without replacing, the name is linked and
/// the staging name removed; a failure to remove it leaves the save in place.
fn settle_new(result: io::Result<()>, target: &Path, staging: (u64, u64)) -> io::Result<()> {
    let published = || fs::symlink_metadata(target).is_ok_and(|found| identity(&found) == staging);
    match result {
        Err(_) if published() => Ok(()),
        other => other,
    }
}

/// Open `path` if it is a regular file, without ever waiting for a pipe.
fn open_regular(path: &Path) -> io::Result<Option<fs::File>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    Ok(file.metadata()?.is_file().then_some(file))
}

/// Whether the file at `path` still holds `expected`.
fn still_holds(path: &Path, expected: Contents) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    // Only a regular file of the same size can match; a pipe is never opened.
    if !metadata.is_file() || metadata.len() != expected.len {
        return Ok(false);
    }
    let Some(file) = open_regular(path)? else {
        return Ok(false);
    };
    let mut bytes = Vec::new();
    file.take(expected.len + 1).read_to_end(&mut bytes)?;
    Ok(Contents::of(&bytes) == expected)
}

/// Write `bytes` to `path` as a save does: atomically, and replacing an
/// existing file only as `overwrite` allows. Safe to call on a worker thread.
pub fn write_file(path: &Path, bytes: &[u8], overwrite: Overwrite) -> Result<(), DocumentError> {
    write_atomic(path, bytes, overwrite)
}

/// Where a save should write: the file a symbolic link at `path` points to, or
/// `path` itself. A dangling link is an error, not a new file.
fn resolve_save_target(path: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => fs::canonicalize(path),
        _ => Ok(path.to_owned()),
    }
}

/// Create a new, empty temporary file in `folder` for a save of `name`. The
/// name is made unique, and an existing file is never opened or removed.
fn create_staging_file(folder: &Path, name: &std::ffi::OsStr) -> io::Result<(PathBuf, fs::File)> {
    for attempt in 0..100u32 {
        let temp = folder.join(format!(
            ".{}.{}.{attempt}.tmp",
            name.to_string_lossy(),
            std::process::id()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

/// The mode for a file that does not exist yet.
#[cfg(unix)]
fn new_file_permissions() -> Option<fs::Permissions> {
    use std::os::unix::fs::PermissionsExt;
    Some(fs::Permissions::from_mode(0o644))
}

#[cfg(not(unix))]
fn new_file_permissions() -> Option<fs::Permissions> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insertion(at: usize, inserted: &str) -> TextEdit {
        TextEdit {
            start: at,
            end: at,
            inserted: inserted.into(),
        }
    }

    fn typed(document: &mut Document, at: usize, s: &str) -> usize {
        document.apply(&insertion(at, s), at).expect("edit applies")
    }

    #[test]
    fn apply_then_undo_and_redo_restore_the_text_and_caret() {
        let mut document = Document::new();
        typed(&mut document, 0, "hello");
        let caret = document
            .apply(
                &TextEdit {
                    start: 1,
                    end: 4,
                    inserted: String::new(),
                },
                5,
            )
            .unwrap();
        assert_eq!((document.text(), caret), ("ho", 1));
        assert_eq!(document.undo(), Some(5));
        assert_eq!(document.text(), "hello");
        assert_eq!(document.redo(), Some(1));
        assert_eq!(document.text(), "ho");
    }

    #[test]
    fn consecutive_typing_is_one_undo_step_but_a_newline_breaks_it() {
        let mut document = Document::new();
        typed(&mut document, 0, "a");
        typed(&mut document, 1, "b");
        typed(&mut document, 2, "c");
        assert_eq!(document.text(), "abc");
        assert_eq!(document.undo(), Some(0));
        assert_eq!(document.text(), "");
        assert!(!document.can_undo());

        let mut document = Document::new();
        typed(&mut document, 0, "a");
        typed(&mut document, 1, "\n");
        typed(&mut document, 2, "b");
        assert_eq!(document.undo(), Some(2));
        assert_eq!(document.text(), "a\n");
        assert_eq!(document.undo(), Some(1));
        assert_eq!(document.text(), "a");
    }

    #[test]
    fn a_new_edit_discards_the_redo_steps() {
        let mut document = Document::new();
        typed(&mut document, 0, "one");
        typed(&mut document, 3, "\ntwo");
        document.undo();
        assert!(document.can_redo());
        typed(&mut document, 3, "!");
        assert!(!document.can_redo());
        assert_eq!(document.text(), "one!");
    }

    #[test]
    fn modified_tracks_the_save_point_through_undo_and_redo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        let mut document = Document::new();
        typed(&mut document, 0, "x\n");
        document.save_as(path).unwrap();
        assert!(!document.is_modified());

        typed(&mut document, 2, "y");
        assert!(document.is_modified());
        document.undo();
        assert!(
            !document.is_modified(),
            "undo back to the saved text is clean"
        );
        document.redo();
        assert!(document.is_modified());
    }

    #[test]
    fn typing_after_a_save_is_a_change_even_when_it_merges_into_an_undo_step() {
        let dir = tempfile::tempdir().unwrap();
        let mut document = Document::new();
        typed(&mut document, 0, "a");
        document.save_as(dir.path().join("m.txt")).unwrap();
        typed(&mut document, 1, "b");
        assert!(document.is_modified());
        document.undo();
        assert!(
            document.is_modified(),
            "the saved state is no longer reachable by undo"
        );
    }

    #[test]
    fn undoing_back_to_the_saved_state_is_not_modified() {
        let dir = tempfile::tempdir().unwrap();
        let mut document = Document::new();
        typed(&mut document, 0, "x");
        document.save_as(dir.path().join("a.txt")).unwrap();
        document
            .apply(
                &TextEdit {
                    start: 1,
                    end: 1,
                    inserted: "\n".into(),
                },
                1,
            )
            .unwrap();
        assert!(document.is_modified());
        document.undo();
        assert!(!document.is_modified());
    }

    #[test]
    fn saving_clears_the_modified_flag_and_writes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.txt");
        fs::write(&path, "old").unwrap();
        let mut document = Document::open(&path).unwrap();
        typed(&mut document, 3, " new");
        assert!(document.is_modified());
        document.save().unwrap();
        assert!(!document.is_modified());
        assert_eq!(fs::read_to_string(&path).unwrap(), "old new");
        // The atomic write leaves no temporary file behind.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("doc.txt")]);
    }

    #[test]
    fn a_failed_save_keeps_the_old_file_and_the_modified_flag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keep.txt");
        fs::write(&path, "original").unwrap();
        let mut document = Document::open(&path).unwrap();
        typed(&mut document, 8, "!");
        let missing = dir.path().join("no-such-folder").join("out.txt");
        assert!(document.save_as(missing).is_err());
        assert!(document.is_modified());
        assert!(document.path().is_some_and(|p| p == path));
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    }

    #[test]
    fn save_without_a_file_asks_for_save_as() {
        let mut document = Document::new();
        assert!(matches!(document.save(), Err(DocumentError::Io(_))));
    }

    #[test]
    fn open_refuses_files_over_the_limit_and_binary_files() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.txt");
        fs::write(&big, vec![b'a'; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(matches!(
            Document::open(&big),
            Err(DocumentError::TooLarge { size }) if size == MAX_FILE_BYTES + 1
        ));

        let limit = dir.path().join("limit.txt");
        fs::write(&limit, vec![b'a'; MAX_FILE_BYTES as usize]).unwrap();
        assert!(Document::open(&limit).is_ok(), "exactly the limit opens");

        let binary = dir.path().join("bin.dat");
        fs::write(&binary, b"ab\0cd").unwrap();
        assert!(matches!(
            Document::open(&binary),
            Err(DocumentError::NotText)
        ));

        let latin1 = dir.path().join("latin1.txt");
        fs::write(&latin1, [0xe9, b'a']).unwrap();
        assert!(matches!(
            Document::open(&latin1),
            Err(DocumentError::NotText)
        ));
    }

    #[test]
    fn edits_that_would_pass_the_limit_are_refused_and_change_nothing() {
        let mut document = Document::new();
        let filler = "a".repeat(MAX_FILE_BYTES as usize);
        typed(&mut document, 0, &filler);
        let result = document.apply(&insertion(0, "b"), 0);
        assert!(matches!(result, Err(DocumentError::TooLarge { .. })));
        assert_eq!(document.text().len(), MAX_FILE_BYTES as usize);
    }

    #[test]
    fn edits_off_char_boundaries_are_refused() {
        let mut document = Document::new();
        typed(&mut document, 0, "é");
        let result = document.apply(
            &TextEdit {
                start: 1,
                end: 1,
                inserted: "x".into(),
            },
            0,
        );
        assert!(matches!(result, Err(DocumentError::Invalid)));
    }

    #[test]
    fn undo_and_redo_handle_multi_byte_text() {
        let mut document = Document::new();
        typed(&mut document, 0, "€");
        typed(&mut document, 3, "é\n");
        assert_eq!(document.undo(), Some(3));
        assert_eq!(document.text(), "€");
        assert_eq!(document.redo(), Some(6));
        assert_eq!(document.text(), "€é\n");
    }

    #[test]
    fn line_and_column_count_from_one_and_chars() {
        let mut document = Document::new();
        typed(&mut document, 0, "ab\nécd");
        assert_eq!(document.line_col(0), (1, 1));
        assert_eq!(document.line_col(2), (1, 3));
        assert_eq!(document.line_col(3), (2, 1));
        // "é" is two bytes but one column.
        assert_eq!(document.line_col(6), (2, 3));
        assert_eq!(document.line_col(999), (2, 4));
    }

    #[test]
    fn find_wraps_and_handles_empty_needles() {
        let text = "one two one";
        assert_eq!(find(text, "one", 0), Some((0, 3)));
        assert_eq!(find(text, "one", 1), Some((8, 11)));
        assert_eq!(find(text, "one", 9), Some((0, 3)), "wraps to the start");
        assert_eq!(find(text, "three", 0), None);
        assert_eq!(find(text, "", 0), None);
        assert_eq!(
            find("aé", "é", 2),
            Some((1, 3)),
            "a start inside a char moves forward"
        );
    }

    #[test]
    fn title_uses_the_file_name_or_untitled() {
        assert_eq!(Document::new().title(), "Untitled");
        let dir = tempfile::tempdir().unwrap();
        let mut document = Document::new();
        document.save_as(dir.path().join("notes.md")).unwrap();
        assert_eq!(document.title(), "notes.md");
    }

    #[test]
    fn the_column_counts_the_characters_the_caret_steps_over() {
        let mut document = Document::new();
        typed(&mut document, 0, "e\u{301}x");
        assert_eq!(
            document.line_col(3),
            (1, 2),
            "the accented letter is one column"
        );
        assert_eq!(document.line_col(4), (1, 3));
    }

    #[test]
    fn missing_files_and_folders_are_reported_in_words() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.txt");
        let error = Document::open(&missing).expect_err("a missing file does not open");
        assert_eq!(error.reason(), "it does not exist");

        let error = Document::open(dir.path()).expect_err("a folder is not text");
        assert!(matches!(error, DocumentError::Io(_)));
    }

    /// Needs a user that is not root. Root ignores permission bits, so the
    /// denial cannot happen; the test then fails instead of passing vacuously.
    #[cfg(unix)]
    #[test]
    fn permission_denied_is_reported_for_a_read_only_folder_and_an_unreadable_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("locked");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("note.txt");
        fs::write(&path, "original").unwrap();
        let mut document = Document::open(&path).unwrap();
        typed(&mut document, 8, "!");

        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
        let privileged = fs::File::create(folder.join("probe")).is_ok();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !privileged,
            "run the tests as a non-root user: root ignores permission bits"
        );

        // The atomic save writes a temporary file into the folder first.
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
        let result = document.save();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        let error = result.expect_err("saving into a read-only folder fails");
        assert!(matches!(
            &error,
            DocumentError::Io(e) if e.kind() == io::ErrorKind::PermissionDenied
        ));
        assert_eq!(error.reason(), "you do not have permission to use it");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert!(document.is_modified(), "the unsaved text is kept");

        let secret = dir.path().join("secret.txt");
        fs::write(&secret, "hidden").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
        let error = Document::open(&secret).expect_err("an unreadable file does not open");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            &error,
            DocumentError::Io(e) if e.kind() == io::ErrorKind::PermissionDenied
        ));
    }

    #[test]
    fn replacing_text_with_the_same_text_is_not_an_edit() {
        let dir = tempfile::tempdir().unwrap();
        let mut document = Document::new();
        typed(&mut document, 0, "a");
        document.save_as(dir.path().join("same.txt")).unwrap();
        let steps_before = document.history.len();
        let caret = document
            .apply(
                &TextEdit {
                    start: 0,
                    end: 1,
                    inserted: "a".into(),
                },
                1,
            )
            .unwrap();
        assert_eq!(caret, 1);
        assert!(!document.is_modified(), "the same text is still saved");
        assert_eq!(
            document.history.len(),
            steps_before,
            "no undo step is recorded"
        );
    }

    #[test]
    fn undo_history_is_bounded_and_drops_the_oldest_steps_first() {
        let mut document = Document::new();
        let big_a = "a".repeat(MAX_FILE_BYTES as usize);
        let big_b = "b".repeat(MAX_FILE_BYTES as usize);
        typed(&mut document, 0, &big_a);
        for step in 0..12 {
            let (old, new) = if step % 2 == 0 {
                (&big_a, &big_b)
            } else {
                (&big_b, &big_a)
            };
            document
                .apply(
                    &TextEdit {
                        start: 0,
                        end: old.len(),
                        inserted: new.clone(),
                    },
                    0,
                )
                .unwrap();
        }
        let bytes: usize = document.history.iter().map(Record::bytes).sum();
        assert!(
            bytes <= MAX_HISTORY_BYTES,
            "history holds {bytes} bytes, over the cap"
        );
        assert!(document.can_undo(), "the newest step can still be undone");
        assert_eq!(document.text(), big_a, "the text itself is unaffected");
    }

    #[test]
    fn save_as_new_never_replaces_a_file_that_appeared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.txt");
        let mut document = Document::new();
        typed(&mut document, 0, "mine");
        // Another writer creates the file after the editor checked the name.
        fs::write(&path, "theirs").unwrap();
        let error = document
            .save_as_new(path.clone())
            .expect_err("the existing file is not replaced");
        assert!(matches!(
            &error,
            DocumentError::Io(e) if e.kind() == io::ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "theirs");
        assert!(document.is_modified());
        assert!(document.path().is_none());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            leftovers,
            vec![std::ffi::OsString::from("late.txt")],
            "the staging file is removed"
        );
    }

    #[test]
    fn a_change_that_lands_after_the_check_is_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        let temp = dir.path().join(".note.tmp");
        // The check passed on "old"; another program wrote before the rename.
        fs::write(&target, "theirs").unwrap();
        fs::write(&temp, "mine").unwrap();
        let expected = Overwrite::IfUnchanged(Contents::of(b"old"));
        let error = replace_expected(&temp, &target, expected).expect_err("their change stays");
        assert!(matches!(error, DocumentError::ChangedOnDisk { .. }));
        assert_eq!(fs::read_to_string(&target).unwrap(), "theirs");
        assert_eq!(fs::read_to_string(&temp).unwrap(), "mine");
    }

    #[test]
    fn a_target_deleted_before_the_swap_is_left_to_the_new_name_path() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        let temp = dir.path().join(".note.tmp");
        fs::write(&temp, "mine").unwrap();
        let expected = Overwrite::IfUnchanged(Contents::of(b"old"));
        assert!(!replace_expected(&temp, &target, expected).unwrap());
        // There is one place that publishes a new name, and it judges a
        // failure by what is under the name. Replacing must not do it too.
        assert!(!target.exists());
        assert!(temp.exists());
    }

    #[test]
    fn a_pipe_is_not_waited_for() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path for the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(open_regular(&pipe).map(|file| file.is_some())));
        let opened = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the open returns");
        assert!(!opened.unwrap());
    }

    #[test]
    fn a_staging_name_left_behind_is_not_a_failed_save() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join(".new.tmp");
        let target = dir.path().join("new.txt");
        fs::write(&temp, "mine").unwrap();
        let staging = identity(&fs::metadata(&temp).unwrap());
        // The fallback linked the name, then could not remove the staging one.
        fs::hard_link(&temp, &target).unwrap();
        let failed = io::Error::from(io::ErrorKind::PermissionDenied);
        assert!(settle_new(Err(failed), &target, staging).is_ok());
        // Somebody else's file under the name is still a failure.
        fs::remove_file(&target).unwrap();
        fs::write(&target, "theirs").unwrap();
        let taken = io::Error::from(io::ErrorKind::AlreadyExists);
        assert!(settle_new(Err(taken), &target, staging).is_err());
    }

    #[test]
    fn save_as_new_writes_a_name_that_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.txt");
        let mut document = Document::new();
        typed(&mut document, 0, "hello");
        document.save_as_new(path.clone()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
        assert!(!document.is_modified());
    }

    #[test]
    fn a_file_deleted_since_it_was_opened_is_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone.txt");
        fs::write(&path, "one").unwrap();
        let mut document = Document::open(&path).unwrap();
        typed(&mut document, 3, " two");
        fs::remove_file(&path).unwrap();
        document.save().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "one two");
    }

    #[cfg(unix)]
    #[test]
    fn saving_through_a_symlink_writes_the_target_and_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("actual.txt");
        let link = dir.path().join("notes.txt");
        fs::write(&actual, "old").unwrap();
        std::os::unix::fs::symlink(&actual, &link).unwrap();

        let mut document = Document::open(&link).unwrap();
        typed(&mut document, 3, " new");
        document.save().unwrap();

        assert_eq!(fs::read_to_string(&actual).unwrap(), "old new");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link itself is kept"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_is_created_with_the_usual_mode_not_the_staging_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mode.txt");
        let mut document = Document::new();
        typed(&mut document, 0, "x");
        document.save_as(path.clone()).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }
}
