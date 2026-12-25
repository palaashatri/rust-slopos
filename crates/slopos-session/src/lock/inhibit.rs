//! `org.freedesktop.ScreenSaver`, served by the idle watcher, so that a video
//! or a presentation can hold off the automatic lock. Browsers, players and
//! the GTK portal use this interface.
//!
//! An inhibition belongs to the bus connection that asked for it and ends with
//! it: a player that crashes does not leave the screen unlockable for ever.
//! Only idle locking is held off. An explicit lock and the lock before sleep
//! happen as always. There is no `Lock` or `GetActive` here: this is not a
//! screen saver, and the menu bar tells them apart by `GetActive`.

use std::collections::BTreeMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use zbus::blocking::{connection, fdo::DBusProxy, Connection};
use zbus::fdo::DBusProxy as DBus;
use zbus::names::BusName;

use super::watch::Message;

pub const BUS_NAME: &str = "org.freedesktop.ScreenSaver";
/// Where callers look for the object: the specified path, and the older one
/// some players still use.
pub const OBJECT_PATHS: [&str; 2] = ["/org/freedesktop/ScreenSaver", "/ScreenSaver"];

/// The most inhibitions held at once, so that a looping caller cannot grow the
/// table without bound.
const MOST: usize = 256;

/// Who is holding off the idle lock.
#[derive(Debug, Default)]
pub struct Inhibitors {
    last: u32,
    /// Cookie to the owner's unique bus name.
    held: BTreeMap<u32, String>,
}

impl Inhibitors {
    pub fn add(&mut self, owner: &str) -> Option<u32> {
        if self.held.len() >= MOST {
            return None;
        }
        loop {
            self.last = self.last.wrapping_add(1);
            if self.last != 0 && !self.held.contains_key(&self.last) {
                self.held.insert(self.last, owner.to_owned());
                return Some(self.last);
            }
        }
    }

    /// Release `cookie`, only for the connection that was given it.
    pub fn remove(&mut self, owner: &str, cookie: u32) -> bool {
        let owned = self.held.get(&cookie).is_some_and(|held| held == owner);
        if owned {
            self.held.remove(&cookie);
        }
        owned
    }

    /// Release everything `owner` held. Says whether it held anything.
    pub fn owner_gone(&mut self, owner: &str) -> bool {
        let before = self.held.len();
        self.held.retain(|_, held| held != owner);
        self.held.len() != before
    }

    /// Release everything, whoever held it.
    pub fn clear(&mut self) {
        self.held.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
}

/// The holds as the watcher has yet to hear of them. However often they
/// change, one report is queued at a time, so that session bus callers cannot
/// fill the queue the lock before sleep waits in.
#[derive(Debug, Default)]
pub struct Holds(Mutex<Unheard>);

#[derive(Debug, Default)]
struct Unheard {
    queued: bool,
    held: bool,
    released: bool,
}

/// What the watcher hears on `Message::HoldsChanged`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// Something holds off the idle lock now.
    pub held: bool,
    /// The last holder let go since the previous report, even if another has
    /// taken hold again.
    pub released: bool,
}

impl Holds {
    fn changed(&self, held: bool, watcher: &Sender<Message>) {
        let mut unheard = self.0.lock().unwrap_or_else(|error| error.into_inner());
        unheard.released |= unheard.held && !held;
        unheard.held = held;
        if !unheard.queued {
            unheard.queued = true;
            let _ = watcher.send(Message::HoldsChanged);
        }
    }

    /// Take the report that is due. The next change queues another.
    pub fn take(&self) -> Report {
        let mut unheard = self.0.lock().unwrap_or_else(|error| error.into_inner());
        unheard.queued = false;
        Report {
            held: unheard.held,
            released: std::mem::take(&mut unheard.released),
        }
    }
}

/// The table and the watcher it reports to.
#[derive(Debug)]
struct Shared {
    held: Mutex<Inhibitors>,
    holds: Arc<Holds>,
    watcher: Sender<Message>,
}

impl Shared {
    /// Change the table and tell the watcher, under one lock so that two
    /// changes cannot be reported out of order. A call that changes nothing is
    /// not reported.
    fn change<T>(&self, change: impl FnOnce(&mut Inhibitors) -> T) -> T {
        let mut held: MutexGuard<'_, Inhibitors> =
            self.held.lock().unwrap_or_else(|error| error.into_inner());
        // An addition moves `last`; a removal changes the length.
        let before = (held.held.len(), held.last);
        let result = change(&mut held);
        if (held.held.len(), held.last) != before {
            self.holds.changed(!held.is_empty(), &self.watcher);
        }
        result
    }
}

struct ScreenSaver {
    shared: Arc<Shared>,
}

fn caller(header: &zbus::message::Header<'_>) -> zbus::fdo::Result<String> {
    header
        .sender()
        .map(ToString::to_string)
        .ok_or_else(|| zbus::fdo::Error::Failed("the caller has no bus name".into()))
}

async fn is_on_the_bus(connection: &zbus::Connection, owner: &str) -> bool {
    let Ok(name) = BusName::try_from(owner) else {
        return false;
    };
    match DBus::new(connection).await {
        Ok(bus) => bus.name_has_owner(name).await.unwrap_or(false),
        Err(_) => false,
    }
}

#[zbus::interface(name = "org.freedesktop.ScreenSaver")]
impl ScreenSaver {
    async fn inhibit(
        &self,
        application_name: String,
        reason_for_inhibit: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<u32> {
        let owner = caller(&header)?;
        let cookie = self
            .shared
            .change(|held| held.add(&owner))
            .ok_or_else(|| zbus::fdo::Error::LimitsExceeded("too many inhibitions".into()))?;
        // A caller that sends this and leaves can be seen leaving before this
        // runs. Ask after recording: a departure after that is reported.
        if !is_on_the_bus(connection, &owner).await {
            self.shared.change(|held| held.owner_gone(&owner));
        }
        log::info!("{application_name} holds off the idle lock: {reason_for_inhibit}");
        Ok(cookie)
    }

    fn un_inhibit(
        &self,
        cookie: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let owner = caller(&header)?;
        if self.shared.change(|held| held.remove(&owner, cookie)) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::InvalidArgs(format!(
                "no inhibition {cookie} of yours"
            )))
        }
    }
}

/// The service on the bus, for as long as this lives.
pub struct Service {
    _connection: Connection,
}

/// Serve on the session bus, or on the bus at `address` (tests). Fails when
/// another screen saver already owns the name, which is then left to it.
pub fn serve(
    address: Option<&str>,
    watcher: Sender<Message>,
    holds: Arc<Holds>,
) -> zbus::Result<Service> {
    let builder = match address {
        Some(address) => connection::Builder::address(address)?,
        None => connection::Builder::session()?,
    };
    let shared = Arc::new(Shared {
        held: Mutex::default(),
        holds,
        watcher,
    });
    let mut builder = builder;
    for path in OBJECT_PATHS {
        builder = builder.serve_at(
            path,
            ScreenSaver {
                shared: Arc::clone(&shared),
            },
        )?;
    }
    let connection = builder.build()?;
    // Watched before the name is taken, so no caller can leave unnoticed.
    let proxy = DBusProxy::new(&connection)?;
    let gone = proxy.receive_name_owner_changed()?;
    thread::Builder::new()
        .name("slopos-inhibit".into())
        .spawn(move || {
            for signal in gone {
                let Ok(change) = signal.args() else {
                    continue;
                };
                if change.new_owner().is_none() {
                    let owner = change.name().to_string();
                    shared.change(|held| held.owner_gone(&owner));
                }
            }
            // The stream ends only when the bus connection does. Nothing can
            // release what is still held now, so it is all let go, and the
            // watcher is told the hold is over.
            shared.change(Inhibitors::clear);
        })
        .map_err(zbus::Error::from)?;
    connection.request_name_with_flags(BUS_NAME, zbus::fdo::RequestNameFlags::DoNotQueue.into())?;
    Ok(Service {
        _connection: connection,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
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

    /// A player: its own connection to the bus.
    fn player(bus: &Bus) -> Connection {
        connection::Builder::address(bus.1.as_str())
            .unwrap()
            .build()
            .unwrap()
    }

    fn call<B>(player: &Connection, path: &str, method: &str, body: &B) -> zbus::Result<u32>
    where
        B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
    {
        let reply = player.call_method(Some(BUS_NAME), path, Some(BUS_NAME), method, body)?;
        Ok(reply.body().deserialize().unwrap_or(0))
    }

    fn inhibit(player: &Connection, path: &str) -> u32 {
        call(player, path, "Inhibit", &("test", "playing a video")).unwrap()
    }

    /// The next report that says `inhibited`.
    fn reported(messages: &Receiver<Message>, holds: &Holds, inhibited: bool) {
        loop {
            match messages.recv_timeout(Duration::from_secs(10)) {
                Ok(Message::HoldsChanged) if holds.take().held == inhibited => return,
                Ok(Message::HoldsChanged) => {}
                other => panic!("waiting for a hold to be {inhibited}, got {other:?}"),
            }
        }
    }

    #[test]
    fn however_often_the_holds_change_one_report_is_queued() {
        let (watcher, messages) = mpsc::channel();
        let shared = Shared {
            held: Mutex::default(),
            holds: Arc::default(),
            watcher,
        };
        for _ in 0..1000 {
            let cookie = shared.change(|held| held.add(":1.7")).unwrap();
            shared.change(|held| held.remove(":1.7", cookie));
        }
        assert_eq!(messages.try_iter().count(), 1);
        let report = Report {
            held: false,
            released: true,
        };
        assert_eq!(shared.holds.take(), report);
    }

    #[test]
    fn a_player_holds_off_the_lock_until_it_releases_it() {
        let holds = Arc::<Holds>::default();
        let bus = private_bus();
        let (watcher, messages) = mpsc::channel();
        let _service = serve(Some(&bus.1), watcher, Arc::clone(&holds)).unwrap();
        for path in OBJECT_PATHS {
            let player = player(&bus);
            let cookie = inhibit(&player, path);
            assert_ne!(cookie, 0);
            reported(&messages, &holds, true);
            call(&player, path, "UnInhibit", &cookie).unwrap();
            reported(&messages, &holds, false);
        }
    }

    #[test]
    fn calls_that_change_nothing_are_not_reported_to_the_watcher() {
        let holds = Arc::<Holds>::default();
        let bus = private_bus();
        let (watcher, messages) = mpsc::channel();
        let _service = serve(Some(&bus.1), watcher, Arc::clone(&holds)).unwrap();
        let idle = player(&bus);
        assert!(call(&idle, OBJECT_PATHS[0], "UnInhibit", &99u32).is_err());
        drop(idle);
        assert!(messages.recv_timeout(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_player_that_goes_away_releases_what_it_held() {
        let holds = Arc::<Holds>::default();
        let bus = private_bus();
        let (watcher, messages) = mpsc::channel();
        let _service = serve(Some(&bus.1), watcher, Arc::clone(&holds)).unwrap();
        let crashing = player(&bus);
        inhibit(&crashing, OBJECT_PATHS[0]);
        reported(&messages, &holds, true);
        drop(crashing);
        reported(&messages, &holds, false);
    }

    #[test]
    fn a_player_that_leaves_without_waiting_holds_nothing() {
        let holds = Arc::<Holds>::default();
        let bus = private_bus();
        let (watcher, messages) = mpsc::channel();
        let _service = serve(Some(&bus.1), watcher, Arc::clone(&holds)).unwrap();
        for _ in 0..100 {
            let hasty = player(&bus);
            let message = zbus::message::Message::method(OBJECT_PATHS[0], "Inhibit")
                .unwrap()
                .destination(BUS_NAME)
                .unwrap()
                .interface(BUS_NAME)
                .unwrap()
                .build(&("test", "gone at once"))
                .unwrap();
            zbus::block_on(hasty.inner().send(&message)).unwrap();
        }
        // Whatever order the work was done in, nothing is left held.
        let mut last = None;
        while let Ok(Message::HoldsChanged) = messages.recv_timeout(Duration::from_secs(2)) {
            last = Some(holds.take().held);
        }
        assert_eq!(last, Some(false));
    }

    #[test]
    fn holds_end_with_the_bus_connection() {
        let holds = Arc::<Holds>::default();
        let mut bus = private_bus();
        let (watcher, messages) = mpsc::channel();
        let _service = serve(Some(&bus.1), watcher, Arc::clone(&holds)).unwrap();
        let playing = player(&bus);
        inhibit(&playing, OBJECT_PATHS[0]);
        reported(&messages, &holds, true);
        // The session bus goes away while the video still plays.
        let _ = bus.0.kill();
        let _ = bus.0.wait();
        reported(&messages, &holds, false);
    }

    #[test]
    fn nobody_can_release_another_players_inhibition() {
        let holds = Arc::<Holds>::default();
        let bus = private_bus();
        let (watcher, messages) = mpsc::channel();
        let _service = serve(Some(&bus.1), watcher, Arc::clone(&holds)).unwrap();
        let playing = player(&bus);
        let cookie = inhibit(&playing, OBJECT_PATHS[0]);
        reported(&messages, &holds, true);
        let other = player(&bus);
        assert!(call(&other, OBJECT_PATHS[0], "UnInhibit", &cookie).is_err());
        assert!(messages.recv_timeout(Duration::from_secs(1)).is_err());
        // It is still held: its owner can release it.
        call(&playing, OBJECT_PATHS[0], "UnInhibit", &cookie).unwrap();
        reported(&messages, &holds, false);
    }

    #[test]
    fn a_name_another_screen_saver_owns_is_left_to_it() {
        let bus = private_bus();
        let (first, _messages) = mpsc::channel();
        let _service = serve(Some(&bus.1), first, Arc::default()).unwrap();
        let (second, _messages) = mpsc::channel();
        assert!(serve(Some(&bus.1), second, Arc::default()).is_err());
    }

    #[test]
    fn the_table_is_bounded() {
        let mut held = Inhibitors::default();
        for _ in 0..MOST {
            assert!(held.add(":1.1").is_some());
        }
        assert_eq!(held.add(":1.1"), None);
        assert!(held.owner_gone(":1.1"));
        assert!(held.is_empty());
    }
}
