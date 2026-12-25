//! Holds off the idle lock while a video plays, through
//! `org.freedesktop.ScreenSaver` (SLOPOS's lock watcher serves it, and so do
//! other screen savers).
//!
//! The calls run on their own thread, so a slow service never stalls the
//! window. The thread blocks until there is something to say. The bus
//! connection is the inhibition's owner: when this process ends, however it
//! ends, the service releases it.

use std::sync::mpsc;
use std::thread;

use zbus::blocking::{connection, Connection};

const NAME: &str = "org.freedesktop.ScreenSaver";
const PATH: &str = "/org/freedesktop/ScreenSaver";

pub struct IdleInhibitor {
    wanted: bool,
    changes: mpsc::Sender<bool>,
}

impl IdleInhibitor {
    /// An inhibitor on the session bus.
    pub fn new() -> Self {
        Self::at(None)
    }

    /// On the bus at `address`, or the session bus.
    fn at(address: Option<String>) -> Self {
        let (changes, received) = mpsc::channel();
        if let Err(error) = thread::Builder::new()
            .name("media-inhibit".into())
            .spawn(move || run(address.as_deref(), &received))
        {
            eprintln!("slopos-media: cannot hold off the screen lock: {error}");
        }
        Self {
            wanted: false,
            changes,
        }
    }

    /// Ask for the screen to stay unlocked, or stop asking.
    pub fn set(&mut self, wanted: bool) {
        if wanted != self.wanted {
            self.wanted = wanted;
            let _ = self.changes.send(wanted);
        }
    }

    #[cfg(test)]
    pub fn wanted(&self) -> bool {
        self.wanted
    }
}

fn connect(address: Option<&str>) -> zbus::Result<Connection> {
    match address {
        Some(address) => connection::Builder::address(address)?.build(),
        None => Connection::session(),
    }
}

fn run(address: Option<&str>, changes: &mpsc::Receiver<bool>) {
    let mut connection = None;
    let mut cookie: Option<u32> = None;
    for wanted in changes {
        if wanted && cookie.is_none() {
            if connection.is_none() {
                connection = connect(address).ok();
            }
            // No screen saver to ask: there is nothing that would lock.
            cookie = connection.as_ref().and_then(|connection| {
                connection
                    .call_method(
                        Some(NAME),
                        PATH,
                        Some(NAME),
                        "Inhibit",
                        &("SLOPOS Media", "Playing a video"),
                    )
                    .ok()?
                    .body()
                    .deserialize()
                    .ok()
            });
        } else if !wanted {
            if let (Some(held), Some(connection)) = (cookie.take(), connection.as_ref()) {
                let _ = connection.call_method(Some(NAME), PATH, Some(NAME), "UnInhibit", &held);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    struct Bus(Child);

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    struct FakeScreenSaver(mpsc::Sender<String>);

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl FakeScreenSaver {
        fn inhibit(&self, application: String, reason: String) -> u32 {
            let _ = self.0.send(format!("Inhibit {application}: {reason}"));
            7
        }

        fn un_inhibit(&self, cookie: u32) {
            let _ = self.0.send(format!("UnInhibit {cookie}"));
        }
    }

    #[test]
    fn it_inhibits_while_wanted_and_releases_with_the_same_cookie() {
        let mut daemon = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon is installed");
        let mut address = String::new();
        BufReader::new(daemon.stdout.as_mut().unwrap())
            .read_line(&mut address)
            .unwrap();
        let _bus = Bus(daemon);
        let address = address.trim().to_owned();
        let (calls, received) = mpsc::channel();
        let _service = connection::Builder::address(address.as_str())
            .unwrap()
            .serve_at(PATH, FakeScreenSaver(calls))
            .unwrap()
            .name(NAME)
            .unwrap()
            .build()
            .unwrap();
        let next = || received.recv_timeout(Duration::from_secs(10)).unwrap();

        let mut inhibitor = IdleInhibitor::at(Some(address));
        inhibitor.set(true);
        inhibitor.set(true);
        assert_eq!(next(), "Inhibit SLOPOS Media: Playing a video");
        inhibitor.set(false);
        assert_eq!(next(), "UnInhibit 7");
    }
}
