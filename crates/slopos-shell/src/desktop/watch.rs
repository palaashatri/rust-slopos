//! What makes the desktop change, each on a thread blocked on its source:
//!
//! - the root picture and the screen size: an X connection waiting for
//!   `_XROOTPMAP_ID` property changes and root `ConfigureNotify`; the session
//!   and Control Panels paint the picture, the desktop shows a copy;
//! - the items: inotify on `~/Desktop` and the Trash, and `POLLPRI` on
//!   `/proc/self/mountinfo`, which the kernel raises when mounts change.
//!
//! Each change is sent once a burst of events has been read, then `wake`
//! runs. Nothing polls on a timer. The threads end when the [`Stop`] made
//! with their [`Stopped`] is dropped, so a desktop that is started again
//! leaves none of the old ones behind.

use std::ffi::CString;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;

use slopos_ui::image::Image;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt, EventMask, ImageFormat, ImageOrder,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

pub enum Change {
    /// The screen's size in device pixels and a copy of the root picture.
    Background {
        size: (u32, u32),
        picture: Option<Image>,
    },
    /// Something in ~/Desktop, the Trash or the mounts changed.
    Items,
    /// Whether any trash directory holds an item. Found on the watcher
    /// thread, because asking every mounted volume can block on a slow or
    /// stalled one.
    TrashFull(bool),
}

type Wake = Arc<dyn Fn() + Send + Sync>;

/// Held by the desktop. Dropping it ends the watcher threads.
pub struct Stop {
    _held: UnixStream,
}

/// The watcher threads' end of [`Stop`]: readable once that is dropped.
pub type Stopped = Arc<UnixStream>;

pub fn stop_channel() -> std::io::Result<(Stop, Stopped)> {
    let (held, watched) = UnixStream::pair()?;
    Ok((Stop { _held: held }, Arc::new(watched)))
}

/// Sleep until `fd` has something to read. `false` once the desktop is gone.
fn wait_readable(fd: RawFd, stopped: &UnixStream) -> bool {
    let mut fds = [fd, stopped.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // SAFETY: `fds` lives across the call.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if ready >= 0 {
            return fds[1].revents == 0;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// Block until the root picture or the screen size changes. `false` once the
/// desktop is gone or the X connection is lost.
fn wait_for_root_change(conn: &RustConnection, root: u32, atom: u32, stopped: &UnixStream) -> bool {
    loop {
        // Everything already read, so a burst counts once.
        let mut changed = false;
        loop {
            match conn.poll_for_event() {
                Ok(Some(Event::PropertyNotify(notify))) => changed |= notify.atom == atom,
                Ok(Some(Event::ConfigureNotify(notify))) => changed |= notify.window == root,
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => return false,
            }
        }
        if changed {
            return true;
        }
        if !wait_readable(conn.stream().as_raw_fd(), stopped) {
            return false;
        }
    }
}

/// Copy of the root window's background pixmap, if the session set one.
fn root_picture(conn: &RustConnection, root: u32, atom: u32, size: (u32, u32)) -> Option<Image> {
    let pixmap = conn
        .get_property(false, root, atom, AtomEnum::PIXMAP, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()
        .filter(|&id| id != 0)?;
    let geometry = conn.get_geometry(pixmap).ok()?.reply().ok()?;
    let (width, height) = (
        u32::from(geometry.width).min(size.0),
        u32::from(geometry.height).min(size.1),
    );
    let reply = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            pixmap,
            0,
            0,
            width as u16,
            height as u16,
            !0,
        )
        .ok()?
        .reply()
        .ok()?;
    let lsb = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
    if reply.depth < 24 || reply.data.len() < (width * height * 4) as usize {
        return None;
    }
    bgrx_to_image(&reply.data, width, height, lsb)
}

/// 32-bit ZPixmap data (BGRX in LSB-first order) as an opaque image.
pub fn bgrx_to_image(data: &[u8], width: u32, height: u32, lsb_first: bool) -> Option<Image> {
    let pixels = (width as usize).checked_mul(height as usize)?;
    let mut rgba = Vec::with_capacity(pixels * 4);
    for pixel in data.as_chunks::<4>().0.iter().take(pixels) {
        let (r, g, b) = if lsb_first {
            (pixel[2], pixel[1], pixel[0])
        } else {
            (pixel[1], pixel[2], pixel[3])
        };
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    Image::from_rgba(width, height, rgba).ok()
}

/// Follow the root picture and the screen size.
pub fn watch_root(sender: Sender<Change>, wake: Wake, stopped: Stopped) -> Option<()> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots[screen].root;
    let atom = conn
        .intern_atom(false, b"_XROOTPMAP_ID")
        .ok()?
        .reply()
        .ok()?
        .atom;
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new()
            .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
    )
    .ok()?;
    conn.flush().ok()?;
    thread::Builder::new()
        .name("desktop-root".into())
        .spawn(move || loop {
            let size = conn
                .get_geometry(root)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map_or((0, 0), |g| (u32::from(g.width), u32::from(g.height)));
            let picture = root_picture(&conn, root, atom, size);
            if sender.send(Change::Background { size, picture }).is_err() {
                return;
            }
            wake();
            if !wait_for_root_change(&conn, root, atom, &stopped) {
                return;
            }
        })
        .ok()?;
    Some(())
}

const WATCH_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

fn add_watch(fd: i32, path: &Path) {
    if let Ok(path) = CString::new(path.as_os_str().as_bytes()) {
        // SAFETY: valid inotify descriptor and NUL-terminated path.
        unsafe { libc::inotify_add_watch(fd, path.as_ptr(), WATCH_MASK) };
    }
}

/// Follow `~/Desktop`, the Trash's files and the mount table.
pub fn watch_items(
    desktop: PathBuf,
    trash: PathBuf,
    sender: Sender<Change>,
    wake: Wake,
    stopped: Stopped,
) {
    // The Trash probe has its own thread: asking a stalled volume must not
    // keep the item watcher from draining its events. The first probe is
    // requested before inotify is set up, so the start-up state is found
    // even where inotify is unavailable.
    let probe = spawn_trash_probe(sender.clone(), wake.clone());
    if let Some(probe) = &probe {
        let _ = probe.try_send(());
    }
    let _ = thread::Builder::new()
        .name("desktop-items".into())
        .spawn(move || {
            // SAFETY: plain syscall; the descriptor is owned below.
            let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
            if fd < 0 {
                log::warn!("desktop: no inotify; the icons won't refresh by themselves");
                return;
            }
            let _ = std::fs::create_dir_all(&trash);
            add_watch(fd, &desktop);
            add_watch(fd, &trash);
            let mounts = std::fs::File::open("/proc/self/mountinfo").ok();
            let mut buffer = [0u8; 4096];
            loop {
                let mut fds = vec![libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                }];
                if let Some(file) = &mounts {
                    fds.push(libc::pollfd {
                        fd: file.as_raw_fd(),
                        events: libc::POLLPRI,
                        revents: 0,
                    });
                }
                // Last, so the indices above stay.
                fds.push(libc::pollfd {
                    fd: stopped.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                // SAFETY: `fds` lives across the call.
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
                if ready < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if fds.last().is_some_and(|stop| stop.revents != 0) {
                    break;
                }
                if fds[0].revents & libc::POLLIN != 0 {
                    // Read everything queued; the contents don't matter.
                    loop {
                        // SAFETY: reading into our own buffer.
                        let read =
                            unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
                        if read <= 0 {
                            break;
                        }
                        let mut more = libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        // SAFETY: one pollfd, zero timeout.
                        if unsafe { libc::poll(&mut more, 1, 0) } <= 0 {
                            break;
                        }
                    }
                    // A replaced ~/Desktop needs its watch again.
                    add_watch(fd, &desktop);
                }
                if let (Some(file), Some(pollfd)) = (&mounts, fds.get(1)) {
                    if pollfd.revents & (libc::POLLPRI | libc::POLLERR) != 0 {
                        // Re-reading from the start clears the mount event.
                        // SAFETY: seeking our own descriptor.
                        unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_SET) };
                        let _ = std::io::Read::read(&mut &*file, &mut buffer);
                    }
                }
                // The folder refreshes at once with the last known Trash
                // state; the probe thread corrects it when it has an answer.
                if sender.send(Change::Items).is_err() {
                    break;
                }
                wake();
                if let Some(probe) = &probe {
                    // A full channel means a probe is already pending.
                    let _ = probe.try_send(());
                }
            }
            // SAFETY: the descriptor made above, not used again.
            unsafe { libc::close(fd) };
        });
}

/// Start the thread that asks the trash directories whether they hold
/// anything. Each request on the returned channel triggers one probe; requests
/// that arrive meanwhile are folded into the next. The answer is reported
/// only when it changes.
fn spawn_trash_probe(
    sender: Sender<Change>,
    wake: Wake,
) -> Option<std::sync::mpsc::SyncSender<()>> {
    // Capacity one: while a probe runs, at most one follow-up is kept.
    let (requests, requested) = std::sync::mpsc::sync_channel::<()>(1);
    thread::Builder::new()
        .name("desktop-trash".into())
        .spawn(move || {
            let mut known = false;
            while requested.recv().is_ok() {
                // One probe answers every request made while it ran.
                while requested.try_recv().is_ok() {}
                let full = slopos_fileops::trash::has_items();
                if full != known {
                    known = full;
                    if sender.send(Change::TrashFull(full)).is_err() {
                        return;
                    }
                    wake();
                }
            }
        })
        .ok()?;
    Some(requests)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_pixels_become_an_opaque_image() {
        let data = [0x10, 0x20, 0x30, 0x00, 0xff, 0x00, 0x00, 0x00];
        let image = bgrx_to_image(&data, 2, 1, true).unwrap();
        assert_eq!((image.width(), image.height()), (2, 1));
        assert_eq!(
            &image.data()[..8],
            &[0x30, 0x20, 0x10, 255, 0, 0, 0xff, 255]
        );
        assert!(bgrx_to_image(&data, 3, 1, true).is_none());
        assert!(bgrx_to_image(&[], 0, 0, true).is_none());
    }

    #[test]
    fn desktop_changes_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = dir.path().join("Desktop");
        std::fs::create_dir(&desktop).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let (_stop, stopped) = stop_channel().unwrap();
        watch_items(
            desktop.clone(),
            dir.path().join("Trash/files"),
            sender,
            Arc::new(|| {}),
            stopped,
        );
        // Give the thread its watch before changing anything.
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::fs::write(desktop.join("note.txt"), "x").unwrap();
        // The first Trash state may arrive ahead of the folder change.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match receiver.recv_timeout(left).unwrap() {
                Change::Items => break,
                Change::TrashFull(_) => continue,
                Change::Background { .. } => panic!("unexpected background change"),
            }
        }
    }

    #[test]
    fn a_trash_with_items_is_reported_without_inotify_events() {
        let _guard = slopos_fileops::trash::TEST_ENV
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data/Trash/files")).unwrap();
        std::fs::write(dir.path().join("data/Trash/files/old.txt"), "x").unwrap();
        let desktop = dir.path().join("Desktop");
        std::fs::create_dir(&desktop).unwrap();
        std::env::set_var("XDG_DATA_HOME", dir.path().join("data"));
        let (sender, receiver) = std::sync::mpsc::channel();
        let (_stop, stopped) = stop_channel().unwrap();
        watch_items(
            desktop,
            dir.path().join("data/Trash/files"),
            sender,
            Arc::new(|| {}),
            stopped,
        );
        // Nothing touches ~/Desktop, yet the start-up probe reports.
        let change = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(matches!(change, Change::TrashFull(true)));
    }

    #[test]
    fn the_watcher_threads_end_with_the_desktop_without_waiting_for_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let (stop, stopped) = stop_channel().unwrap();
        watch_items(
            dir.path().join("Desktop"),
            dir.path().join("Trash/files"),
            sender,
            Arc::new(|| {}),
            stopped,
        );
        drop(stop);
        // Each thread holds a sender, so the channel closes once both are gone.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match receiver.recv_timeout(left) {
                Ok(_) => continue,
                Err(error) => {
                    assert_eq!(error, std::sync::mpsc::RecvTimeoutError::Disconnected);
                    break;
                }
            }
        }
    }

    #[test]
    fn waiting_ends_for_input_and_for_the_desktop_going() {
        use std::io::{Read, Write};
        let (mut source, mut far) = UnixStream::pair().unwrap();
        let (stop, stopped) = stop_channel().unwrap();
        far.write_all(b"x").unwrap();
        assert!(wait_readable(source.as_raw_fd(), &stopped));
        source.read_exact(&mut [0]).unwrap();
        drop(stop);
        // On a thread of its own, so that a wait which misses the stop fails
        // the test instead of hanging it.
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(wait_readable(source.as_raw_fd(), &stopped)));
        assert_eq!(
            result.recv_timeout(std::time::Duration::from_secs(5)),
            Ok(false)
        );
    }
}
