//! Background work for Files, all event driven: folder scans, file
//! operations and an inotify watcher. Each wakes the UI through the
//! platform [`Proxy`] when it has something new; nothing polls.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use slopos_ui::platform::Proxy;

use crate::archive;
use crate::model;
use slopos_fileops::ops::{self, Conflict, Job, OpError};
use slopos_fileops::trash::{self, TrashItem};

/// Where the platform proxy is stored once the window exists.
pub type WakeSlot = Arc<Mutex<Option<Proxy>>>;

pub fn wake(slot: &WakeSlot) {
    if let Ok(guard) = slot.lock() {
        if let Some(proxy) = guard.as_ref() {
            proxy.wake();
        }
    }
}

/// One page of a folder listing (or the error that ended it), tagged with the
/// request sequence number and the folder.
pub type ScanResult = (u64, PathBuf, io::Result<model::Page>);

/// One thread reading folders page by page; at most two requests queue.
///
/// A listing stops after its current page as soon as a newer request has
/// been queued, so navigation never waits for a large folder to finish.
pub struct Scanner {
    requests: mpsc::SyncSender<(u64, PathBuf)>,
    /// Sequence number of the newest accepted request.
    latest: Arc<AtomicU64>,
    pub results: mpsc::Receiver<ScanResult>,
}

impl Scanner {
    pub fn new(slot: WakeSlot) -> io::Result<Self> {
        let (requests, rx) = mpsc::sync_channel::<(u64, PathBuf)>(2);
        let (tx, results) = mpsc::channel::<ScanResult>();
        let latest = Arc::new(AtomicU64::new(0));
        let worker_latest = latest.clone();
        thread::Builder::new()
            .name("files-read-dir".into())
            .spawn(move || {
                while let Ok((seq, path)) = rx.recv() {
                    if !stream_folder(seq, &path, &worker_latest, &tx, &slot) {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests,
            latest,
            results,
        })
    }

    pub fn request(&self, seq: u64, path: PathBuf) -> Result<(), &'static str> {
        // Publish the sequence only once the queue accepts the request. A
        // refused request must leave the running listing alone, and the
        // worker treats any sequence newer than its own as superseding it, so
        // the accepted request is never mistaken for a stale one.
        match self.requests.try_send((seq, path)) {
            Ok(()) => {
                self.latest.store(seq, Ordering::SeqCst);
                Ok(())
            }
            Err(mpsc::TrySendError::Full(_)) => Err("Folder worker busy. Try again."),
            Err(mpsc::TrySendError::Disconnected(_)) => Err("Folder worker unavailable."),
        }
    }
}

/// Send the pages of `path` tagged `seq`. Returns false when the UI is gone.
fn stream_folder(
    seq: u64,
    path: &Path,
    latest: &AtomicU64,
    tx: &mpsc::Sender<ScanResult>,
    slot: &WakeSlot,
) -> bool {
    // Only a newer accepted request supersedes this one.
    let superseded = || latest.load(Ordering::SeqCst) > seq;
    let mut lister = match model::Lister::open(path) {
        Ok(lister) => lister,
        Err(error) => {
            // Send before waking, as the page path does: a wake that arrives
            // first would find no result and nothing would wake again.
            if tx.send((seq, path.to_path_buf(), Err(error))).is_err() {
                return false;
            }
            wake(slot);
            return true;
        }
    };
    loop {
        if superseded() {
            return true;
        }
        let page = lister.next_page();
        let finished = !matches!(&page, Ok(page) if page.more);
        if superseded() {
            return true;
        }
        if tx.send((seq, path.to_path_buf(), page)).is_err() {
            return false;
        }
        wake(slot);
        if finished {
            return true;
        }
    }
}

/// A file operation the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Copy {
        sources: Vec<PathBuf>,
        dest: PathBuf,
        conflict: Conflict,
    },
    Move {
        sources: Vec<PathBuf>,
        dest: PathBuf,
        conflict: Conflict,
    },
    Trash(Vec<PathBuf>),
    Delete(Vec<PathBuf>),
    Restore(Vec<TrashItem>),
    Erase(Vec<TrashItem>),
    EmptyTrash,
    Compress {
        sources: Vec<PathBuf>,
        dest: PathBuf,
        format: archive::Format,
    },
    /// Extract each archive next to itself.
    Extract(Vec<PathBuf>),
}

impl Operation {
    pub fn verb(&self) -> &'static str {
        match self {
            Self::Copy { .. } => "Copying",
            Self::Move { .. } => "Moving",
            Self::Trash(_) => "Moving to Trash",
            Self::Delete(_) => "Deleting",
            Self::Restore(_) => "Restoring",
            Self::Erase(_) | Self::EmptyTrash => "Emptying Trash",
            Self::Compress { .. } => "Compressing",
            Self::Extract(_) => "Extracting",
        }
    }

    /// The same operation with a different conflict policy (after asking).
    /// The same operation without the sources in `done`: a retry covers only
    /// the entries a conflict left undone.
    pub fn without_sources(&self, done: &[PathBuf]) -> Self {
        let keep = |sources: &[PathBuf]| -> Vec<PathBuf> {
            sources
                .iter()
                .filter(|source| !done.contains(source))
                .cloned()
                .collect()
        };
        match self.clone() {
            Self::Copy {
                sources,
                dest,
                conflict,
            } => Self::Copy {
                sources: keep(&sources),
                dest,
                conflict,
            },
            Self::Move {
                sources,
                dest,
                conflict,
            } => Self::Move {
                sources: keep(&sources),
                dest,
                conflict,
            },
            other => other,
        }
    }

    pub fn with_conflict(&self, policy: Conflict) -> Self {
        match self.clone() {
            Self::Copy { sources, dest, .. } => Self::Copy {
                sources,
                dest,
                conflict: policy,
            },
            Self::Move { sources, dest, .. } => Self::Move {
                sources,
                dest,
                conflict: policy,
            },
            other => other,
        }
    }
}

#[derive(Debug)]
pub struct Finished {
    pub operation: Operation,
    /// Paths to select afterwards, or the error.
    pub result: Result<Vec<PathBuf>, OpError>,
    /// For a move: the sources that were moved, whether or not the operation as a
    /// whole succeeded. Empty for every other operation.
    pub completed: Vec<PathBuf>,
    /// For Extract Here: archive entries that were left out. Zero otherwise.
    pub skipped: u64,
}

/// Run `operation` on its own thread; the result arrives on the returned
/// receiver and wakes the UI. The job carries cancel and progress.
pub fn start(
    operation: Operation,
    slot: WakeSlot,
) -> io::Result<(Arc<Job>, mpsc::Receiver<Finished>)> {
    let job = Arc::new(Job::default());
    let progress_slot = slot.clone();
    job.on_progress(move || wake(&progress_slot));
    let (tx, rx) = mpsc::channel();
    let worker_job = job.clone();
    thread::Builder::new()
        .name("files-operation".into())
        .spawn(move || {
            let mut completed = Vec::new();
            let mut skipped = 0;
            let result = run(&operation, &worker_job, &mut completed, &mut skipped);
            let _ = tx.send(Finished {
                operation,
                result,
                completed,
                skipped,
            });
            wake(&slot);
        })?;
    Ok((job, rx))
}

fn run(
    operation: &Operation,
    job: &Job,
    completed: &mut Vec<PathBuf>,
    skipped: &mut u64,
) -> Result<Vec<PathBuf>, OpError> {
    match operation {
        Operation::Copy {
            sources,
            dest,
            conflict,
        } => ops::copy_into(sources, dest, *conflict, job),
        Operation::Move {
            sources,
            dest,
            conflict,
        } => ops::move_into_reporting(sources, dest, *conflict, job, completed),
        Operation::Trash(paths) => {
            for path in paths {
                if job.is_cancelled() {
                    return Err(OpError::Cancelled);
                }
                trash::trash(path)?;
            }
            Ok(Vec::new())
        }
        Operation::Delete(paths) => {
            for path in paths {
                if job.is_cancelled() {
                    return Err(OpError::Cancelled);
                }
                ops::delete_permanently(path)?;
            }
            Ok(Vec::new())
        }
        Operation::Restore(items) => items.iter().map(trash::restore).collect(),
        Operation::Erase(items) => {
            for item in items {
                trash::erase(item)?;
            }
            Ok(Vec::new())
        }
        Operation::EmptyTrash => trash::empty().map(|_| Vec::new()),
        Operation::Compress {
            sources,
            dest,
            format,
        } => archive::compress(sources, dest, *format, job).map(|path| vec![path]),
        Operation::Extract(archives) => archives
            .iter()
            .map(|path| {
                let extracted = archive::extract(path, job)?;
                *skipped += extracted.skipped;
                Ok(extracted.folder)
            })
            .collect(),
    }
}

/// Watches one folder with inotify and sets `changed` (and wakes the UI)
/// when its entries change. The thread blocks in read(2).
pub struct Watcher {
    fd: i32,
    watch: Mutex<i32>,
    pub changed: Arc<AtomicBool>,
}

const WATCH_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CLOSE_WRITE
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

impl Watcher {
    pub fn new(slot: WakeSlot) -> io::Result<Arc<Self>> {
        // SAFETY: plain syscall.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let watcher = Arc::new(Self {
            fd,
            watch: Mutex::new(-1),
            changed: Arc::new(AtomicBool::new(false)),
        });
        let changed = watcher.changed.clone();
        thread::Builder::new()
            .name("files-watch".into())
            .spawn(move || {
                let mut buffer = [0u8; 4096];
                loop {
                    // SAFETY: reading into a local buffer of the given size.
                    let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
                    if read < 0 {
                        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if read == 0 {
                        break;
                    }
                    changed.store(true, Ordering::Relaxed);
                    wake(&slot);
                }
            })?;
        Ok(watcher)
    }

    /// Watch `dir` instead of the previous folder.
    pub fn watch(&self, dir: &Path) {
        let mut current = self.watch.lock().unwrap_or_else(|p| p.into_inner());
        if *current >= 0 {
            // SAFETY: removing a watch descriptor we added.
            unsafe { libc::inotify_rm_watch(self.fd, *current) };
        }
        *current = -1;
        let Ok(path) = CString::new(dir.as_os_str().as_bytes()) else {
            return;
        };
        // SAFETY: valid fd and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.fd, path.as_ptr(), WATCH_MASK) };
        if wd >= 0 {
            *current = wd;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_superseded_listing_sends_nothing_and_a_current_one_sends_every_page() {
        let tmp = tempfile::tempdir().unwrap();
        for index in 0..(model::PAGE_SIZE + 10) {
            std::fs::write(tmp.path().join(format!("f{index}")), b"").unwrap();
        }
        let slot: WakeSlot = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<ScanResult>();
        // Request 1 has been superseded by request 2: nothing is read or sent.
        assert!(stream_folder(1, tmp.path(), &AtomicU64::new(2), &tx, &slot));
        assert!(rx.try_recv().is_err());
        // The current request streams two pages, the first marked as more.
        assert!(stream_folder(3, tmp.path(), &AtomicU64::new(3), &tx, &slot));
        let (seq, _, first) = rx.try_recv().unwrap();
        assert_eq!(seq, 3);
        let first = first.unwrap();
        assert_eq!(first.entries.len(), model::PAGE_SIZE);
        assert!(first.more);
        let (_, _, second) = rx.try_recv().unwrap();
        let second = second.unwrap();
        assert_eq!(second.entries.len(), 10);
        assert!(!second.more);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_missing_folder_is_reported_as_one_error() {
        let tmp = tempfile::tempdir().unwrap();
        let slot: WakeSlot = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<ScanResult>();
        let missing = tmp.path().join("missing");
        assert!(stream_folder(1, &missing, &AtomicU64::new(1), &tx, &slot));
        let (_, _, result) = rx.try_recv().unwrap();
        assert!(result.is_err());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn operations_report_results_and_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.txt");
        std::fs::write(&src, b"a").unwrap();
        let dest = tmp.path().join("out");
        std::fs::create_dir(&dest).unwrap();
        let slot: WakeSlot = Arc::new(Mutex::new(None));
        let (_, rx) = start(
            Operation::Copy {
                sources: vec![src.clone()],
                dest: dest.clone(),
                conflict: Conflict::Ask,
            },
            slot.clone(),
        )
        .unwrap();
        let done = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.result.unwrap(), [dest.join("a.txt")]);
        // A second copy asks about the conflict; retrying keeps both.
        let op = Operation::Copy {
            sources: vec![src],
            dest: dest.clone(),
            conflict: Conflict::Ask,
        };
        let (_, rx) = start(op.clone(), slot.clone()).unwrap();
        let done = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(done.result, Err(OpError::Exists(_))));
        let (_, rx) = start(op.with_conflict(Conflict::KeepBoth), slot).unwrap();
        let done = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(done.result.unwrap(), [dest.join("a 2.txt")]);
    }

    #[test]
    fn watcher_flags_changes_in_the_watched_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let slot: WakeSlot = Arc::new(Mutex::new(None));
        let watcher = Watcher::new(slot).unwrap();
        watcher.watch(tmp.path());
        std::fs::write(tmp.path().join("new"), b"x").unwrap();
        for _ in 0..100 {
            if watcher.changed.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no inotify change seen");
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn a_refused_request_leaves_the_running_sequence_unchanged() {
        // A zero-capacity queue refuses every request: the sequence that is
        // running must not be published as superseded.
        let (requests, _receiver) = mpsc::sync_channel::<(u64, PathBuf)>(0);
        let (_tx, results) = mpsc::channel::<ScanResult>();
        let scanner = Scanner {
            requests,
            latest: Arc::new(AtomicU64::new(7)),
            results,
        };
        assert!(scanner.request(8, PathBuf::from("/")).is_err());
        assert_eq!(scanner.latest.load(Ordering::SeqCst), 7);
    }
}
