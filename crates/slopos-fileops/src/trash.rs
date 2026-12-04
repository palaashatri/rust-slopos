//! freedesktop.org Trash specification 1.0: move to Trash, list, restore,
//! and empty.
//!
//! Listing, restoring and emptying cover the home trash and the
//! `$topdir/.Trash-$uid` of every mounted volume that has one.
//!
//! Items on the home filesystem go to `$XDG_DATA_HOME/Trash`. Items on
//! another filesystem go to that volume's `$topdir/.Trash-$uid` (created
//! 0700, refused if it is a symlink or not ours), because moving them home
//! would be a slow copy. The `.trashinfo` file is created exclusively first
//! and removed again if the move fails, so no item is ever lost or
//! described twice.

use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::ops::{delete_permanently, rename_no_replace, OpError, OpResult};

/// Tests that change `XDG_DATA_HOME` (process-wide) hold this lock. Other
/// crates' tests that touch the Trash take it too, so it is public.
#[doc(hidden)]
pub static TEST_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashItem {
    /// Name inside `files/` and `info/`.
    pub id: String,
    /// The trash directory that holds it.
    pub trash: PathBuf,
    /// Where it came from.
    pub original: PathBuf,
    /// `DeletionDate` as written (local time, `YYYY-MM-DDThh:mm:ss`).
    pub deleted: String,
}

impl TrashItem {
    pub fn file(&self) -> PathBuf {
        self.trash.join("files").join(&self.id)
    }

    fn info(&self) -> PathBuf {
        self.trash
            .join("info")
            .join(format!("{}.trashinfo", self.id))
    }
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> OpError + '_ {
    move |source| OpError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// The home trash directory.
pub fn home_trash() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("Trash")
}

fn ensure_trash(trash: &Path) -> io::Result<()> {
    for sub in ["files", "info"] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(trash.join(sub))?;
    }
    Ok(())
}

/// Percent-encode a path for `Path=` (RFC 2396 escaping, `/` kept).
fn encode(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::new();
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~!*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn decode(text: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// Local time as `YYYY-MM-DDThh:mm:ss`.
fn local_timestamp() -> String {
    // SAFETY: time() and localtime_r() with valid pointers.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// The mount point of the filesystem holding `path` (walk up while the
/// device stays the same).
fn mount_root(path: &Path) -> io::Result<PathBuf> {
    let device = fs::symlink_metadata(path)?.dev();
    let mut root = path.to_path_buf();
    while let Some(parent) = root.parent() {
        if fs::metadata(parent)?.dev() != device {
            break;
        }
        root = parent.to_path_buf();
    }
    Ok(root)
}

/// The trash directory for `path`, and the `Path=` value to record.
fn trash_for(path: &Path) -> OpResult<(PathBuf, String)> {
    let home = home_trash();
    let home_base = home.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(home_base).map_err(io_error(home_base))?;
    let item_device = fs::symlink_metadata(path).map_err(io_error(path))?.dev();
    let home_device = fs::metadata(home_base).map_err(io_error(home_base))?.dev();
    if item_device == home_device {
        return Ok((home, encode(path)));
    }
    let top = mount_root(path).map_err(io_error(path))?;
    // SAFETY: getuid() has no preconditions.
    let uid = unsafe { libc::getuid() };
    let trash = top.join(format!(".Trash-{uid}"));
    match fs::symlink_metadata(&trash) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != uid => {
            return Err(OpError::Io {
                path: trash,
                source: io::Error::new(io::ErrorKind::PermissionDenied, "unsafe trash directory"),
            });
        }
        _ => {}
    }
    let relative = path.strip_prefix(&top).unwrap_or(path);
    Ok((trash, encode(relative)))
}

/// Move `path` to the Trash. Returns the new trash item.
pub fn trash(path: &Path) -> OpResult<TrashItem> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(io_error(path))?.join(path)
    };
    let (trash_dir, recorded) = trash_for(&path)?;
    ensure_trash(&trash_dir).map_err(io_error(&trash_dir))?;
    let base = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".into());
    let deleted = local_timestamp();
    for n in 1..10_000 {
        let id = if n == 1 {
            base.clone()
        } else {
            format!("{base}.{n}")
        };
        let info_path = trash_dir.join("info").join(format!("{id}.trashinfo"));
        let mut info = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&info_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(&info_path)(error)),
        };
        let content = format!("[Trash Info]\nPath={recorded}\nDeletionDate={deleted}\n");
        if let Err(error) = info
            .write_all(content.as_bytes())
            .and_then(|()| info.sync_all())
        {
            let _ = fs::remove_file(&info_path);
            return Err(io_error(&info_path)(error));
        }
        let target = trash_dir.join("files").join(&id);
        match rename_no_replace(&path, &target) {
            Ok(()) => {
                return Ok(TrashItem {
                    id,
                    trash: trash_dir,
                    original: path,
                    deleted,
                })
            }
            Err(error) => {
                let _ = fs::remove_file(&info_path);
                if error.raw_os_error() == Some(libc::EEXIST) {
                    // A stray file without info: try the next name.
                    continue;
                }
                return Err(io_error(&path)(error));
            }
        }
    }
    Err(OpError::Exists(path))
}

/// Filesystems whose metadata calls can block for a long time when the
/// server is gone. Their trash is not probed: the desktop asks on its event
/// thread, and a hard-mounted share must not freeze it.
const NETWORK_FILESYSTEMS: &[&[u8]] = &[
    b"nfs",
    b"nfs4",
    b"cifs",
    b"smb3",
    b"smbfs",
    b"afs",
    b"ceph",
    b"glusterfs",
    b"9p",
    b"ncpfs",
    b"davfs",
];

fn is_network_filesystem(kind: &[u8]) -> bool {
    kind.starts_with(b"fuse.") && !kind.starts_with(b"fuse.fuseblk")
        || NETWORK_FILESYSTEMS.contains(&kind)
}

/// The local mount points in `/proc/self/mountinfo` content (field 5, with
/// the kernel's octal escapes decoded). Read as bytes: a mount point need
/// not be UTF-8, and one odd name must not hide every other volume.
fn parse_mount_points(text: &[u8]) -> Vec<PathBuf> {
    text.split(|&b| b == b'\n')
        .filter_map(|line| {
            let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
            let raw = *fields.get(4)?;
            // After the optional fields a lone "-" comes, then the type.
            let dash = fields.iter().position(|f| *f == b"-")?;
            if is_network_filesystem(fields.get(dash + 1)?) {
                return None;
            }
            Some(decode_mount_point(raw))
        })
        .collect()
}

fn decode_mount_point(bytes: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = (bytes[i] == b'\\')
            .then(|| bytes.get(i + 1..i + 4))
            .flatten()
            .filter(|d| d.iter().all(|c| (b'0'..=b'7').contains(c)))
            .map(|d| d.iter().fold(0u32, |n, c| n * 8 + u32::from(c - b'0')));
        match octal {
            Some(value) if value <= 0xff => {
                out.push(value as u8);
                i += 4;
            }
            _ => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// The per-volume trash directories (`$topdir/.Trash-$uid`) that exist under
/// `mounts` and are safe to use: a real directory, not a link, owned by
/// `uid`. The same rule `trash_for` applies when it writes one.
fn volume_trashes(mounts: &[PathBuf], uid: u32) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for mount in mounts {
        let trash = mount.join(format!(".Trash-{uid}"));
        let safe = fs::symlink_metadata(&trash)
            .map(|meta| meta.is_dir() && !meta.file_type().is_symlink() && meta.uid() == uid)
            .unwrap_or(false)
            // `files` and `info` on a removable volume could be links into
            // the home directory; listing or emptying must never follow them.
            && ["files", "info", "expunged"].iter().all(|sub| {
                fs::symlink_metadata(trash.join(sub))
                    .map(|meta| meta.is_dir() && !meta.file_type().is_symlink())
                    .unwrap_or(true)
            });
        if safe && !found.contains(&trash) {
            found.push(trash);
        }
    }
    found
}

/// Every trash directory this user has: the home trash first, then the
/// per-volume ones on the mounted filesystems.
pub fn trash_dirs() -> Vec<PathBuf> {
    let mounts = fs::read("/proc/self/mountinfo")
        .map(|text| parse_mount_points(&text))
        .unwrap_or_default();
    // SAFETY: getuid() has no preconditions.
    let uid = unsafe { libc::getuid() };
    dirs_from(home_trash(), &mounts, uid)
}

fn dirs_from(home: PathBuf, mounts: &[PathBuf], uid: u32) -> Vec<PathBuf> {
    let mut dirs = vec![home];
    for trash in volume_trashes(mounts, uid) {
        if !dirs.contains(&trash) {
            dirs.push(trash);
        }
    }
    dirs
}

/// Items in the home trash and in the per-volume trash of every mounted
/// volume, newest first. Entries whose file is missing are skipped;
/// malformed info files are ignored.
pub fn list() -> Vec<TrashItem> {
    list_dirs(&trash_dirs())
}

fn list_dirs(dirs: &[PathBuf]) -> Vec<TrashItem> {
    let mut items: Vec<TrashItem> = dirs.iter().flat_map(|dir| list_in(dir)).collect();
    items.sort_by(|a, b| {
        b.deleted
            .cmp(&a.deleted)
            .then_with(|| a.trash.cmp(&b.trash))
            .then_with(|| a.id.cmp(&b.id))
    });
    items
}

/// Whether any trash directory holds an item.
pub fn has_items() -> bool {
    trash_dirs().iter().any(|dir| {
        fs::read_dir(dir.join("files"))
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
    })
}

fn list_in(trash_dir: &Path) -> Vec<TrashItem> {
    let Ok(entries) = fs::read_dir(trash_dir.join("info")) else {
        return Vec::new();
    };
    let mut items: Vec<TrashItem> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".trashinfo")?.to_owned();
            let content = fs::read_to_string(entry.path()).ok()?;
            if !content.lines().any(|line| line.trim() == "[Trash Info]") {
                return None;
            }
            let field = |key: &str| {
                content
                    .lines()
                    .find_map(|line| line.strip_prefix(key).map(str::to_owned))
            };
            let recorded = decode(&field("Path=")?);
            let original = if recorded.is_absolute() {
                recorded
            } else {
                trash_dir.parent()?.join(recorded)
            };
            let item = TrashItem {
                id,
                trash: trash_dir.to_path_buf(),
                original,
                deleted: field("DeletionDate=").unwrap_or_default(),
            };
            fs::symlink_metadata(item.file()).is_ok().then_some(item)
        })
        .collect();
    items.sort_by(|a, b| b.deleted.cmp(&a.deleted).then_with(|| a.id.cmp(&b.id)));
    items
}

/// Put an item back where it came from. Fails, changing nothing, when
/// something now exists there.
pub fn restore(item: &TrashItem) -> OpResult<PathBuf> {
    if let Some(parent) = item.original.parent() {
        fs::create_dir_all(parent).map_err(io_error(parent))?;
    }
    match rename_no_replace(&item.file(), &item.original) {
        Ok(()) => {
            let _ = fs::remove_file(item.info());
            Ok(item.original.clone())
        }
        Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {
            Err(OpError::Exists(item.original.clone()))
        }
        Err(error) => Err(io_error(&item.original)(error)),
    }
}

/// Permanently delete one trashed item.
pub fn erase(item: &TrashItem) -> OpResult<()> {
    delete_permanently(&item.file())?;
    let _ = fs::remove_file(item.info());
    Ok(())
}

/// Permanently delete everything in every trash directory, per-volume ones
/// included. Returns how many items. A failure stops at that item.
pub fn empty() -> OpResult<usize> {
    empty_dirs(&trash_dirs())
}

fn empty_dirs(dirs: &[PathBuf]) -> OpResult<usize> {
    let items = list_dirs(dirs);
    for item in &items {
        erase(item)?;
    }
    // What the listing could not see (a payload with no info file, an info
    // file for nothing, the `expunged` leftovers) is trash too.
    for dir in dirs {
        for sub in ["files", "info", "expunged"] {
            let Ok(entries) = fs::read_dir(dir.join(sub)) else {
                continue;
            };
            for entry in entries.flatten() {
                delete_permanently(&entry.path())?;
            }
        }
    }
    Ok(items.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    static ENV: &std::sync::Mutex<()> = &TEST_ENV;

    #[test]
    fn trash_list_restore_and_empty_round_trip() {
        let _guard = ENV.lock().unwrap_or_else(|p| p.into_inner());
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_DATA_HOME", home.path().join("data"));
        let docs = home.path().join("docs");
        fs::create_dir(&docs).unwrap();
        let file = docs.join("report 100%.txt");
        fs::write(&file, b"r").unwrap();
        let item = trash(&file).unwrap();
        assert!(!file.exists());
        assert_eq!(item.id, "report 100%.txt");
        let info = fs::read_to_string(item.info()).unwrap();
        assert!(info.contains("Path=") && info.contains("report%20100%25.txt"));
        // Same name again gets a distinct id.
        fs::write(&file, b"r2").unwrap();
        let second = trash(&file).unwrap();
        assert_eq!(second.id, "report 100%.txt.2");
        let home_only = [home_trash()];
        let listed = list_dirs(&home_only);
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|i| i.original == file));
        // Restore refuses to overwrite, then succeeds once the name is free.
        fs::write(&file, b"occupied").unwrap();
        assert!(matches!(restore(&item), Err(OpError::Exists(_))));
        assert_eq!(fs::read(&file).unwrap(), b"occupied");
        fs::remove_file(&file).unwrap();
        assert_eq!(restore(&item).unwrap(), file);
        assert_eq!(fs::read(&file).unwrap(), b"r");
        assert_eq!(empty_dirs(&home_only).unwrap(), 1);
        assert!(list_dirs(&home_only).is_empty());
        assert!(fs::read_dir(home_trash().join("files"))
            .unwrap()
            .next()
            .is_none());
        std::env::remove_var("XDG_DATA_HOME");
    }

    #[test]
    fn folders_and_symlinks_are_trashed_without_following() {
        let _guard = ENV.lock().unwrap_or_else(|p| p.into_inner());
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_DATA_HOME", home.path().join("data"));
        let target = home.path().join("precious");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), b"k").unwrap();
        let link = home.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let item = trash(&link).unwrap();
        assert!(fs::symlink_metadata(item.file())
            .unwrap()
            .file_type()
            .is_symlink());
        erase(&item).unwrap();
        assert_eq!(fs::read(target.join("keep")).unwrap(), b"k");
        let folder = trash(&target).unwrap();
        assert!(folder.file().join("keep").exists());
        std::env::remove_var("XDG_DATA_HOME");
    }

    #[test]
    fn missing_items_and_malformed_info_are_handled() {
        let _guard = ENV.lock().unwrap_or_else(|p| p.into_inner());
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_DATA_HOME", home.path().join("data"));
        assert!(matches!(
            trash(&home.path().join("nope")),
            Err(OpError::Io { .. })
        ));
        ensure_trash(&home_trash()).unwrap();
        fs::write(home_trash().join("info/bad.trashinfo"), "garbage").unwrap();
        fs::write(
            home_trash().join("info/orphan.trashinfo"),
            "[Trash Info]\nPath=/x\n",
        )
        .unwrap();
        assert!(list_dirs(&[home_trash()]).is_empty());
        std::env::remove_var("XDG_DATA_HOME");
    }

    #[test]
    fn percent_encoding_round_trips_arbitrary_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let raw = std::ffi::OsStr::from_bytes(b"/tmp/a b/\xff%z\n");
        let path = Path::new(raw);
        assert_eq!(decode(&encode(path)), path);
        assert_eq!(decode("%zz%4"), Path::new("%zz%4"));
    }
    /// A trash directory with one item whose info says `Path=relative`.
    fn volume_with_item(root: &Path, uid: u32, name: &str, deleted: &str) -> PathBuf {
        let trash = root.join(format!(".Trash-{uid}"));
        ensure_trash(&trash).unwrap();
        fs::write(trash.join("files").join(name), b"x").unwrap();
        fs::write(
            trash.join("info").join(format!("{name}.trashinfo")),
            format!("[Trash Info]\nPath=docs/{name}\nDeletionDate={deleted}\n"),
        )
        .unwrap();
        trash
    }

    #[test]
    fn mount_points_are_read_and_their_escapes_decoded() {
        let text = b"36 35 98:0 / /mnt/usb\\040stick rw - vfat /dev/sdb1 rw\n\
                     37 35 98:1 / /data rw shared:1 - ext4 /dev/sdc1 rw\n";
        assert_eq!(
            parse_mount_points(text),
            vec![PathBuf::from("/mnt/usb stick"), PathBuf::from("/data")]
        );
        assert!(parse_mount_points(b"garbage\n\n").is_empty());
    }

    #[test]
    fn a_non_utf8_mount_point_does_not_hide_the_other_volumes() {
        use std::os::unix::ffi::OsStrExt;
        let mut text = b"40 35 8:1 / /mnt/\xff\xfe rw - ext4 /dev/sdd1 rw\n".to_vec();
        text.extend_from_slice(b"41 35 8:2 / /data rw - ext4 /dev/sde1 rw\n");
        let mounts = parse_mount_points(&text);
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0].as_os_str().as_bytes(), b"/mnt/\xff\xfe");
        assert_eq!(mounts[1], PathBuf::from("/data"));
    }

    #[test]
    fn network_mounts_are_not_probed_for_a_trash() {
        let text = b"50 35 0:40 / /mnt/nas rw - nfs4 server:/x rw\n\
                     51 35 0:41 / /mnt/win rw - cifs //s/x rw\n\
                     52 35 0:42 / /mnt/ssh rw - fuse.sshfs u@h:/ rw\n\
                     53 35 8:3 / /mnt/usb rw - vfat /dev/sdb1 rw\n\
                     54 35 8:4 / /mnt/ntfs rw - fuseblk /dev/sdb2 rw\n";
        assert_eq!(
            parse_mount_points(text),
            vec![PathBuf::from("/mnt/usb"), PathBuf::from("/mnt/ntfs")]
        );
    }

    #[test]
    fn a_volume_trash_whose_subdirectory_is_a_link_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let uid = unsafe { libc::getuid() };
        let usb = dir.path().join("usb");
        let home_like = dir.path().join("home-files");
        fs::create_dir_all(&usb).unwrap();
        fs::create_dir(&home_like).unwrap();
        fs::write(home_like.join("precious"), b"keep").unwrap();
        let trash = usb.join(format!(".Trash-{uid}"));
        fs::create_dir(&trash).unwrap();
        std::os::unix::fs::symlink(&home_like, trash.join("files")).unwrap();
        fs::create_dir(trash.join("info")).unwrap();
        assert!(volume_trashes(std::slice::from_ref(&usb), uid).is_empty());
        assert_eq!(empty_dirs(&volume_trashes(&[usb], uid)).unwrap(), 0);
        assert!(home_like.join("precious").exists());
    }

    #[test]
    fn emptying_also_clears_entries_the_listing_cannot_see() {
        let dir = tempfile::tempdir().unwrap();
        let trash_dir = dir.path().join("Trash");
        ensure_trash(&trash_dir).unwrap();
        fs::write(trash_dir.join("files/orphan.txt"), b"x").unwrap();
        fs::create_dir(trash_dir.join("files/orphan-dir")).unwrap();
        fs::write(
            trash_dir.join("info/stale.trashinfo"),
            "[Trash Info]\nPath=/x\n",
        )
        .unwrap();
        fs::create_dir(trash_dir.join("expunged")).unwrap();
        fs::write(trash_dir.join("expunged/old"), b"x").unwrap();
        let dirs = [trash_dir.clone()];
        assert_eq!(empty_dirs(&dirs).unwrap(), 0, "nothing was listed");
        for sub in ["files", "info", "expunged"] {
            assert!(
                fs::read_dir(trash_dir.join(sub)).unwrap().next().is_none(),
                "{sub} is empty"
            );
        }
    }

    #[test]
    fn only_a_safe_per_volume_trash_of_this_user_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let uid = unsafe { libc::getuid() };
        let ours = dir.path().join("ours");
        let linked = dir.path().join("linked");
        let none = dir.path().join("none");
        for d in [&ours, &linked, &none] {
            fs::create_dir(d).unwrap();
        }
        volume_with_item(&ours, uid, "a.txt", "2026-01-01T00:00:00");
        // A link named .Trash-$uid is refused, as the writer refuses it.
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, linked.join(format!(".Trash-{uid}"))).unwrap();
        let mounts = vec![ours.clone(), linked, none, ours.clone()];
        assert_eq!(
            volume_trashes(&mounts, uid),
            vec![ours.join(format!(".Trash-{uid}"))],
            "one entry, once"
        );
        // Another user's directory is not ours to list.
        assert!(volume_trashes(&mounts, uid.wrapping_add(1)).is_empty());
    }

    #[test]
    fn listing_and_emptying_cover_the_home_and_volume_trashes() {
        let _guard = ENV.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let uid = unsafe { libc::getuid() };
        std::env::set_var("XDG_DATA_HOME", dir.path().join("data"));
        let docs = dir.path().join("docs");
        fs::create_dir(&docs).unwrap();
        fs::write(docs.join("home.txt"), b"h").unwrap();
        trash(&docs.join("home.txt")).unwrap();
        let usb = dir.path().join("usb");
        fs::create_dir(&usb).unwrap();
        let usb_trash = volume_with_item(&usb, uid, "usb.txt", "2999-01-01T00:00:00");
        let dirs = dirs_from(home_trash(), std::slice::from_ref(&usb), uid);
        assert_eq!(dirs, vec![home_trash(), usb_trash.clone()]);
        let items = list_dirs(&dirs);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "usb.txt", "newest first across volumes");
        // The volume item's recorded path is relative to its volume.
        assert_eq!(items[0].original, usb.join("docs/usb.txt"));
        assert_eq!(empty_dirs(&dirs).unwrap(), 2);
        assert!(list_dirs(&dirs).is_empty());
        assert!(fs::read_dir(usb_trash.join("files"))
            .unwrap()
            .next()
            .is_none());
        std::env::remove_var("XDG_DATA_HOME");
    }

    #[test]
    fn a_volume_item_restores_to_its_place_on_that_volume() {
        let dir = tempfile::tempdir().unwrap();
        let uid = unsafe { libc::getuid() };
        let usb = dir.path().join("usb");
        fs::create_dir(&usb).unwrap();
        volume_with_item(&usb, uid, "back.txt", "2026-01-01T00:00:00");
        let items = list_dirs(&volume_trashes(std::slice::from_ref(&usb), uid));
        assert_eq!(items.len(), 1);
        let restored = restore(&items[0]).unwrap();
        assert_eq!(restored, usb.join("docs/back.txt"));
        assert!(restored.exists());
        assert!(list_dirs(&volume_trashes(&[usb], uid)).is_empty());
    }
    #[test]
    fn emptying_removes_links_without_following_them() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("precious.txt"), "keep me").unwrap();
        let trash_dir = dir.path().join("Trash");
        ensure_trash(&trash_dir).unwrap();
        std::os::unix::fs::symlink(&outside, trash_dir.join("files/link")).unwrap();
        fs::write(
            trash_dir.join("info/link.trashinfo"),
            "[Trash Info]\nPath=/somewhere/link\nDeletionDate=2026-01-01T00:00:00\n",
        )
        .unwrap();
        assert_eq!(empty_dirs(std::slice::from_ref(&trash_dir)).unwrap(), 1);
        assert!(fs::read_dir(trash_dir.join("files"))
            .unwrap()
            .next()
            .is_none());
        assert!(outside.join("precious.txt").exists(), "the target survived");
    }
}
