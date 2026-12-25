//! Holds off the idle lock while a video plays, through
//! `org.freedesktop.ScreenSaver` (SLOPOS's lock watcher serves it, and so do
//! other screen savers).
//!
//! The calls run on their own thread, so a slow service never stalls the
//! window. The thread blocks until there is something to say. The bus
//! connection is the inhibition's owner: when this process ends, however it
//! ends, the service releases it.
//!
//! The service can be replaced while a video plays (the lock watcher restarts
//! on its own). Its cookies belong to the instance that issued them, so when
//! that instance leaves, the cookie is forgotten and, while playback still
//! wants the hold, asked again of the new owner. The same happens when
//! playback starts before any service is on the bus.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use zbus::blocking::{connection, fdo::DBusProxy, Connection};

const NAME: &str = "org.freedesktop.ScreenSaver";
const PATH: &str = "/org/freedesktop/ScreenSaver";

enum Event {
    /// Whether playback wants the idle lock held off.
    Wanted(bool),
    /// The owner of the screen saver name changed. Carries the owner that
    /// left, if any: its cookies are void.
    OwnerChanged(Option<String>),
}

pub struct IdleInhibitor {
    wanted: bool,
    changes: Sender<Event>,
}

impl IdleInhibitor {
    /// An inhibitor on the session bus.
    pub fn new() -> Self {
        Self::at(None)
    }

    /// On the bus at `address`, or the session bus.
    fn at(address: Option<String>) -> Self {
        let (changes, received) = mpsc::channel();
        let notify = changes.clone();
        if let Err(error) = thread::Builder::new()
            .name("media-inhibit".into())
            .spawn(move || run(address.as_deref(), &received, &notify))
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
            let _ = self.changes.send(Event::Wanted(wanted));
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

/// Report to `notify` each time the owner of the screen saver name changes.
/// The subscription is made here, before the caller asks for anything, so an
/// owner that appears afterwards is not missed.
fn watch_owner(connection: &Connection, notify: Sender<Event>) -> zbus::Result<()> {
    let changes = DBusProxy::new(connection)?.receive_name_owner_changed()?;
    thread::Builder::new()
        .name("media-inhibit-owner".into())
        .spawn(move || {
            for change in changes {
                let Ok(args) = change.args() else {
                    continue;
                };
                if args.name().as_str() == NAME
                    && notify
                        .send(Event::OwnerChanged(
                            args.old_owner().as_ref().map(ToString::to_string),
                        ))
                        .is_err()
                {
                    break;
                }
            }
        })
        .map(drop)
        .map_err(zbus::Error::from)
}

/// A hold, and the unique name of the instance that issued its cookie.
struct Hold {
    cookie: u32,
    owner: String,
}

fn inhibit(connection: &Connection) -> Option<Hold> {
    let reply = connection
        .call_method(
            Some(NAME),
            PATH,
            Some(NAME),
            "Inhibit",
            &("SLOPOS Media", "Playing a video"),
        )
        .ok()?;
    Some(Hold {
        cookie: reply.body().deserialize().ok()?,
        owner: reply.header().sender()?.to_string(),
    })
}

fn run(address: Option<&str>, events: &Receiver<Event>, notify: &Sender<Event>) {
    let mut session: Option<Connection> = None;
    let mut wanted = false;
    let mut hold: Option<Hold> = None;
    for event in events {
        match event {
            Event::Wanted(now) => wanted = now,
            // Forget a cookie whose issuer has left. A cookie from the
            // replacement, taken before this notice was handled, is kept.
            Event::OwnerChanged(departed) => {
                if hold.as_ref().map(|hold| &hold.owner) == departed.as_ref() {
                    hold = None;
                }
            }
        }
        if wanted {
            if hold.is_none() {
                if session.is_none() {
                    session = connect(address).ok();
                    if let Some(connection) = &session {
                        if watch_owner(connection, notify.clone()).is_err() {
                            session = None;
                        }
                    }
                }
                // No screen saver to ask: there is nothing that would lock.
                // Asked again when the owner of the name changes.
                hold = session.as_ref().and_then(inhibit);
            }
        } else if let (Some(held), Some(connection)) = (hold.take(), session.as_ref()) {
            // To the issuer, never to whoever owns the name by now.
            let _ = connection.call_method(
                Some(held.owner.as_str()),
                PATH,
                Some(NAME),
                "UnInhibit",
                &held.cookie,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    struct Bus(Child, String);

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn private_bus() -> Bus {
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
        Bus(daemon, address.trim().to_owned())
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

    /// A screen saver on the bus at `address`, under the well-known name.
    fn screen_saver(address: &str, calls: mpsc::Sender<String>) -> Connection {
        connection::Builder::address(address)
            .unwrap()
            .serve_at(PATH, FakeScreenSaver(calls))
            .unwrap()
            .name(NAME)
            .unwrap()
            .build()
            .unwrap()
    }

    #[test]
    fn it_inhibits_while_wanted_and_releases_with_the_same_cookie() {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let _service = screen_saver(&bus.1, calls);
        let next = || received.recv_timeout(Duration::from_secs(10)).unwrap();

        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        inhibitor.set(true);
        assert_eq!(next(), "Inhibit SLOPOS Media: Playing a video");
        inhibitor.set(false);
        assert_eq!(next(), "UnInhibit 7");
    }

    #[test]
    fn playback_that_goes_on_is_held_again_by_a_replacement_service() {
        let bus = private_bus();
        let (first, first_calls) = mpsc::channel();
        let service = screen_saver(&bus.1, first);
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        assert!(first_calls
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .starts_with("Inhibit"));

        // The watcher goes away and comes back; playback continues meanwhile
        // and never asks again.
        drop(service);
        let (second, second_calls) = mpsc::channel();
        let _replacement = screen_saver(&bus.1, second);
        let next = second_calls
            .recv_timeout(Duration::from_secs(10))
            .expect("the replacement is asked for the hold");
        assert_eq!(next, "Inhibit SLOPOS Media: Playing a video");

        inhibitor.set(false);
        assert_eq!(
            second_calls.recv_timeout(Duration::from_secs(10)).unwrap(),
            "UnInhibit 7",
            "released from the replacement, which issued the cookie"
        );
    }

    #[test]
    fn a_late_notice_of_an_earlier_change_keeps_the_hold_already_taken() {
        // The replacement can answer before the notice that the old owner
        // left is handled. Its cookie must not be dropped and asked twice.
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let _service = screen_saver(&bus.1, calls);
        let next = || received.recv_timeout(Duration::from_secs(10)).unwrap();

        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        assert!(next().starts_with("Inhibit"));
        inhibitor
            .changes
            .send(Event::OwnerChanged(Some(":1.999999".into())))
            .unwrap();
        inhibitor.set(false);
        assert_eq!(next(), "UnInhibit 7", "one hold, and it is released");
    }

    #[test]
    fn playback_that_starts_before_any_service_is_held_once_one_appears() {
        let bus = private_bus();
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        std::thread::sleep(Duration::from_millis(300));
        let (calls, received) = mpsc::channel();
        let _service = screen_saver(&bus.1, calls);
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(10))
                .expect("asked once the service appears"),
            "Inhibit SLOPOS Media: Playing a video"
        );
    }
}
