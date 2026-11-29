//! Removable volumes (P1 item 6), read from the kernel's mount table.
//!
//! A volume is a block-device mount under `/media/` or `/run/media/`, the
//! places udisks and the desktop mount removable media. Nothing is guessed:
//! when the mount table cannot be read the list is `None`, which the UI shows
//! as unavailable, and when it is read but holds no such mount the list is
//! empty, which is also shown as unavailable.
//!
//! The table is parsed as bytes. A mount point may hold non-UTF-8 bytes, and
//! one such mount elsewhere in the table must not hide the removable volumes.
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// The mount point, with its bytes preserved.
    pub mount: PathBuf,
    /// The mount point's last component, as the desktop shows it.
    pub label: String,
    pub fs_type: String,
}

const MOUNT_TABLE: &str = "/proc/self/mountinfo";
const MOUNT_ROOTS: [&[u8]; 2] = [b"/media/", b"/run/media/"];

/// Volumes mounted now, or `None` when the mount table is unavailable.
pub fn current() -> Option<Vec<Volume>> {
    std::fs::read(MOUNT_TABLE)
        .ok()
        .map(|bytes| parse_mountinfo(&bytes))
}

/// Parse `mountinfo` bytes (see proc(5)): `id parent maj:min root mount opts
/// [optional...] - fstype source superopts`.
pub fn parse_mountinfo(table: &[u8]) -> Vec<Volume> {
    let mut volumes: Vec<Volume> = Vec::new();
    for line in table.split(|&byte| byte == b'\n') {
        let Some((head, tail)) = split_once(line, b" - ") else {
            continue;
        };
        let head: Vec<&[u8]> = head.split(|&byte| byte == b' ').collect();
        let tail: Vec<&[u8]> = tail.split(|&byte| byte == b' ').collect();
        let (Some(mount_field), Some(fs_type), Some(source)) =
            (head.get(4), tail.first(), tail.get(1))
        else {
            continue;
        };
        let mount = PathBuf::from(OsString::from_vec(unescape(mount_field)));
        if !source.starts_with(b"/dev/") || !is_removable_mount(&mount) {
            continue;
        }
        if volumes.iter().any(|volume| volume.mount == mount) {
            continue;
        }
        let label = mount
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        volumes.push(Volume {
            mount,
            label,
            fs_type: String::from_utf8_lossy(fs_type).into_owned(),
        });
    }
    volumes.sort_by(|a, b| a.mount.cmp(&b.mount));
    volumes
}

fn split_once<'a>(line: &'a [u8], separator: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let at = line
        .windows(separator.len())
        .position(|window| window == separator)?;
    Some((&line[..at], &line[at + separator.len()..]))
}

/// True for a mount point strictly inside one of the removable-media roots.
fn is_removable_mount(mount: &Path) -> bool {
    let bytes = mount.as_os_str().as_bytes();
    MOUNT_ROOTS
        .iter()
        .any(|root| bytes.starts_with(root) && bytes.len() > root.len())
}

/// Undo the `\040`-style escapes mountinfo uses for spaces, tabs, newlines and
/// backslashes. A malformed escape is kept as written.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut index = 0;
    while index < field.len() {
        if field[index] == b'\\' && index + 4 <= field.len() {
            let digits = &field[index + 1..index + 4];
            if digits.iter().all(|digit| (b'0'..=b'7').contains(digit)) {
                let value = digits
                    .iter()
                    .fold(0u32, |acc, &d| acc * 8 + u32::from(d - b'0'));
                out.push(value as u8);
                index += 4;
                continue;
            }
        }
        out.push(field[index]);
        index += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
30 22 8:17 / /media/alice/USB\\040KEY rw,nosuid shared:9 - vfat /dev/sdb1 rw,fmask=0022
31 22 8:33 / /run/media/alice/CAMERA rw,nosuid - exfat /dev/sdc1 rw
32 22 0:44 / /media/tmpfs rw - tmpfs tmpfs rw
33 22 8:49 / /home/alice/mnt rw - ext4 /dev/sdd1 rw
34 22 8:65 / /run/media/alice/SHARE rw - cifs //server/share rw
35 22 8:17 / /media/alice/USB\\040KEY rw - vfat /dev/sdb1 rw
";

    #[test]
    fn lists_only_block_devices_mounted_under_the_media_roots() {
        let volumes = parse_mountinfo(TABLE.as_bytes());
        let mounts: Vec<&str> = volumes.iter().map(|v| v.mount.to_str().unwrap()).collect();
        assert_eq!(
            mounts,
            ["/media/alice/USB KEY", "/run/media/alice/CAMERA"],
            "root, /home, a network share and a tmpfs are not removable volumes"
        );
    }

    #[test]
    fn escapes_labels_and_filesystem_types_are_read() {
        let volumes = parse_mountinfo(TABLE.as_bytes());
        assert_eq!(volumes[0].label, "USB KEY");
        assert_eq!(volumes[0].fs_type, "vfat");
        assert_eq!(volumes[1].fs_type, "exfat");
    }

    #[test]
    fn a_table_without_removable_media_gives_no_volumes() {
        assert!(parse_mountinfo(b"22 1 8:1 / / rw - ext4 /dev/sda1 rw\n").is_empty());
        assert!(parse_mountinfo(b"").is_empty());
        assert!(parse_mountinfo(b"garbage line without separator\n").is_empty());
    }

    #[test]
    fn a_root_directory_alone_is_not_a_volume() {
        assert!(parse_mountinfo(b"30 22 8:17 / /media/ rw - vfat /dev/sdb1 rw\n").is_empty());
    }

    #[test]
    fn a_non_utf8_mount_elsewhere_does_not_hide_removable_volumes() {
        let mut table = b"40 22 8:9 / /mnt/bad\xff rw - ext4 /dev/sde1 rw\n".to_vec();
        table.extend_from_slice(TABLE.as_bytes());
        let volumes = parse_mountinfo(&table);
        assert_eq!(volumes.len(), 2, "the removable volumes are still listed");
    }

    #[test]
    fn a_non_utf8_removable_mount_keeps_its_exact_bytes() {
        let table = b"41 22 8:17 / /media/alice/KEY\\040\xff rw - vfat /dev/sdb1 rw\n";
        let volumes = parse_mountinfo(table);
        assert_eq!(volumes.len(), 1);
        assert_eq!(
            volumes[0].mount.as_os_str().as_bytes(),
            b"/media/alice/KEY \xff"
        );
    }

    #[test]
    fn unescape_handles_octal_and_leaves_malformed_escapes_alone() {
        assert_eq!(unescape(b"a\\040b"), b"a b");
        assert_eq!(unescape(b"tab\\011x"), b"tab\tx");
        assert_eq!(unescape(b"trail\\04"), b"trail\\04");
        assert_eq!(unescape(b"bad\\9999"), b"bad\\9999");
        assert_eq!(unescape(b"plain"), b"plain");
    }
}
