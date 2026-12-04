//! A self-pipe that lets the supervisor sleep until something happens: a
//! child exits (SIGCHLD), the session is told to stop, or a restart is due.
//! Nothing wakes the process otherwise, so an idle session uses no CPU.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

/// The write end the signal handler pokes; -1 until `install`.
static HANDLER_FD: AtomicI32 = AtomicI32::new(-1);

pub struct Waker {
    read: OwnedFd,
    write: OwnedFd,
}

impl Waker {
    pub fn new() -> std::io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe2 writes two descriptors into `fds`.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: both descriptors were just created and are owned here.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        Ok(Self { read, write })
    }

    /// Wake a `wait`, from any thread.
    #[cfg(test)]
    pub fn poke(&self) {
        poke_fd(self.write.as_raw_fd());
    }

    /// Route SIGCHLD and the stop signals to this waker. `stop` runs inside
    /// the signal handler, so it must only do async-signal-safe work.
    pub fn install(&self, stop: extern "C" fn(libc::c_int)) {
        HANDLER_FD.store(self.write.as_raw_fd(), Ordering::SeqCst);
        // SAFETY: the handlers only store to atomics and write(2) one byte.
        unsafe {
            libc::signal(libc::SIGCHLD, chld_handler as *const () as usize);
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                libc::signal(signal, stop as *const () as usize);
            }
        }
    }

    /// Block until poked or `timeout` passes (`None` waits for a poke), then
    /// drain the pipe. Returns whether it was woken rather than timed out.
    pub fn wait(&self, timeout: Option<Duration>) -> bool {
        let millis = match timeout {
            None => -1,
            // Round up so a 0.4 ms remainder does not spin.
            Some(t) => {
                libc::c_int::try_from(t.as_micros().div_ceil(1000)).unwrap_or(libc::c_int::MAX)
            }
        };
        let mut poll = libc::pollfd {
            fd: self.read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the duration of the call.
        let ready = unsafe { libc::poll(&mut poll, 1, millis) };
        if ready <= 0 {
            return false;
        }
        let mut sink = [0u8; 64];
        // SAFETY: reads into a local buffer; the descriptor is non-blocking.
        while unsafe { libc::read(self.read.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len()) } > 0
        {
        }
        true
    }
}

fn poke_fd(fd: i32) {
    let byte = 1u8;
    // SAFETY: write(2) is async-signal-safe; a full pipe already means "awake".
    unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
}

/// For the stop handler in `main`.
pub extern "C" fn poke_from_handler() {
    let fd = HANDLER_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        poke_fd(fd);
    }
}

extern "C" fn chld_handler(_signal: libc::c_int) {
    poke_from_handler();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_wait_with_no_poke_ends_at_the_timeout() {
        let waker = Waker::new().unwrap();
        let start = Instant::now();
        assert!(!waker.wait(Some(Duration::from_millis(60))));
        assert!(start.elapsed() >= Duration::from_millis(55));
    }

    #[test]
    fn a_poke_wakes_a_waiter_at_once_and_is_drained() {
        let waker = Waker::new().unwrap();
        waker.poke();
        waker.poke();
        let start = Instant::now();
        assert!(waker.wait(Some(Duration::from_secs(5))));
        assert!(start.elapsed() < Duration::from_secs(1));
        // Drained: the next wait times out instead of returning at once.
        assert!(!waker.wait(Some(Duration::from_millis(20))));
    }

    #[test]
    fn a_poke_from_another_thread_ends_an_unbounded_wait() {
        let waker = std::sync::Arc::new(Waker::new().unwrap());
        let other = waker.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            other.poke();
        });
        assert!(waker.wait(None));
        thread.join().unwrap();
    }
}
