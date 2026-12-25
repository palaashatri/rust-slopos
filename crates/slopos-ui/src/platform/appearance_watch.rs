use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The directory under the configuration home that holds the appearance.
const APP_DIR: &str = "slopos-i";
/// The file that holds the saved appearance id.
const APPEARANCE_FILE: &str = "appearance";
/// Size of an `inotify_event` header; the name follows it.
const EVENT_HEADER: usize = 16;
/// Events on the configuration home: the app directory appearing or going.
const CONFIG_MASK: u32 =
    libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_DELETE | libc::IN_MOVED_FROM;
/// Events on the app directory: the appearance file written or renamed in.
const APP_MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_CREATE
    | libc::IN_MOVED_TO
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_DELETE_SELF;

/// Watches the appearance file of one configuration home.
pub struct AppearanceWatch {
    fd: OwnedFd,
    config_home: PathBuf,
    config_wd: i32,
    app_wd: Option<i32>,
}

/// `$XDG_CONFIG_HOME` when it is absolute, otherwise `$HOME/.config`, as
/// `slopos_core::appearance::config_home` decides.
pub fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
}

impl AppearanceWatch {
    /// Start watching `config_home`, and its `slopos-i` directory when it
    /// exists. The configuration home must exist.
    pub fn new(config_home: PathBuf) -> io::Result<Self> {
        // SAFETY: inotify_init1 takes flags only and returns a new descriptor.
        let raw = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor was just returned by the kernel and is owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let config_wd = add_watch(raw, &config_home, CONFIG_MASK)?;
        let mut watch = Self {
            fd,
            config_home,
            config_wd,
            app_wd: None,
        };
        watch.arm_app_dir();
        Ok(watch)
    }

    /// The inotify descriptor, readable when an event is queued.
    pub fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    fn app_dir(&self) -> PathBuf {
        self.config_home.join(APP_DIR)
    }

    /// Watch the app directory if it exists and is not watched yet. Returns
    /// whether it was armed now, which means its file may be new to us.
    fn arm_app_dir(&mut self) -> bool {
        if self.app_wd.is_some() || !self.app_dir().is_dir() {
            return false;
        }
        match add_watch(self.fd.as_raw_fd(), &self.app_dir(), APP_MASK) {
            Ok(wd) => {
                self.app_wd = Some(wd);
                true
            }
            Err(_) => false,
        }
    }

    /// Reads the queued events without blocking. `Some(text)` when the
    /// appearance file may have changed, with its contents (`None` if it is
    /// gone); `None` when nothing relevant happened.
    pub fn read_changes(&mut self) -> io::Result<Option<Option<String>>> {
        let mut changed = false;
        let mut buffer = [0u8; 4096];
        loop {
            // SAFETY: reading into a local buffer from the owned non-blocking descriptor.
            let read = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if read < 0 {
                let error = io::Error::last_os_error();
                match error.kind() {
                    io::ErrorKind::WouldBlock => break,
                    io::ErrorKind::Interrupted => continue,
                    _ => return Err(error),
                }
            }
            if read == 0 {
                break;
            }
            changed |= self.apply_events(&buffer[..read as usize]);
        }
        if changed {
            let text = fs::read_to_string(self.app_dir().join(APPEARANCE_FILE)).ok();
            Ok(Some(text))
        } else {
            Ok(None)
        }
    }

    /// Handle the packed `inotify_event` records in `bytes`. Returns whether
    /// one of them concerns the appearance.
    fn apply_events(&mut self, mut bytes: &[u8]) -> bool {
        let mut changed = false;
        while bytes.len() >= EVENT_HEADER {
            let wd = i32::from_ne_bytes(word(bytes, 0));
            let mask = u32::from_ne_bytes(word(bytes, 4));
            let len = u32::from_ne_bytes(word(bytes, 12)) as usize;
            let end = (EVENT_HEADER + len).min(bytes.len());
            let name = bytes[EVENT_HEADER..end]
                .split(|byte| *byte == 0)
                .next()
                .unwrap_or_default();
            bytes = &bytes[end..];
            if mask & libc::IN_Q_OVERFLOW != 0 {
                changed = true;
            } else if mask & libc::IN_IGNORED != 0 {
                // The kernel dropped a watch: the app directory went away.
                if self.app_wd == Some(wd) {
                    self.app_wd = None;
                    changed = true;
                }
            } else if wd == self.config_wd && name == APP_DIR.as_bytes() {
                if mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                    changed |= self.arm_app_dir();
                }
                if mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
                    changed = true;
                }
            } else if self.app_wd == Some(wd) && name == APPEARANCE_FILE.as_bytes() {
                changed = true;
            }
        }
        changed
    }
}

/// Four bytes at `at` as a native-endian word. The caller checks the length.
fn word(bytes: &[u8], at: usize) -> [u8; 4] {
    let mut out = [0u8; 4];
    out.copy_from_slice(&bytes[at..at + 4]);
    out
}

/// Add `path` to the inotify instance `fd` with `mask`, returning its watch.
fn add_watch(fd: RawFd, path: &Path, mask: u32) -> io::Result<i32> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    // SAFETY: a valid descriptor and a NUL-terminated path that lives for the call.
    let wd = unsafe { libc::inotify_add_watch(fd, c_path.as_ptr(), mask) };
    if wd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(wd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "slopos-watch-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Waits up to `timeout` for the first reported change.
    fn next_change(watch: &mut AppearanceWatch, timeout: Duration) -> Option<Option<String>> {
        let deadline = Instant::now() + timeout;
        loop {
            let mut pfd = libc::pollfd {
                fd: watch.fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd in a local array.
            unsafe { libc::poll(&mut pfd, 1, 100) };
            if let Some(change) = watch.read_changes().unwrap() {
                return Some(change);
            }
            if Instant::now() >= deadline {
                return None;
            }
        }
    }

    #[test]
    fn a_renamed_appearance_file_is_reported_with_its_text() {
        let home = temp_home("rename");
        fs::create_dir_all(home.join("slopos-i")).unwrap();
        let mut watch = AppearanceWatch::new(home.clone()).unwrap();
        fs::write(home.join("slopos-i/appearance.tmp"), "graphite\n").unwrap();
        fs::rename(
            home.join("slopos-i/appearance.tmp"),
            home.join("slopos-i/appearance"),
        )
        .unwrap();
        assert_eq!(
            next_change(&mut watch, Duration::from_secs(5)),
            Some(Some("graphite\n".to_owned()))
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn other_files_in_the_directory_are_not_reported() {
        let home = temp_home("other");
        fs::create_dir_all(home.join("slopos-i")).unwrap();
        let mut watch = AppearanceWatch::new(home.clone()).unwrap();
        fs::write(home.join("slopos-i/wallpaper"), "x").unwrap();
        assert_eq!(next_change(&mut watch, Duration::from_millis(500)), None);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_directory_created_after_start_is_picked_up() {
        let home = temp_home("late");
        let mut watch = AppearanceWatch::new(home.clone()).unwrap();
        fs::create_dir_all(home.join("slopos-i")).unwrap();
        fs::write(home.join("slopos-i/appearance"), "oled\n").unwrap();
        assert_eq!(
            next_change(&mut watch, Duration::from_secs(5)),
            Some(Some("oled\n".to_owned()))
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_removed_directory_reports_no_saved_appearance() {
        let home = temp_home("removed");
        fs::create_dir_all(home.join("slopos-i")).unwrap();
        fs::write(home.join("slopos-i/appearance"), "modern-dark\n").unwrap();
        let mut watch = AppearanceWatch::new(home.clone()).unwrap();
        fs::remove_dir_all(home.join("slopos-i")).unwrap();
        assert_eq!(next_change(&mut watch, Duration::from_secs(5)), Some(None));
        let _ = fs::remove_dir_all(&home);
    }
}
