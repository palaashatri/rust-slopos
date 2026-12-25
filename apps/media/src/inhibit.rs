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

use std::pin::pin;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use async_io::Timer;
use futures::future::select;

use zbus::blocking::{connection, fdo::DBusProxy, Connection};
use zbus::names::BusName;

const NAME: &str = "org.freedesktop.ScreenSaver";
const PATH: &str = "/org/freedesktop/ScreenSaver";

enum Event {
    /// A release has been answered, or given up on.
    Released,
    /// The reply to the numbered `Inhibit`: the hold, or none if it was
    /// refused.
    Answered(u64, Option<Hold>),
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

/// Who owns the screen saver name now. The bus daemon answers this itself.
fn owner(connection: &Connection) -> Option<String> {
    let name = BusName::try_from(NAME).ok()?;
    let owner = DBusProxy::new(connection).ok()?.get_name_owner(name).ok()?;
    Some(owner.to_string())
}

fn inhibit(connection: &Connection, destination: &str) -> Option<Hold> {
    let reply = connection
        .call_method(
            Some(destination),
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

/// Ask for a hold on a thread of its own, so that a screen saver that never
/// answers does not keep the worker from events. A late cookie is not lost: the
/// reply comes back as an event.
fn ask_for_hold(connection: &Connection, owner: &str, number: u64, notify: Sender<Event>) -> bool {
    let (connection, owner) = (connection.clone(), owner.to_owned());
    thread::Builder::new()
        .name("media-inhibit-ask".into())
        .spawn(move || {
            let reply = inhibit(&connection, &owner);

            let _ = notify.send(Event::Answered(number, reply));
        })
        .map_err(|error| eprintln!("slopos-media: cannot hold off the screen lock: {error}"))
        .is_ok()
}

/// How long a question stands in the way of another one.
const INHIBIT_WAIT: Duration = Duration::from_secs(2);

/// The most questions left waiting for a reply from one owner at once.
const MOST_UNANSWERED: usize = 4;

/// The most questions left waiting for a reply in all.
const MOST_PENDING: usize = 8;

/// An `Inhibit` that the worker is waiting on, on a thread of its own.
struct Question {
    owner: String,
    number: u64,
    at: Instant,
}

fn run(address: Option<&str>, events: &Receiver<Event>, notify: &Sender<Event>) {
    let mut session: Option<Connection> = None;
    let mut wanted = false;
    let mut hold: Option<Hold> = None;
    let mut asking: Option<Question> = None;
    let mut questions = 0;
    // The questions without a reply yet, and who was asked.
    let mut unanswered: Vec<(u64, String)> = Vec::new();
    // The first question asked on the present connection.
    let mut first = 1;
    // Playback resumed while asking: a refusal may be out of date.
    let mut resumed = false;
    // A release finished while asking: a refusal may be out of date.
    let mut released = false;
    for event in events {
        let mut ask = true;
        match event {
            Event::Wanted(now) => {
                wanted = now;
                if now {
                    // A screen saver that has not answered in time is not
                    // waited for any longer. Its reply is still acted on.
                    if asking
                        .as_ref()
                        .is_some_and(|q| q.at.elapsed() >= INHIBIT_WAIT)
                    {
                        asking = None;
                    }
                    resumed = asking.is_some();
                }
            }
            // The name moved away from the issuer of the cookie. The issuer may
            // still be connected, so the cookie is given back to it; the hold
            // is then asked again of the replacement below. A cookie from the
            // replacement, taken before this notice was handled, is kept.
            // Only the check below is needed: ask again if a hold is wanted.
            Event::Released => released = asking.is_some(),
            Event::OwnerChanged(departed) => {
                // An unanswered question to the old owner is not waited for.
                if asking.as_ref().map(|q| &q.owner) == departed.as_ref() {
                    asking = None;
                }
                if hold.as_ref().map(|hold| &hold.owner) == departed.as_ref() {
                    if let (Some(held), Some(connection)) = (hold.take(), session.as_ref()) {
                        let _ = release(connection, held, notify.clone());
                    }
                }
            }
            // From a connection since closed: the bus has dropped the hold.
            Event::Answered(number, _) if number < first => continue,
            Event::Answered(number, answer) => {
                unanswered.retain(|(asked, _)| *asked != number);
                let awaited = asking.as_ref().is_some_and(|q| q.number == number);
                if awaited {
                    asking = None;
                }
                // Ask again only if something has changed since the question;
                // a plain refusal is left until something does.
                ask = awaited && (released || resumed);
                match answer {
                    Some(answer)
                        if wanted
                            && hold.is_none()
                            && session.as_ref().and_then(owner).as_deref()
                                == Some(answer.owner.as_str()) =>
                    {
                        hold = Some(answer)
                    }
                    Some(late) => {
                        ask = true;
                        if let Some(connection) = session.as_ref() {
                            let _ = release(connection, late, notify.clone());
                        }
                    }
                    None => {}
                }
            }
        }
        if wanted {
            if hold.is_none() && asking.is_none() && ask {
                // Too many threads wait, on owners that have come and gone:
                // closing the connection ends them, and the bus drops whatever
                // they would have been granted.
                if unanswered.len() >= MOST_PENDING {
                    if let Some(old) = session.take() {
                        let _ = old.close();
                    }
                    unanswered.clear();
                    first = questions + 1;
                }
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
                if let Some(connection) = &session {
                    questions += 1;
                    asking = owner(connection)
                        .filter(|owner| {
                            let left = unanswered.iter().filter(|(_, asked)| asked == owner);
                            left.count() < MOST_UNANSWERED
                        })
                        .filter(|owner| ask_for_hold(connection, owner, questions, notify.clone()))
                        .map(|owner| Question {
                            owner,
                            number: questions,
                            at: Instant::now(),
                        });
                    if let Some(question) = &asking {
                        unanswered.push((question.number, question.owner.clone()));
                    }
                    released = false;
                    resumed = false;
                }
            }
        } else if let (Some(held), Some(connection)) = (hold.take(), session.as_ref()) {
            let _ = release(connection, held, notify.clone());
        }
    }
}

/// How long an instance has to answer a release.
const RELEASE_WAIT: Duration = Duration::from_secs(2);

/// Give `held` back to the instance that issued its cookie, and to no other.
///
/// The call runs on its own thread. An instance that stays connected but never
/// answers must not keep the worker from asking whoever owns the name now. The
/// worker does not wait; the thread gives up after [`RELEASE_WAIT`], and a
/// failed release is not retried. The worker is told when the release is over,
/// so a hold refused while the old one was still counted is asked again.
fn release(
    connection: &Connection,
    held: Hold,
    notify: Sender<Event>,
) -> Option<thread::JoinHandle<()>> {
    release_with(connection, held, notify, |job| {
        thread::Builder::new()
            .name("media-inhibit-release".into())
            .spawn(job)
    })
}

fn release_with(
    connection: &Connection,
    held: Hold,
    notify: Sender<Event>,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<thread::JoinHandle<()>>,
) -> Option<thread::JoinHandle<()>> {
    let release = Arc::new((connection.clone(), held));
    let job = Arc::clone(&release);
    spawn(Box::new(move || {
        give_back(&job.0, &job.1);
        let _ = notify.send(Event::Released);
    }))
    .map_err(|error| {
        eprintln!("slopos-media: releasing the idle lock hold without a thread: {error}");
        // Sent from here, late at worst by RELEASE_WAIT: the cookie is already
        // forgotten, so nothing else would give it back.
        give_back(&release.0, &release.1);
    })
    .ok()
}

fn give_back(connection: &Connection, held: &Hold) {
    let call = connection.inner().call_method(
        Some(held.owner.as_str()),
        PATH,
        Some(NAME),
        "UnInhibit",
        &held.cookie,
    );
    zbus::block_on(select(pin!(call), Timer::after(RELEASE_WAIT)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;
    use zbus::fdo::RequestNameFlags;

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

    /// Records its calls. Its `UnInhibit` reports its arrival, then waits at
    /// the gate, so a test decides when, or whether, the release is answered.
    struct StuckRelease {
        calls: mpsc::Sender<String>,
        gate: Mutex<Receiver<()>>,
    }

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl StuckRelease {
        fn inhibit(&self, application: String, reason: String) -> u32 {
            let _ = self.calls.send(format!("Inhibit {application}: {reason}"));
            7
        }

        fn un_inhibit(&self, cookie: u32) {
            let _ = self.calls.send(format!("UnInhibit {cookie}"));
            let gate = self.gate.lock().unwrap();
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }
    }

    /// A screen saver on the bus at `address` that takes the name from
    /// whichever instance has it. The instance it takes it from stays connected.
    fn replacement(address: &str, calls: mpsc::Sender<String>) -> Connection {
        let service = connection::Builder::address(address)
            .unwrap()
            .serve_at(PATH, FakeScreenSaver(calls))
            .unwrap()
            .build()
            .unwrap();
        service
            .request_name_with_flags(NAME, RequestNameFlags::ReplaceExisting.into())
            .unwrap();
        service
    }

    #[test]
    fn a_release_is_sent_even_when_no_thread_can_be_started() {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let _service = replacement(&bus.1, calls);
        let client = connection::Builder::address(bus.1.as_str())
            .unwrap()
            .build()
            .unwrap();
        let held = inhibit(&client, NAME).expect("a hold");
        assert!(received.recv().unwrap().starts_with("Inhibit"));
        release_with(&client, held, mpsc::channel().0, |_| {
            Err(std::io::Error::other("no more threads"))
        });
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(5))
                .expect("the release is still sent"),
            "UnInhibit 7"
        );
    }

    /// Allows one hold at a time, and takes a moment to release it.
    struct OneHold {
        calls: mpsc::Sender<String>,
        held: std::sync::atomic::AtomicBool,
    }

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl OneHold {
        fn inhibit(&self, _application: String, _reason: String) -> zbus::fdo::Result<u32> {
            if self.held.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let _ = self.calls.send("refused".into());
                return Err(zbus::fdo::Error::LimitsExceeded("one hold".into()));
            }
            let _ = self.calls.send("held".into());
            Ok(7)
        }

        async fn un_inhibit(&self, _cookie: u32) {
            Timer::after(Duration::from_millis(500)).await;
            self.held.store(false, std::sync::atomic::Ordering::SeqCst);
            let _ = self.calls.send("released".into());
        }
    }

    #[test]
    fn playback_holds_again_once_the_old_release_has_gone_through() {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let _service = connection::Builder::address(bus.1.as_str())
            .unwrap()
            .name(NAME)
            .unwrap()
            .serve_at(
                PATH,
                OneHold {
                    calls,
                    held: false.into(),
                },
            )
            .unwrap()
            .build()
            .unwrap();
        let next = || received.recv_timeout(Duration::from_secs(5));
        // The test carries the worker's own notices to it, to know when the
        // reply to the first question is ahead of everything sent after.
        let (events, queue) = mpsc::channel();
        let (notify, notices) = mpsc::channel();
        let (answered, stored) = mpsc::channel();
        let address = bus.1.clone();
        let echo = notify.clone();
        std::thread::spawn(move || run(Some(&address), &queue, &echo));
        let forward = events.clone();
        std::thread::spawn(move || {
            for notice in notices {
                let reply = matches!(notice, Event::Answered(..));
                if forward.send(notice).is_err() {
                    break;
                }
                if reply {
                    let _ = answered.send(());
                }
            }
        });
        events.send(Event::Wanted(true)).unwrap();
        assert_eq!(next().unwrap(), "held");
        stored.recv_timeout(Duration::from_secs(5)).unwrap();
        events.send(Event::Wanted(false)).unwrap();
        events.send(Event::Wanted(true)).unwrap();
        // The new request may arrive while the old hold is still counted.
        loop {
            if next().expect("a hold after the release") == "released" {
                break;
            }
        }
        assert_eq!(next().expect("playback is held again"), "held");
    }

    /// Takes `delay` to answer `Inhibit`.
    struct SlowScreenSaver {
        calls: mpsc::Sender<String>,
        delay: Duration,
    }

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl SlowScreenSaver {
        async fn inhibit(&self, _application: String, _reason: String) -> u32 {
            let _ = self.calls.send("asked".into());
            Timer::after(self.delay).await;
            7
        }

        fn un_inhibit(&self, cookie: u32) {
            let _ = self.calls.send(format!("UnInhibit {cookie}"));
        }
    }

    /// A slow screen saver that lets a successor take the name.
    fn slow_saver(address: &str, calls: mpsc::Sender<String>, delay: Duration) -> Connection {
        let saver = connection::Builder::address(address)
            .unwrap()
            .serve_at(PATH, SlowScreenSaver { calls, delay })
            .unwrap()
            .build()
            .unwrap();
        saver
            .request_name_with_flags(NAME, RequestNameFlags::AllowReplacement.into())
            .unwrap();
        saver
    }

    /// Take the name from whoever allows it.
    fn successor(address: &str, calls: mpsc::Sender<String>) -> Connection {
        let saver = connection::Builder::address(address)
            .unwrap()
            .serve_at(PATH, FakeScreenSaver(calls))
            .unwrap()
            .build()
            .unwrap();
        saver
            .request_name_with_flags(NAME, RequestNameFlags::ReplaceExisting.into())
            .unwrap();
        saver
    }

    #[test]
    fn a_silent_screen_saver_does_not_keep_the_worker_from_its_successor() {
        let bus = private_bus();
        let (first_calls, first) = mpsc::channel();
        let _silent = slow_saver(&bus.1, first_calls, Duration::from_secs(60));
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        assert_eq!(first.recv_timeout(Duration::from_secs(5)).unwrap(), "asked");
        let (second_calls, second) = mpsc::channel();
        let _successor = successor(&bus.1, second_calls);
        assert!(second
            .recv_timeout(Duration::from_secs(5))
            .expect("the successor is asked for the hold")
            .starts_with("Inhibit"));
    }

    #[test]
    fn a_late_cookie_is_given_back_to_the_instance_that_issued_it() {
        let bus = private_bus();
        let (first_calls, first) = mpsc::channel();
        let _slow = slow_saver(&bus.1, first_calls, Duration::from_millis(600));
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        assert_eq!(first.recv_timeout(Duration::from_secs(5)).unwrap(), "asked");
        inhibitor.set(false);
        assert_eq!(
            first.recv_timeout(Duration::from_secs(5)).unwrap(),
            "UnInhibit 7"
        );
    }

    #[test]
    fn an_instance_that_regains_the_name_keeps_its_new_hold() {
        let bus = private_bus();
        let (first_calls, first) = mpsc::channel();
        let original = connection::Builder::address(bus.1.as_str())
            .unwrap()
            .serve_at(PATH, FakeScreenSaver(first_calls))
            .unwrap()
            .build()
            .unwrap();
        original
            .request_name_with_flags(NAME, RequestNameFlags::AllowReplacement.into())
            .unwrap();
        let next = || first.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        assert!(next().starts_with("Inhibit"));

        let (second_calls, second) = mpsc::channel();
        let replacing = successor(&bus.1, second_calls);
        assert!(second
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .starts_with("Inhibit"));
        assert_eq!(next(), "UnInhibit 7");

        // The replacement leaves and the name goes back to the original.
        drop(replacing);
        assert!(next().starts_with("Inhibit"));
        assert!(
            first.recv_timeout(Duration::from_secs(1)).is_err(),
            "the new hold is kept, not given back and asked again"
        );
    }

    /// Answers the first `Inhibit` with a refusal, or not at all, and grants
    /// the ones after it.
    struct FirstFails {
        calls: mpsc::Sender<String>,
        asked: std::sync::atomic::AtomicUsize,
        first_wait: Duration,
    }

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl FirstFails {
        async fn inhibit(&self, _application: String, _reason: String) -> zbus::fdo::Result<u32> {
            let asked = self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = self.calls.send("asked".into());
            if asked > 0 {
                return Ok(7);
            }
            Timer::after(self.first_wait).await;
            Err(zbus::fdo::Error::LimitsExceeded("full".into()))
        }
    }

    struct NeverAnswers(mpsc::Sender<String>);

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl NeverAnswers {
        async fn inhibit(
            &self,
            _application: String,
            _reason: String,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> u32 {
            let _ = self.0.send(header.sender().unwrap().to_string());
            std::future::pending().await
        }
    }

    fn never_answers(address: &str, calls: mpsc::Sender<String>) -> Connection {
        connection::Builder::address(address)
            .unwrap()
            .serve_at(PATH, NeverAnswers(calls))
            .unwrap()
            .name(NAME)
            .unwrap()
            .build()
            .unwrap()
    }

    fn first_fails(address: &str, calls: mpsc::Sender<String>, first_wait: Duration) -> Connection {
        connection::Builder::address(address)
            .unwrap()
            .serve_at(
                PATH,
                FirstFails {
                    calls,
                    asked: 0.into(),
                    first_wait,
                },
            )
            .unwrap()
            .name(NAME)
            .unwrap()
            .build()
            .unwrap()
    }

    /// Pause and resume `after` the first question, and expect a second one.
    fn asked_again_after_pause_and_resume(first_wait: Duration, after: Duration) {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let _service = first_fails(&bus.1, calls, first_wait);
        let next = || received.recv_timeout(Duration::from_secs(10));
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        assert_eq!(next().unwrap(), "asked");
        std::thread::sleep(after);
        inhibitor.set(false);
        inhibitor.set(true);
        assert_eq!(next().expect("asked again"), "asked");
    }

    #[test]
    fn a_resume_during_a_question_that_is_then_refused_asks_again() {
        asked_again_after_pause_and_resume(Duration::from_millis(600), Duration::ZERO);
    }

    #[test]
    fn an_unanswered_question_is_given_up_so_a_resume_asks_again() {
        asked_again_after_pause_and_resume(
            Duration::from_secs(600),
            RELEASE_WAIT + Duration::from_secs(1),
        );
    }

    #[test]
    fn questions_left_with_one_owner_do_not_stop_its_successor_being_asked() {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let silent = never_answers(&bus.1, calls);
        let next = || received.recv_timeout(Duration::from_secs(10));
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        next().unwrap();
        for _ in 1..MOST_UNANSWERED {
            std::thread::sleep(INHIBIT_WAIT + Duration::from_millis(100));
            inhibitor.set(false);
            inhibitor.set(true);
            next().unwrap();
        }
        // The silent one gives up the name but stays connected.
        silent.release_name(NAME).unwrap();
        let (later_calls, later) = mpsc::channel();
        let _next_owner = successor(&bus.1, later_calls);
        assert!(later
            .recv_timeout(Duration::from_secs(5))
            .expect("the successor is asked")
            .starts_with("Inhibit"));
    }

    #[test]
    fn silent_screen_savers_in_turn_do_not_pile_up_questions() {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let next = || received.recv_timeout(Duration::from_secs(10));
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        let mut silent = Vec::new();
        let mut askers = Vec::new();
        for turn in 0..=MOST_PENDING {
            let service = never_answers(&bus.1, calls.clone());
            if turn == 0 {
                inhibitor.set(true);
            }
            askers.push(next().expect("each new owner is asked"));
            // It gives up the name but stays connected.
            service.release_name(NAME).unwrap();
            silent.push(service);
        }
        let last = askers.pop().unwrap();
        assert!(askers.iter().all(|asker| *asker == askers[0]));
        assert_ne!(last, askers[0], "the questions left are dropped");
        // The bus sees the old connection go, and with it anything it held.
        let daemon = DBusProxy::new(&silent[0]).unwrap();
        let old = BusName::try_from(askers[0].as_str()).unwrap();
        for _ in 0..500 {
            if !daemon.name_has_owner(old.clone()).unwrap() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the old connection is still on the bus");
    }

    #[test]
    fn a_release_that_is_never_answered_is_given_up() {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let (let_go, gate) = mpsc::channel();
        let _service = connection::Builder::address(bus.1.as_str())
            .unwrap()
            .name(NAME)
            .unwrap()
            .serve_at(
                PATH,
                StuckRelease {
                    calls,
                    gate: Mutex::new(gate),
                },
            )
            .unwrap()
            .build()
            .unwrap();
        let client = connection::Builder::address(bus.1.as_str())
            .unwrap()
            .build()
            .unwrap();
        let held = inhibit(&client, NAME).expect("a hold");
        let releasing = release(&client, held, mpsc::channel().0).expect("a release thread");
        let started = std::time::Instant::now();
        while !releasing.is_finished() && started.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        let gave_up = releasing.is_finished();
        drop((let_go, received));
        assert!(gave_up, "the release is still waiting for an answer");
    }

    #[test]
    fn a_release_that_is_never_answered_does_not_keep_the_worker_from_the_new_owner() {
        let bus = private_bus();
        let (old_calls, old_received) = mpsc::channel();
        let (let_go, gate) = mpsc::channel();
        let old = connection::Builder::address(bus.1.as_str())
            .unwrap()
            .serve_at(
                PATH,
                StuckRelease {
                    calls: old_calls,
                    gate: Mutex::new(gate),
                },
            )
            .unwrap()
            .build()
            .unwrap();
        old.request_name_with_flags(NAME, RequestNameFlags::AllowReplacement.into())
            .unwrap();
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        assert!(old_received
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .starts_with("Inhibit"));

        // Playback stops. The old instance receives the release and never answers.
        inhibitor.set(false);
        assert_eq!(
            old_received
                .recv_timeout(Duration::from_secs(10))
                .expect("the release reaches the old instance"),
            "UnInhibit 7"
        );

        // The name moves to a new owner and playback starts again: the new
        // owner must be asked although the release is still unanswered.
        let (new_calls, new_received) = mpsc::channel();
        let _new = replacement(&bus.1, new_calls);
        inhibitor.set(true);
        assert_eq!(
            new_received
                .recv_timeout(Duration::from_secs(5))
                .expect("the worker is not stuck in the unanswered release"),
            "Inhibit SLOPOS Media: Playing a video"
        );
        let_go.send(()).unwrap();
    }

    #[test]
    fn a_hold_is_given_back_to_the_instance_that_issued_it_when_the_name_moves() {
        let bus = private_bus();
        let (old_calls, old_received) = mpsc::channel();
        let old = connection::Builder::address(bus.1.as_str())
            .unwrap()
            .serve_at(PATH, FakeScreenSaver(old_calls))
            .unwrap()
            .build()
            .unwrap();
        old.request_name_with_flags(NAME, RequestNameFlags::AllowReplacement.into())
            .unwrap();
        let mut inhibitor = IdleInhibitor::at(Some(bus.1.clone()));
        inhibitor.set(true);
        assert!(old_received
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .starts_with("Inhibit"));

        // The old instance is still connected when the name moves away from it.
        let (new_calls, new_received) = mpsc::channel();
        let _new = replacement(&bus.1, new_calls);
        assert!(new_received
            .recv_timeout(Duration::from_secs(10))
            .expect("the replacement is asked for the hold")
            .starts_with("Inhibit"));
        assert_eq!(
            old_received
                .recv_timeout(Duration::from_secs(10))
                .expect("the old instance gets its cookie back"),
            "UnInhibit 7"
        );

        inhibitor.set(false);
        assert_eq!(
            new_received.recv_timeout(Duration::from_secs(10)).unwrap(),
            "UnInhibit 7",
            "the replacement's own cookie is released to it"
        );
        drop(old);
    }
}
