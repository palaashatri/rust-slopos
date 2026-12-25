//! Transactional file operations: rename, new folder, copy, move and
//! permanent delete.
//!
//! Safety rules (docs/p1-x11-release.md, "Native-app implementation rules"):
//! - Copies are written under a private `.slopos-partial-*` name in the
//!   destination folder and committed with an atomic no-replace rename
//!   (`renameat2(RENAME_NOREPLACE)`). Cancelling or failing removes only that
//!   partial item; an existing target is never touched by a rollback.
//! - Replacing moves the old target aside first and removes it only after the
//!   new item is in place; if the swap fails the old target is put back.
//! - A cross-device move copies, commits, and only then removes the source.
//! - A copy keeps permissions, times, `user.*` attributes, ACLs and, where
//!   the user may set them, owner and group. It never keeps setuid, setgid or
//!   `security.*` (file capabilities).
//! - Symbolic links are copied as links and never followed; sockets, FIFOs
//!   and devices are refused.
//! - Copying or moving a folder into itself is refused.

use std::ffi::CString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{
    lchown, symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// How to resolve a name that already exists in the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    /// Stop with [`OpError::Exists`] so the UI can ask.
    Ask,
    Replace,
    KeepBoth,
    Skip,
}

#[derive(Debug, thiserror::Error)]
pub enum OpError {
    #[error("cancelled")]
    Cancelled,
    #[error("“{}” already exists", .0.display())]
    Exists(PathBuf),
    #[error("replacing “{}” would delete the item being moved or copied", .0.display())]
    ReplacesParent(PathBuf),
    #[error("can't use the name “{0}”: {1}")]
    InvalidName(String, &'static str),
    #[error("can't put “{}” inside itself", .0.display())]
    IntoItself(PathBuf),
    #[error("“{}” is a special file and can't be copied", .0.display())]
    Unsupported(PathBuf),
    #[error("{}: {source}", .path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("“{}” would unpack to more than {1}, so it was not extracted", .0.display())]
    TooBig(PathBuf, String),
    #[error("“{}” is not an archive Files can open: {1}", .0.display())]
    NotArchive(PathBuf, String),
    /// A conflict arose after some entries of a batch were committed. `.1` names
    /// the sources already done, so the retry covers only the rest.
    #[error("“{}” already exists", .0.display())]
    ExistsAfter(PathBuf, Vec<PathBuf>),
    #[error("“{}” needs more memory than Files allows: {1}", .0.display())]
    ResourceLimit(PathBuf, String),
}

pub type OpResult<T> = Result<T, OpError>;

pub fn io_error(path: &Path) -> impl FnOnce(io::Error) -> OpError + '_ {
    move |source| OpError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Cancellation and progress shared between the UI and a worker.
#[derive(Default)]
pub struct Job {
    cancelled: AtomicBool,
    done_bytes: AtomicU64,
    total_bytes: AtomicU64,
    /// Called as bytes complete, at most every [`NOTIFY_INTERVAL`], so a UI
    /// repaints on real progress instead of polling.
    notify: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    last_notify: std::sync::Mutex<Option<std::time::Instant>>,
}

const NOTIFY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job")
            .field("cancelled", &self.is_cancelled())
            .field("fraction", &self.fraction())
            .finish()
    }
}

impl Job {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn check(&self) -> OpResult<()> {
        if self.is_cancelled() {
            Err(OpError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Completed fraction, when the total is known.
    pub fn fraction(&self) -> Option<f64> {
        let total = self.total_bytes.load(Ordering::Relaxed);
        (total > 0)
            .then(|| (self.done_bytes.load(Ordering::Relaxed) as f64 / total as f64).min(1.0))
    }

    pub fn set_total(&self, bytes: u64) {
        self.total_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn add_done(&self, bytes: u64) {
        self.done_bytes.fetch_add(bytes, Ordering::Relaxed);
        let Some(notify) = self.notify.get() else {
            return;
        };
        let now = std::time::Instant::now();
        let mut last = self.last_notify.lock().unwrap_or_else(|p| p.into_inner());
        if last.is_none_or(|then| now - then >= NOTIFY_INTERVAL) {
            *last = Some(now);
            drop(last);
            notify();
        }
    }

    /// Install the progress callback (once).
    pub fn on_progress(&self, notify: impl Fn() + Send + Sync + 'static) {
        let _ = self.notify.set(Box::new(notify));
    }
}

/// Check a single file name typed by the user.
pub fn validate_name(name: &str) -> OpResult<()> {
    let reason = if name.is_empty() || name.trim().is_empty() {
        Some("the name is empty")
    } else if name == "." || name == ".." {
        Some("that name is reserved")
    } else if name.contains('/') {
        Some("names can't contain “/”")
    } else if name.contains('\0') {
        Some("names can't contain NUL")
    } else if name.len() > 255 {
        Some("the name is longer than 255 bytes")
    } else {
        None
    };
    match reason {
        Some(reason) => Err(OpError::InvalidName(name.to_owned(), reason)),
        None => Ok(()),
    }
}

/// `name` if free in `dir`, else "stem 2.ext", "stem 3.ext", …
pub fn unique_name(dir: &Path, name: &str) -> String {
    if fs::symlink_metadata(dir.join(name)).is_err() {
        return name.to_owned();
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    (2..)
        .map(|n| format!("{stem} {n}{extension}"))
        .find(|candidate| fs::symlink_metadata(dir.join(candidate)).is_err())
        .expect("an unused name exists")
}

/// Atomically rename `from` to `to`, failing with `EEXIST` instead of
/// replacing an existing `to`.
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    let Err(error) = renameat2(from, to, libc::RENAME_NOREPLACE) else {
        return Ok(());
    };
    // Some filesystems lack RENAME_NOREPLACE; fall back to a hard link,
    // which also fails when the target exists, for regular files only.
    if error.raw_os_error() == Some(libc::EINVAL) {
        let meta = fs::symlink_metadata(from)?;
        if meta.is_file() {
            fs::hard_link(from, to)?;
            return fs::remove_file(from);
        }
        if fs::symlink_metadata(to).is_ok() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        return fs::rename(from, to);
    }
    Err(error)
}

/// Swap what two existing paths name, in one step. A filesystem that cannot do
/// that fails with `EINVAL`.
pub fn rename_exchange(first: &Path, second: &Path) -> io::Result<()> {
    renameat2(first, second, libc::RENAME_EXCHANGE)
}

fn renameat2(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<()> {
    let from_c = CString::new(from.as_os_str().as_bytes())?;
    let to_c = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both strings are valid NUL-terminated paths for the call.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from_c.as_ptr(),
            libc::AT_FDCWD,
            to_c.as_ptr(),
            flags,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Rename `path` within its folder. Returns the new path.
pub fn rename(path: &Path, new_name: &str) -> OpResult<PathBuf> {
    validate_name(new_name)?;
    let parent = path
        .parent()
        .ok_or_else(|| OpError::InvalidName(new_name.into(), "no parent"))?;
    let target = parent.join(new_name);
    if target == path {
        return Ok(target);
    }
    match rename_no_replace(path, &target) {
        Ok(()) => Ok(target),
        Err(error) if error.raw_os_error() == Some(libc::EEXIST) => Err(OpError::Exists(target)),
        Err(error) => Err(OpError::Io {
            path: path.to_path_buf(),
            source: error,
        }),
    }
}

/// Create "untitled folder" (or "untitled folder 2", …) in `dir`.
pub fn new_folder(dir: &Path) -> OpResult<PathBuf> {
    for _ in 0..8 {
        let path = dir.join(unique_name(dir, "untitled folder"));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            // Raced with another creator: pick the next free name.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(dir)(error)),
        }
    }
    Err(OpError::Exists(dir.join("untitled folder")))
}

pub fn partial_path(dir: &Path, name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".slopos-partial-{}-{n}-{name}", std::process::id()))
}

/// Regular-file bytes under `path`, without following links (for progress).
pub fn tree_size(path: &Path, job: &Job) -> OpResult<u64> {
    job.check()?;
    let meta = fs::symlink_metadata(path).map_err(io_error(path))?;
    if !meta.is_dir() {
        // Only regular-file bytes are copied by [`copy_file`].
        return Ok(if meta.is_file() { meta.len() } else { 0 });
    }
    let mut total = 0;
    for entry in fs::read_dir(path).map_err(io_error(path))? {
        let entry = entry.map_err(io_error(path))?;
        total += tree_size(&entry.path(), job)?;
    }
    Ok(total)
}

/// Remove a tree without following symbolic links.
pub fn delete_permanently(path: &Path) -> OpResult<()> {
    let meta = fs::symlink_metadata(path).map_err(io_error(path))?;
    if meta.is_dir() {
        fs::remove_dir_all(path).map_err(io_error(path))
    } else {
        fs::remove_file(path).map_err(io_error(path))
    }
}

/// Mode of a file or directory while it is being written: owner only.
const WORKING_FILE_MODE: u32 = 0o600;
const WORKING_DIR_MODE: u32 = 0o700;

/// The mode a copy ends with: the source's permission bits and sticky bit,
/// without setuid and setgid (a copy must not inherit a privilege).
fn copied_mode(source_mode: u32) -> u32 {
    source_mode & 0o1777
}

/// Extended attributes a copy takes along: the user's own, and access control
/// lists. `security.*` is left to the system: a file capability is a privilege
/// like setuid, and a security label is the destination's to assign.
fn is_copied_xattr(name: &[u8]) -> bool {
    name.starts_with(b"user.")
        || name == b"system.posix_acl_access"
        || name == b"system.posix_acl_default"
}

/// Errors that mean the destination cannot hold a piece of metadata, or this
/// user may not set it (a FAT stick, someone else's group). The copy goes on.
fn cannot_hold(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOTSUP | libc::EPERM | libc::EINVAL)
    )
}

/// Run an xattr call that reports the size it needs when given no buffer.
fn read_sized(call: impl Fn(*mut u8, usize) -> isize) -> io::Result<Vec<u8>> {
    loop {
        let needed = usize::try_from(call(std::ptr::null_mut(), 0))
            .map_err(|_| io::Error::last_os_error())?;
        let mut buffer = vec![0u8; needed];
        match usize::try_from(call(buffer.as_mut_ptr(), buffer.len())) {
            Ok(length) => {
                buffer.truncate(length);
                return Ok(buffer);
            }
            Err(_) => {
                let error = io::Error::last_os_error();
                // It grew between the two calls: ask again.
                if error.raw_os_error() != Some(libc::ERANGE) {
                    return Err(error);
                }
            }
        }
    }
}

/// Copy the attributes [`is_copied_xattr`] names. Call it while `target` is
/// still writable by its owner: setting a `user.*` attribute needs that.
fn copy_xattrs(source: &Path, target: &Path) -> OpResult<()> {
    let from = CString::new(source.as_os_str().as_bytes())
        .map_err(|error| io_error(source)(error.into()))?;
    let to = CString::new(target.as_os_str().as_bytes())
        .map_err(|error| io_error(target)(error.into()))?;
    // SAFETY: a NUL-terminated path and a buffer of the length passed.
    let names = match read_sized(|buffer, length| unsafe {
        libc::llistxattr(from.as_ptr(), buffer.cast(), length)
    }) {
        Ok(names) => names,
        Err(error) if cannot_hold(&error) => return Ok(()),
        Err(error) => return Err(io_error(source)(error)),
    };
    for name in names.split(|byte| *byte == 0) {
        if !is_copied_xattr(name) {
            continue;
        }
        let name = CString::new(name).map_err(|error| io_error(source)(error.into()))?;
        // SAFETY: NUL-terminated strings and a buffer of the length passed.
        let value = match read_sized(|buffer, length| unsafe {
            libc::lgetxattr(from.as_ptr(), name.as_ptr(), buffer.cast(), length)
        }) {
            Ok(value) => value,
            // Removed since it was listed.
            Err(error) if error.raw_os_error() == Some(libc::ENODATA) => continue,
            Err(error) => return Err(io_error(source)(error)),
        };
        // SAFETY: as above; the value is `value.len()` bytes long.
        let result = unsafe {
            libc::lsetxattr(
                to.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            if !cannot_hold(&error) {
                return Err(io_error(target)(error));
            }
        }
    }
    Ok(())
}

/// Give the finished copy the source's owner, group and times. Times go last:
/// writing into a folder would move them again. Links are not followed.
fn keep_owner_and_times(target: &Path, source: &fs::Metadata) -> OpResult<()> {
    // Only root may give a file away, so fall back to the group alone.
    if let Err(error) = lchown(target, Some(source.uid()), Some(source.gid())) {
        if !cannot_hold(&error) {
            return Err(io_error(target)(error));
        }
        match lchown(target, None, Some(source.gid())) {
            Err(error) if !cannot_hold(&error) => return Err(io_error(target)(error)),
            _ => {}
        }
    }
    let path = CString::new(target.as_os_str().as_bytes())
        .map_err(|error| io_error(target)(error.into()))?;
    let times = [
        (source.atime(), source.atime_nsec()),
        (source.mtime(), source.mtime_nsec()),
    ]
    .map(|(seconds, nanoseconds)| libc::timespec {
        tv_sec: seconds as libc::time_t,
        tv_nsec: nanoseconds as _,
    });
    // SAFETY: a NUL-terminated path and the two times the call reads.
    let result = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        if !cannot_hold(&error) {
            return Err(io_error(target)(error));
        }
    }
    Ok(())
}

fn copy_file(source: &Path, target: &Path, mode: u32, job: &Job) -> OpResult<()> {
    let mut input = fs::File::open(source).map_err(io_error(source))?;
    // Owner-only while the bytes arrive: the final mode is applied at the
    // end, so a private source is never briefly readable by others.
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(WORKING_FILE_MODE)
        .open(target)
        .map_err(io_error(target))?;
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        job.check()?;
        let read = input.read(&mut buffer).map_err(io_error(source))?;
        if read == 0 {
            break;
        }
        output
            .write_all(&buffer[..read])
            .map_err(io_error(target))?;
        job.add_done(read as u64);
    }
    output.sync_all().map_err(io_error(target))?;
    copy_xattrs(source, target)?;
    fs::set_permissions(target, fs::Permissions::from_mode(copied_mode(mode)))
        .map_err(io_error(target))
}

/// Copy `source` to the not-yet-existing `target`, never following links.
fn copy_tree(source: &Path, target: &Path, job: &Job) -> OpResult<()> {
    job.check()?;
    let meta = fs::symlink_metadata(source).map_err(io_error(source))?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        let link = fs::read_link(source).map_err(io_error(source))?;
        symlink(&link, target).map_err(io_error(target))?;
    } else if kind.is_dir() {
        fs::DirBuilder::new()
            .mode(WORKING_DIR_MODE)
            .create(target)
            .map_err(io_error(target))?;
        for entry in fs::read_dir(source).map_err(io_error(source))? {
            let entry = entry.map_err(io_error(source))?;
            copy_tree(&entry.path(), &target.join(entry.file_name()), job)?;
        }
        copy_xattrs(source, target)?;
        fs::set_permissions(target, fs::Permissions::from_mode(copied_mode(meta.mode())))
            .map_err(io_error(target))?;
    } else if kind.is_file() {
        copy_file(source, target, meta.mode(), job)?;
    } else {
        return Err(OpError::Unsupported(source.to_path_buf()));
    }
    keep_owner_and_times(target, &meta)
}

/// Where `source` should land in `dest_dir`, per `conflict`. `None` skips.
fn resolve_target(
    source: &Path,
    dest_dir: &Path,
    conflict: Conflict,
) -> OpResult<Option<(PathBuf, bool)>> {
    let name = source
        .file_name()
        .ok_or_else(|| OpError::InvalidName(source.display().to_string(), "no file name"))?;
    let target = dest_dir.join(name);
    if fs::symlink_metadata(&target).is_err() {
        return Ok(Some((target, false)));
    }
    // By folder identity, so a symlinked or bind-mounted path to the same
    // folder can never "replace" a file with itself.
    if source.parent().is_some_and(|dir| same_dir(dir, dest_dir)) {
        // Duplicating in place always keeps both.
        let unique = unique_name(dest_dir, &name.to_string_lossy());
        return Ok(Some((dest_dir.join(unique), false)));
    }
    match conflict {
        Conflict::Ask => Err(OpError::Exists(target)),
        Conflict::Skip => Ok(None),
        Conflict::KeepBoth => Ok(Some((
            dest_dir.join(unique_name(dest_dir, &name.to_string_lossy())),
            false,
        ))),
        Conflict::Replace => Ok(Some((target, true))),
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let id = |path: &Path| fs::metadata(path).map(|meta| (meta.dev(), meta.ino()));
    a == b || matches!((id(a), id(b)), (Ok(a), Ok(b)) if a == b)
}

/// Refuse a [`Conflict::Replace`] that would delete a folder holding one of the
/// sources (moving `x/foo/foo` up into `x`), before anything is committed.
fn refuse_replacing_a_parent(
    sources: &[PathBuf],
    dest_dir: &Path,
    conflict: Conflict,
) -> OpResult<()> {
    if conflict != Conflict::Replace {
        return Ok(());
    }
    let replaced: Vec<(PathBuf, u64, u64)> = sources
        .iter()
        .filter_map(|source| {
            let target = dest_dir.join(source.file_name()?);
            let meta = fs::symlink_metadata(&target).ok()?;
            meta.is_dir().then(|| (target, meta.dev(), meta.ino()))
        })
        .collect();
    for source in sources {
        let Some(Ok(parent)) = source.parent().map(fs::canonicalize) else {
            continue;
        };
        for folder in parent.ancestors() {
            let Ok(meta) = fs::metadata(folder) else {
                continue;
            };
            let id = (meta.dev(), meta.ino());
            if let Some((target, ..)) = replaced.iter().find(|(_, d, i)| (*d, *i) == id) {
                return Err(OpError::ReplacesParent(target.clone()));
            }
        }
    }
    Ok(())
}

fn refuse_into_itself(source: &Path, dest_dir: &Path) -> OpResult<()> {
    let is_dir = fs::symlink_metadata(source).is_ok_and(|meta| meta.is_dir());
    if !is_dir {
        return Ok(());
    }
    let source = fs::canonicalize(source).map_err(io_error(source))?;
    let dest = fs::canonicalize(dest_dir).map_err(io_error(dest_dir))?;
    if dest.starts_with(&source) {
        Err(OpError::IntoItself(source))
    } else {
        Ok(())
    }
}

/// Move the committed `partial` to `target`, replacing it if asked.
pub fn commit(partial: &Path, target: &Path, replace: bool) -> OpResult<()> {
    if !replace {
        return match rename_no_replace(partial, target) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = delete_permanently(partial);
                if error.raw_os_error() == Some(libc::EEXIST) {
                    Err(OpError::Exists(target.to_path_buf()))
                } else {
                    Err(io_error(target)(error))
                }
            }
        };
    }
    let dir = target.parent().unwrap_or(Path::new("/"));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let aside = partial_path(dir, &format!("replaced-{name}"));
    fs::rename(target, &aside).map_err(|error| {
        let _ = delete_permanently(partial);
        io_error(target)(error)
    })?;
    if let Err(error) = rename_no_replace(partial, target) {
        // Put the original back before reporting; never lose it.
        let _ = fs::rename(&aside, target);
        let _ = delete_permanently(partial);
        return Err(io_error(target)(error));
    }
    let _ = delete_permanently(&aside);
    Ok(())
}

/// With [`Conflict::Ask`], refuse before anything is committed if any target
/// already exists, so the UI can ask and then retry the whole batch. A
/// conflict that appears only during the commit is still reported as it
/// arises; that race is not covered here.
fn preflight_conflicts(
    sources: &[PathBuf],
    dest_dir: &Path,
    conflict: Conflict,
    skip_same_folder_moves: bool,
) -> OpResult<()> {
    if conflict != Conflict::Ask {
        return Ok(());
    }
    for source in sources {
        if skip_same_folder_moves && source.parent().is_some_and(|dir| same_dir(dir, dest_dir)) {
            continue;
        }
        let Some(name) = source.file_name() else {
            continue;
        };
        let target = dest_dir.join(name);
        if target != *source && fs::symlink_metadata(&target).is_ok() {
            return Err(OpError::Exists(target));
        }
    }
    Ok(())
}

/// A conflict in the middle of a batch: report the sources committed so far.
fn exists_after(error: OpError, done: &[PathBuf]) -> OpError {
    match error {
        OpError::Exists(target) if !done.is_empty() => OpError::ExistsAfter(target, done.to_vec()),
        other => other,
    }
}

/// Copy `sources` into `dest_dir`. Returns the paths created.
pub fn copy_into(
    sources: &[PathBuf],
    dest_dir: &Path,
    conflict: Conflict,
    job: &Job,
) -> OpResult<Vec<PathBuf>> {
    let mut total = 0;
    for source in sources {
        refuse_into_itself(source, dest_dir)?;
        total += tree_size(source, job)?;
    }
    job.total_bytes.store(total, Ordering::Relaxed);
    preflight_conflicts(sources, dest_dir, conflict, false)?;
    refuse_replacing_a_parent(sources, dest_dir, conflict)?;
    let mut created = Vec::new();
    let mut done: Vec<PathBuf> = Vec::new();
    for source in sources {
        let Some((target, replace)) = resolve_target(source, dest_dir, conflict)
            .map_err(|error| exists_after(error, &done))?
        else {
            continue;
        };
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let partial = partial_path(dest_dir, &name);
        if let Err(error) = copy_tree(source, &partial, job) {
            let _ = delete_permanently(&partial);
            return Err(error);
        }
        commit(&partial, &target, replace).map_err(|error| exists_after(error, &done))?;
        created.push(target);
        done.push(source.clone());
    }
    Ok(created)
}

/// Move `sources` into `dest_dir`: an atomic rename on the same device, or
/// copy-commit-then-delete across devices. Returns the new paths.
pub fn move_into(
    sources: &[PathBuf],
    dest_dir: &Path,
    conflict: Conflict,
    job: &Job,
) -> OpResult<Vec<PathBuf>> {
    move_into_reporting(sources, dest_dir, conflict, job, &mut Vec::new())
}

/// [`move_into`] that also records in `done` each source that was moved, as the
/// move goes, so a caller can tell which sources are finished even when a later
/// one fails. A source another process re-created afterwards is still listed.
pub fn move_into_reporting(
    sources: &[PathBuf],
    dest_dir: &Path,
    conflict: Conflict,
    job: &Job,
    done: &mut Vec<PathBuf>,
) -> OpResult<Vec<PathBuf>> {
    preflight_conflicts(sources, dest_dir, conflict, true)?;
    refuse_replacing_a_parent(sources, dest_dir, conflict)?;
    let mut moved = Vec::new();
    for source in sources {
        job.check().map_err(|error| exists_after(error, done))?;
        refuse_into_itself(source, dest_dir).map_err(|error| exists_after(error, done))?;
        if source.parent().is_some_and(|dir| same_dir(dir, dest_dir)) {
            moved.push(source.clone());
            done.push(source.clone());
            continue;
        }
        let Some((target, replace)) = resolve_target(source, dest_dir, conflict)
            .map_err(|error| exists_after(error, done))?
        else {
            continue;
        };
        let same_device = match (fs::symlink_metadata(source), fs::metadata(dest_dir)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev(),
            (Err(error), _) => return Err(io_error(source)(error)),
            (_, Err(error)) => return Err(io_error(dest_dir)(error)),
        };
        if same_device && !replace {
            match rename_no_replace(source, &target) {
                Ok(()) => {
                    moved.push(target);
                    done.push(source.clone());
                    continue;
                }
                Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {}
                Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {
                    return Err(exists_after(OpError::Exists(target), done))
                }
                Err(error) => return Err(io_error(source)(error)),
            }
        }
        // Cross-device, or replacing: copy, commit, then remove the source.
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let partial = partial_path(dest_dir, &name);
        if let Err(error) = copy_tree(source, &partial, job) {
            let _ = delete_permanently(&partial);
            return Err(error);
        }
        commit(&partial, &target, replace).map_err(|error| exists_after(error, done))?;
        delete_permanently(source)?;
        moved.push(target);
        done.push(source.clone());
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn names_are_validated_and_made_unique() {
        assert!(validate_name("ok.txt").is_ok());
        for bad in ["", "  ", ".", "..", "a/b", "x\0y"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_name(&"x".repeat(256)).is_err());
        let tmp = dir();
        fs::write(tmp.path().join("a.txt"), b"").unwrap();
        fs::write(tmp.path().join("a 2.txt"), b"").unwrap();
        assert_eq!(unique_name(tmp.path(), "a.txt"), "a 3.txt");
        assert_eq!(unique_name(tmp.path(), "b"), "b");
        fs::write(tmp.path().join(".hidden"), b"").unwrap();
        assert_eq!(unique_name(tmp.path(), ".hidden"), ".hidden 2");
    }

    #[test]
    fn rename_never_overwrites() {
        let tmp = dir();
        let a = tmp.path().join("a");
        fs::write(&a, b"A").unwrap();
        fs::write(tmp.path().join("b"), b"B").unwrap();
        assert!(matches!(rename(&a, "b"), Err(OpError::Exists(_))));
        assert_eq!(fs::read(tmp.path().join("b")).unwrap(), b"B");
        assert_eq!(rename(&a, "c").unwrap(), tmp.path().join("c"));
        assert!(matches!(
            rename(&tmp.path().join("c"), "x/y"),
            Err(OpError::InvalidName(..))
        ));
        assert_eq!(
            new_folder(tmp.path()).unwrap(),
            tmp.path().join("untitled folder")
        );
        assert_eq!(
            new_folder(tmp.path()).unwrap(),
            tmp.path().join("untitled folder 2")
        );
    }

    #[test]
    fn copy_preserves_trees_links_and_modes() {
        let src = dir();
        let dst = dir();
        let tree = src.path().join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("sub/data.bin"), vec![7u8; 600_000]).unwrap();
        fs::set_permissions(tree.join("sub/data.bin"), fs::Permissions::from_mode(0o640)).unwrap();
        symlink("/etc/passwd", tree.join("link")).unwrap();
        let job = Job::default();
        let created =
            copy_into(std::slice::from_ref(&tree), dst.path(), Conflict::Ask, &job).unwrap();
        assert_eq!(created, [dst.path().join("tree")]);
        let copied = dst.path().join("tree");
        assert_eq!(
            fs::read(copied.join("sub/data.bin")).unwrap().len(),
            600_000
        );
        assert_eq!(
            fs::metadata(copied.join("sub/data.bin")).unwrap().mode() & 0o777,
            0o640
        );
        assert_eq!(
            fs::read_link(copied.join("link")).unwrap(),
            Path::new("/etc/passwd")
        );
        assert_eq!(job.fraction(), Some(1.0));
        // No partial leftovers.
        assert_eq!(names(dst.path()), ["tree"]);
    }

    fn c_path(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).unwrap()
    }

    fn set_xattr(path: &Path, name: &str, value: &[u8]) {
        let name = CString::new(name).unwrap();
        // SAFETY: NUL-terminated strings and a buffer of the length given.
        let result = unsafe {
            libc::lsetxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    }

    fn xattr_of(path: &Path, name: &str) -> Option<Vec<u8>> {
        let name = CString::new(name).unwrap();
        let mut value = vec![0u8; 256];
        // SAFETY: NUL-terminated strings and a buffer of the length given.
        let length = unsafe {
            libc::lgetxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        value.truncate(usize::try_from(length).ok()?);
        Some(value)
    }

    /// Give `path` itself (not what a link leads to) an old modification time.
    fn age(path: &Path, seconds: i64) {
        let time = libc::timespec {
            tv_sec: seconds,
            tv_nsec: 123_456_789,
        };
        let times = [time, time];
        // SAFETY: a NUL-terminated path and the two times the call reads.
        let result = unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                c_path(path).as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
    }

    fn modified(path: &Path) -> (i64, i64) {
        let meta = fs::symlink_metadata(path).unwrap();
        (meta.mtime(), meta.mtime_nsec())
    }

    /// A folder with a read-only file, a link and a subfolder, all old.
    fn old_tree(parent: &Path) -> PathBuf {
        let tree = parent.join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("note.txt"), b"note").unwrap();
        symlink("note.txt", tree.join("link")).unwrap();
        set_xattr(&tree, "user.label", b"folder");
        set_xattr(&tree.join("note.txt"), "user.comment", b"keep me");
        fs::set_permissions(tree.join("note.txt"), fs::Permissions::from_mode(0o444)).unwrap();
        // The folder last: making its entries changes its time.
        for (name, seconds) in [("note.txt", 1), ("link", 2), ("sub", 3), ("", 4)] {
            age(&tree.join(name), 1_000_000_000 + seconds);
        }
        tree
    }

    fn assert_kept(copy: &Path) {
        for (name, seconds) in [("note.txt", 1), ("link", 2), ("sub", 3), ("", 4)] {
            assert_eq!(
                modified(&copy.join(name)),
                (1_000_000_000 + seconds, 123_456_789),
                "modification time of {name:?}"
            );
        }
        assert_eq!(
            xattr_of(copy, "user.label").as_deref(),
            Some(&b"folder"[..])
        );
        assert_eq!(
            xattr_of(&copy.join("note.txt"), "user.comment").as_deref(),
            Some(&b"keep me"[..])
        );
        assert_eq!(mode_of(&copy.join("note.txt")), 0o444);
    }

    #[test]
    fn a_copy_keeps_times_and_extended_attributes() {
        let src = dir();
        let dst = dir();
        let tree = old_tree(src.path());
        copy_into(&[tree], dst.path(), Conflict::Ask, &Job::default()).unwrap();
        assert_kept(&dst.path().join("tree"));
    }

    #[test]
    fn a_move_that_has_to_copy_keeps_them_too() {
        let src = dir();
        let dst = dir();
        let tree = old_tree(src.path());
        // Replacing takes the copy-then-delete path, as a move across disks does.
        fs::create_dir(dst.path().join("tree")).unwrap();
        move_into(
            std::slice::from_ref(&tree),
            dst.path(),
            Conflict::Replace,
            &Job::default(),
        )
        .unwrap();
        assert!(!tree.exists());
        assert_kept(&dst.path().join("tree"));
    }

    #[test]
    fn attributes_that_grant_privilege_are_not_copied() {
        for name in [
            &b"user.comment"[..],
            b"system.posix_acl_access",
            b"system.posix_acl_default",
        ] {
            assert!(is_copied_xattr(name), "{name:?}");
        }
        for name in [
            &b"security.capability"[..],
            b"security.selinux",
            b"trusted.overlay",
            b"",
        ] {
            assert!(!is_copied_xattr(name), "{name:?}");
        }
    }

    #[test]
    fn a_copy_keeps_the_group_when_the_user_may_set_it() {
        // SAFETY: plain calls that read this process's credentials.
        let (root, own) = unsafe { (libc::geteuid() == 0, libc::getegid()) };
        let mut groups = [0; 64];
        // SAFETY: the buffer holds as many entries as the call is told.
        let count = unsafe { libc::getgroups(64, groups.as_mut_ptr()) };
        let other = if root {
            Some(4242)
        } else {
            groups[..usize::try_from(count).unwrap_or(0)]
                .iter()
                .copied()
                .find(|group| *group != own)
        };
        let Some(group) = other else {
            eprintln!("NOT_RUN: this user is in one group only");
            return;
        };
        let tmp = dir();
        let source = tmp.path().join("shared");
        fs::write(&source, b"x").unwrap();
        std::os::unix::fs::chown(&source, None, Some(group)).unwrap();
        let target = tmp.path().join("copy");
        copy_tree(&source, &target, &Job::default()).unwrap();
        assert_eq!(fs::metadata(&target).unwrap().gid(), group);
    }

    #[test]
    fn a_conflict_after_a_commit_carries_the_committed_sources() {
        // Before anything is committed a conflict is a plain Exists; once a
        // source has been committed it carries that source, so the retry skips it.
        let target = PathBuf::from("/dst/b.txt");
        let done = [PathBuf::from("/src/a.txt")];
        assert!(matches!(
            exists_after(OpError::Exists(target.clone()), &[]),
            OpError::Exists(_)
        ));
        match exists_after(OpError::Exists(target.clone()), &done) {
            OpError::ExistsAfter(path, committed) => {
                assert_eq!(path, target);
                assert_eq!(committed, done.to_vec());
            }
            other => panic!("expected ExistsAfter, got {other:?}"),
        }
    }

    #[test]
    fn a_skipped_item_is_not_reported_as_moved() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"a").unwrap();
        fs::write(src.path().join("b.txt"), b"b").unwrap();
        fs::write(dst.path().join("b.txt"), b"existing").unwrap();
        let sources = [src.path().join("a.txt"), src.path().join("b.txt")];
        let job = Job::default();
        let moved = move_into(&sources, dst.path(), Conflict::Skip, &job).unwrap();
        assert_eq!(moved, vec![dst.path().join("a.txt")], "only a.txt moved");
        assert!(
            src.path().join("b.txt").exists(),
            "the skipped item stays where it was"
        );
    }

    #[test]
    fn ask_refuses_a_batch_before_any_entry_is_committed() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"a").unwrap();
        fs::write(src.path().join("b.txt"), b"b").unwrap();
        fs::write(dst.path().join("b.txt"), b"existing").unwrap();
        let sources = [src.path().join("a.txt"), src.path().join("b.txt")];
        let job = Job::default();
        let copied = copy_into(&sources, dst.path(), Conflict::Ask, &job);
        assert!(matches!(copied, Err(OpError::Exists(ref p)) if p == &dst.path().join("b.txt")));
        assert!(
            !dst.path().join("a.txt").exists(),
            "nothing was copied before the ask"
        );
        let moved = move_into(&sources, dst.path(), Conflict::Ask, &job);
        assert!(matches!(moved, Err(OpError::Exists(_))));
        assert!(
            src.path().join("a.txt").exists(),
            "nothing was moved before the ask"
        );
    }

    #[test]
    fn conflicts_ask_skip_keep_both_and_replace() {
        let src = dir();
        let dst = dir();
        let file = src.path().join("f.txt");
        fs::write(&file, b"new").unwrap();
        fs::write(dst.path().join("f.txt"), b"old").unwrap();
        let job = Job::default();
        let ask = copy_into(std::slice::from_ref(&file), dst.path(), Conflict::Ask, &job);
        assert!(matches!(ask, Err(OpError::Exists(_))));
        assert_eq!(fs::read(dst.path().join("f.txt")).unwrap(), b"old");
        assert!(copy_into(
            std::slice::from_ref(&file),
            dst.path(),
            Conflict::Skip,
            &job
        )
        .unwrap()
        .is_empty());
        copy_into(
            std::slice::from_ref(&file),
            dst.path(),
            Conflict::KeepBoth,
            &job,
        )
        .unwrap();
        assert_eq!(fs::read(dst.path().join("f 2.txt")).unwrap(), b"new");
        copy_into(
            std::slice::from_ref(&file),
            dst.path(),
            Conflict::Replace,
            &job,
        )
        .unwrap();
        assert_eq!(fs::read(dst.path().join("f.txt")).unwrap(), b"new");
        assert_eq!(names(dst.path()), ["f 2.txt", "f.txt"]);
        // Duplicating in place keeps both.
        copy_into(std::slice::from_ref(&file), src.path(), Conflict::Ask, &job).unwrap();
        assert_eq!(names(src.path()), ["f 2.txt", "f.txt"]);
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    #[test]
    fn a_private_file_is_never_group_or_world_readable_while_it_is_copied() {
        let tmp = dir();
        let source = tmp.path().join("id_rsa");
        fs::write(&source, vec![7u8; 1000]).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
        // A cancelled job stops after the target exists but before the final
        // mode is applied: what is left is the mode the bytes were written under.
        let job = Job::default();
        job.cancel();
        let target = tmp.path().join("partial");
        assert!(copy_file(&source, &target, 0o644, &job).is_err());
        assert_eq!(mode_of(&target) & 0o077, 0, "mode {:o}", mode_of(&target));
        // A finished copy gets the source's own mode.
        let job = Job::default();
        let done = tmp.path().join("done");
        copy_file(&source, &done, 0o640, &job).unwrap();
        assert_eq!(mode_of(&done), 0o640);
    }

    #[test]
    fn a_private_folder_is_owner_only_until_its_contents_are_copied() {
        let tmp = dir();
        let source = tmp.path().join("secrets");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("a"), b"x").unwrap();
        // A socket cannot be copied, so the tree stops after the folder exists.
        let _socket = std::os::unix::net::UnixListener::bind(source.join("zz.sock")).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
        let target = tmp.path().join("copy");
        let job = Job::default();
        assert!(copy_tree(&source, &target, &job).is_err());
        assert_eq!(mode_of(&target) & 0o077, 0, "mode {:o}", mode_of(&target));
    }

    #[test]
    fn a_copy_keeps_permission_and_sticky_bits_but_not_setuid_or_setgid() {
        assert_eq!(copied_mode(0o104755), 0o755);
        assert_eq!(copied_mode(0o102755), 0o755);
        assert_eq!(copied_mode(0o101755), 0o1755, "sticky stays");
        assert_eq!(copied_mode(0o100640), 0o640);
        let tmp = dir();
        let source = tmp.path().join("tool");
        fs::write(&source, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o4755)).unwrap();
        let target = tmp.path().join("tool copy");
        copy_tree(&source, &target, &Job::default()).unwrap();
        assert_eq!(mode_of(&target), 0o755);
    }

    #[test]
    fn cancelled_copy_leaves_no_partial_and_keeps_existing_targets() {
        let src = dir();
        let dst = dir();
        let big = src.path().join("big");
        fs::write(&big, vec![1u8; 2_000_000]).unwrap();
        fs::write(dst.path().join("big"), b"keep me").unwrap();
        let job = Arc::new(Job::default());
        job.cancel();
        let result = copy_into(&[big], dst.path(), Conflict::Replace, &job);
        assert!(matches!(result, Err(OpError::Cancelled)));
        assert_eq!(names(dst.path()), ["big"]);
        assert_eq!(fs::read(dst.path().join("big")).unwrap(), b"keep me");
    }

    #[test]
    fn into_itself_and_special_files_are_refused() {
        let tmp = dir();
        let folder = tmp.path().join("folder");
        fs::create_dir_all(folder.join("inner")).unwrap();
        let job = Job::default();
        assert!(matches!(
            copy_into(
                std::slice::from_ref(&folder),
                &folder.join("inner"),
                Conflict::Ask,
                &job
            ),
            Err(OpError::IntoItself(_))
        ));
        assert!(matches!(
            move_into(std::slice::from_ref(&folder), &folder, Conflict::Ask, &job),
            Err(OpError::IntoItself(_))
        ));
        let fifo = tmp.path().join("pipe");
        let c = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid path string.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let out = dir();
        assert!(matches!(
            copy_into(&[fifo], out.path(), Conflict::Ask, &job),
            Err(OpError::Unsupported(_))
        ));
        assert!(names(out.path()).is_empty());
    }

    #[test]
    fn move_renames_atomically_and_refuses_overwrite() {
        let src = dir();
        let dst = dir();
        let a = src.path().join("a");
        fs::write(&a, b"A").unwrap();
        fs::write(dst.path().join("a"), b"other").unwrap();
        let job = Job::default();
        assert!(matches!(
            move_into(std::slice::from_ref(&a), dst.path(), Conflict::Ask, &job),
            Err(OpError::Exists(_))
        ));
        assert!(a.exists());
        let moved = move_into(
            std::slice::from_ref(&a),
            dst.path(),
            Conflict::KeepBoth,
            &job,
        )
        .unwrap();
        assert_eq!(moved, [dst.path().join("a 2")]);
        assert!(!a.exists());
        fs::write(&a, b"A2").unwrap();
        move_into(
            std::slice::from_ref(&a),
            dst.path(),
            Conflict::Replace,
            &job,
        )
        .unwrap();
        assert_eq!(fs::read(dst.path().join("a")).unwrap(), b"A2");
        assert!(!a.exists());
        // Moving into the same folder is a no-op.
        let b = dst.path().join("a");
        assert_eq!(
            move_into(std::slice::from_ref(&b), dst.path(), Conflict::Ask, &job).unwrap(),
            [b]
        );
    }

    #[test]
    fn cross_device_move_copies_then_deletes_when_tmpfs_is_available() {
        // /dev/shm is usually a different filesystem from the temp dir.
        let shm = Path::new("/dev/shm");
        let src = dir();
        let Ok(meta) = fs::metadata(shm) else { return };
        if meta.dev() == fs::metadata(src.path()).unwrap().dev() {
            return;
        }
        let dst = tempfile::tempdir_in(shm).unwrap();
        let tree = src.path().join("t");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("x"), b"x").unwrap();
        let job = Job::default();
        let moved =
            move_into(std::slice::from_ref(&tree), dst.path(), Conflict::Ask, &job).unwrap();
        assert_eq!(fs::read(moved[0].join("x")).unwrap(), b"x");
        assert!(!tree.exists());
    }

    #[test]
    fn a_move_reports_the_sources_it_finished_even_when_a_later_one_fails() {
        let src = dir();
        let dst = dir();
        let a = src.path().join("a");
        let b = src.path().join("b");
        fs::write(&a, b"A").unwrap();
        fs::write(&b, b"B").unwrap();
        fs::write(dst.path().join("b"), b"existing").unwrap();
        let mut done = Vec::new();
        // Skip leaves b alone; only a is moved and reported.
        let moved = move_into_reporting(
            &[a.clone(), b.clone()],
            dst.path(),
            Conflict::Skip,
            &Job::default(),
            &mut done,
        )
        .unwrap();
        assert_eq!(moved, [dst.path().join("a")]);
        assert_eq!(done, [a]);
        assert!(b.exists(), "the skipped source stays");
    }

    #[test]
    fn replace_through_a_link_to_the_same_folder_keeps_the_file() {
        let root = dir();
        let a = root.path().join("a");
        fs::create_dir(&a).unwrap();
        fs::write(a.join("doc.txt"), "only copy").unwrap();
        let link = root.path().join("link");
        symlink(&a, &link).unwrap();
        let sources = [a.join("doc.txt")];
        move_into(&sources, &link, Conflict::Replace, &Job::default()).unwrap();
        assert_eq!(fs::read_to_string(a.join("doc.txt")).unwrap(), "only copy");
        copy_into(&sources, &link, Conflict::Replace, &Job::default()).unwrap();
        assert_eq!(fs::read_to_string(a.join("doc.txt")).unwrap(), "only copy");
    }

    #[test]
    fn replace_never_deletes_a_folder_that_holds_the_source() {
        let x = dir();
        let inner = x.path().join("foo/foo");
        fs::create_dir_all(&inner).unwrap();
        fs::write(x.path().join("foo/sibling"), "keep").unwrap();
        for operation in [copy_into, move_into] {
            let result = operation(
                std::slice::from_ref(&inner),
                x.path(),
                Conflict::Replace,
                &Job::default(),
            );
            assert!(matches!(result, Err(OpError::ReplacesParent(_))));
            assert!(inner.is_dir() && x.path().join("foo/sibling").is_file());
        }
    }
}
