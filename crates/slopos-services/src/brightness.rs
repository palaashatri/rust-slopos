use std::{
    fs, io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use slopos_core::capability::Availability;
use thiserror::Error;
use tokio::{
    sync::{mpsc, Mutex},
    time::timeout,
};
use zbus::{Connection, Proxy};

const LOGIN1: &str = "org.freedesktop.login1";
const LOGIN1_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_MANAGER: &str = "org.freedesktop.login1.Manager";
const LOGIN1_SESSION: &str = "org.freedesktop.login1.Session";
const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrightnessDevice {
    pub name: String,
    pub current: u32,
    pub minimum: u32,
    pub maximum: u32,
}

impl BrightnessDevice {
    pub fn percent(&self) -> u8 {
        let range = u64::from(self.maximum - self.minimum);
        if range == 0 {
            return 0;
        }
        (u64::from(self.current.saturating_sub(self.minimum)) * 100 / range) as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrightnessSnapshot {
    pub revision: u64,
    pub availability: Availability,
    pub devices: Vec<BrightnessDevice>,
}

pub struct BrightnessEventStream {
    receiver: mpsc::Receiver<Result<BrightnessSnapshot, BrightnessError>>,
    // The watcher thread polls this pipe's read end. Dropping the write end
    // wakes it, and it exits.
    stop: Option<OwnedFd>,
}

impl BrightnessEventStream {
    pub async fn next(&mut self) -> Option<Result<BrightnessSnapshot, BrightnessError>> {
        self.receiver.recv().await
    }

    pub async fn close(mut self) {
        self.receiver.close();
        self.stop.take();
    }
}

#[derive(Debug, Error)]
pub enum BrightnessError {
    #[error("brightness operation timed out")]
    Timeout,
    #[error("brightness device is unavailable: {0}")]
    DeviceUnavailable(String),
    #[error("brightness value is outside the device range")]
    OutOfRange,
    #[error("brightness device data is invalid: {0}")]
    InvalidDevice(String),
    #[error("logind denied the brightness change: {0}")]
    PermissionDenied(String),
    #[error("logind is unavailable: {0}")]
    Service(String),
    #[error("brightness I/O failed: {0}")]
    Io(#[from] io::Error),
}

impl BrightnessError {
    pub fn availability(&self) -> Availability {
        match self {
            Self::DeviceUnavailable(_) => Availability::UnsupportedHardware,
            Self::PermissionDenied(_) => Availability::PermissionDenied,
            Self::Service(_) => Availability::MissingService,
            Self::Timeout | Self::OutOfRange | Self::InvalidDevice(_) | Self::Io(_) => {
                Availability::Failed
            }
        }
    }
}

#[derive(Clone)]
pub struct BrightnessClient {
    root: PathBuf,
    revision: Arc<AtomicU64>,
    mutation_lock: Arc<Mutex<()>>,
}

impl Default for BrightnessClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BrightnessClient {
    pub fn new() -> Self {
        Self::with_root("/sys/class/backlight")
    }

    fn with_root(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            revision: Arc::new(AtomicU64::new(0)),
            mutation_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn snapshot(&self) -> Result<BrightnessSnapshot, BrightnessError> {
        let devices = read_devices(&self.root)?;
        let availability = if devices.is_empty() {
            Availability::UnsupportedHardware
        } else {
            Availability::Available
        };
        Ok(BrightnessSnapshot {
            revision: self.revision.fetch_add(1, Ordering::Relaxed) + 1,
            availability,
            devices,
        })
    }

    /// Snapshots as the backlight changes: a device appearing or going away, or
    /// its brightness files being written. Waits on inotify and a stop pipe; it
    /// does not poll. A snapshot is sent only when the devices changed.
    pub fn watch(&self) -> BrightnessEventStream {
        let (sender, receiver) = mpsc::channel(4);
        let client = self.clone();
        let failure = sender.clone();
        let stop = match pipe_read_write() {
            Ok((read, write)) => {
                let spawned = std::thread::Builder::new()
                    .name("slopos-brightness-watch".into())
                    .spawn(move || watch_changes(client, sender, read));
                if let Err(error) = spawned {
                    let _ = failure.try_send(Err(BrightnessError::DeviceUnavailable(format!(
                        "could not start the watcher: {error}"
                    ))));
                }
                Some(write)
            }
            Err(error) => {
                let _ = failure.try_send(Err(BrightnessError::DeviceUnavailable(format!(
                    "could not open the watcher's stop pipe: {error}"
                ))));
                None
            }
        };
        BrightnessEventStream { receiver, stop }
    }

    pub async fn set(&self, name: &str, value: u32) -> Result<BrightnessSnapshot, BrightnessError> {
        let _guard = self.mutation_lock.lock().await;
        let device = read_devices(&self.root)?
            .into_iter()
            .find(|device| device.name == name)
            .ok_or_else(|| BrightnessError::DeviceUnavailable(name.to_owned()))?;
        if value < device.minimum || value > device.maximum {
            return Err(BrightnessError::OutOfRange);
        }

        timeout(OPERATION_TIMEOUT, async {
            let connection = Connection::system()
                .await
                .map_err(|error| BrightnessError::Service(error.to_string()))?;
            let manager = Proxy::new(&connection, LOGIN1, LOGIN1_PATH, LOGIN1_MANAGER)
                .await
                .map_err(|error| BrightnessError::Service(error.to_string()))?;
            let session: zbus::zvariant::OwnedObjectPath = manager
                .call("GetSessionByPID", &(std::process::id()))
                .await
                .map_err(|error| map_dbus_error(error.to_string()))?;
            let session_proxy = Proxy::new(&connection, LOGIN1, session, LOGIN1_SESSION)
                .await
                .map_err(|error| BrightnessError::Service(error.to_string()))?;
            session_proxy
                .call::<_, _, ()>("SetBrightness", &("backlight", name, value))
                .await
                .map_err(|error| map_dbus_error(error.to_string()))?;

            let updated = read_devices(&self.root)?
                .into_iter()
                .find(|item| item.name == name)
                .ok_or_else(|| BrightnessError::DeviceUnavailable(name.to_owned()))?;
            if updated.current != value {
                return Err(BrightnessError::InvalidDevice(format!(
                    "read-back for {name} was {}, requested {value}",
                    updated.current
                )));
            }
            self.snapshot()
        })
        .await
        .map_err(|_| BrightnessError::Timeout)?
    }

    pub async fn adjust(
        &self,
        name: &str,
        delta: i32,
    ) -> Result<BrightnessSnapshot, BrightnessError> {
        let device = read_devices(&self.root)?
            .into_iter()
            .find(|device| device.name == name)
            .ok_or_else(|| BrightnessError::DeviceUnavailable(name.to_owned()))?;
        let value = (i64::from(device.current) + i64::from(delta))
            .clamp(i64::from(device.minimum), i64::from(device.maximum)) as u32;
        self.set(name, value).await
    }
}

/// Inotify flags for the backlight directory and for each device's files.
const DIRECTORY_EVENTS: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;
const FILE_EVENTS: u32 = libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_CLOSE_WRITE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;
/// The files whose change means the brightness changed. `actual_brightness`
/// is the one the kernel notifies when the level moves without a write.
const DEVICE_FILES: [&str; 4] = [
    "brightness",
    "actual_brightness",
    "max_brightness",
    "min_brightness",
];

/// The watcher thread: watch, read the snapshot, send it if it changed, then
/// block until something changes or the stop pipe closes.
fn watch_changes(
    client: BrightnessClient,
    sender: mpsc::Sender<Result<BrightnessSnapshot, BrightnessError>>,
    stop: OwnedFd,
) {
    let inotify = match inotify_init() {
        Ok(inotify) => inotify,
        Err(error) => {
            let _ = sender.blocking_send(Err(BrightnessError::DeviceUnavailable(format!(
                "inotify is unavailable: {error}"
            ))));
            return;
        }
    };
    let mut previous: Option<Vec<BrightnessDevice>> = None;
    loop {
        // Watch first, then read: a change made while reading wakes the next wait.
        add_watches(&inotify, &client.root);
        let result = client.snapshot();
        let send = match &result {
            Ok(snapshot) if previous.as_ref() != Some(&snapshot.devices) => {
                previous = Some(snapshot.devices.clone());
                true
            }
            Ok(_) => false,
            Err(_) => {
                previous = None;
                true
            }
        };
        if send && sender.blocking_send(result).is_err() {
            break;
        }
        match wait_for_change(&inotify, &stop) {
            Ok(true) => drain(&inotify),
            Ok(false) | Err(_) => break,
        }
    }
}

/// Add inotify watches for the backlight root, its parent (to see the root
/// appear or go) and each device's files. Watches a path that is missing are
/// skipped; the next pass adds them.
fn add_watches(inotify: &OwnedFd, root: &Path) {
    if let Some(parent) = root.parent() {
        add_watch(inotify, parent, DIRECTORY_EVENTS);
    }
    if !root.is_dir() {
        return;
    }
    add_watch(inotify, root, DIRECTORY_EVENTS);
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let device = entry.path();
        if !device.is_dir() {
            continue;
        }
        for name in DEVICE_FILES {
            let file = device.join(name);
            if file.exists() {
                add_watch(inotify, &file, FILE_EVENTS);
            }
        }
    }
}

fn add_watch(inotify: &OwnedFd, path: &Path, mask: u32) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: the descriptor is a live inotify instance and the path is a
    // NUL-terminated string that outlives the call.
    unsafe {
        libc::inotify_add_watch(inotify.as_raw_fd(), c_path.as_ptr(), mask);
    }
}

/// Block until the inotify instance has events (`Ok(true)`) or the stop pipe
/// closed (`Ok(false)`).
fn wait_for_change(inotify: &OwnedFd, stop: &OwnedFd) -> io::Result<bool> {
    let mut fds = [
        libc::pollfd {
            fd: inotify.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stop.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: `fds` is a valid array of two pollfd entries for the call.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if fds[1].revents != 0 {
            return Ok(false);
        }
        if fds[0].revents != 0 {
            return Ok(true);
        }
    }
}

/// Read and discard the queued inotify events; the snapshot is read again anyway.
fn drain(inotify: &OwnedFd) {
    let mut buffer = [0u8; 4096];
    // SAFETY: the buffer is valid for its length, and the descriptor is live.
    unsafe {
        libc::read(
            inotify.as_raw_fd(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        );
    }
}

fn inotify_init() -> io::Result<OwnedFd> {
    // SAFETY: inotify_init1 returns a new descriptor or -1.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new and owned only here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn pipe_read_write() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors are new and owned only here.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn read_devices(root: &Path) -> Result<Vec<BrightnessDevice>, BrightnessError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut devices = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| BrightnessError::InvalidDevice("non-UTF-8 backlight name".to_owned()))?;
        if name.is_empty() || name == "." || name == ".." {
            return Err(BrightnessError::InvalidDevice(name));
        }
        let path = entry.path();
        let current = read_number(&path.join("brightness"), &name)?;
        let maximum = read_number(&path.join("max_brightness"), &name)?;
        let minimum = match fs::read_to_string(path.join("min_brightness")) {
            Ok(text) => parse_number(&text, &name)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        if minimum >= maximum || current < minimum || current > maximum {
            return Err(BrightnessError::InvalidDevice(name));
        }
        devices.push(BrightnessDevice {
            name,
            current,
            minimum,
            maximum,
        });
    }
    devices.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(devices)
}

fn read_number(path: &Path, name: &str) -> Result<u32, BrightnessError> {
    parse_number(&fs::read_to_string(path)?, name)
}

fn parse_number(text: &str, name: &str) -> Result<u32, BrightnessError> {
    text.trim()
        .parse()
        .map_err(|_| BrightnessError::InvalidDevice(name.to_owned()))
}

fn map_dbus_error(error: String) -> BrightnessError {
    if error.contains("AccessDenied") || error.contains("NotAuthorized") {
        BrightnessError::PermissionDenied(error)
    } else {
        BrightnessError::Service(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn detects_no_backlight_without_fabricating_a_device() {
        let root = tempdir().unwrap();
        let snapshot = BrightnessClient::with_root(root.path()).snapshot().unwrap();
        assert_eq!(snapshot.availability, Availability::UnsupportedHardware);
        assert!(snapshot.devices.is_empty());
    }

    #[test]
    fn discovers_bounds_and_normalizes_real_sysfs_values() {
        let root = tempdir().unwrap();
        let device = root.path().join("panel0");
        fs::create_dir(&device).unwrap();
        fs::write(device.join("brightness"), "40\n").unwrap();
        fs::write(device.join("max_brightness"), "80\n").unwrap();
        let snapshot = BrightnessClient::with_root(root.path()).snapshot().unwrap();
        assert_eq!(snapshot.availability, Availability::Available);
        assert_eq!(snapshot.devices[0].percent(), 50);
        assert_eq!(snapshot.devices[0].maximum, 80);
    }

    #[test]
    fn rejects_inconsistent_kernel_device_values() {
        let root = tempdir().unwrap();
        let device = root.path().join("panel0");
        fs::create_dir(&device).unwrap();
        fs::write(device.join("brightness"), "90\n").unwrap();
        fs::write(device.join("max_brightness"), "80\n").unwrap();
        assert!(matches!(
            BrightnessClient::with_root(root.path()).snapshot(),
            Err(BrightnessError::InvalidDevice(_))
        ));
    }

    #[tokio::test]
    async fn watch_reports_state_and_backlight_hotplug() {
        let root = tempdir().unwrap();
        let client = BrightnessClient::with_root(root.path());
        let mut events = client.watch();
        let initial = tokio::time::timeout(Duration::from_secs(1), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(initial.availability, Availability::UnsupportedHardware);

        let device = root.path().join("panel0");
        fs::create_dir(&device).unwrap();
        fs::write(device.join("brightness"), "40\n").unwrap();
        fs::write(device.join("max_brightness"), "80\n").unwrap();
        let changed = tokio::time::timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(changed.devices[0].name, "panel0");
        events.close().await;
    }
}
