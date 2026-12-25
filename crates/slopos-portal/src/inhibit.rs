//! `org.freedesktop.impl.portal.Inhibit`: what xdg-desktop-portal calls when a
//! sandboxed application asks to hold something off. SLOPOS can hold off one
//! thing, the idle lock, through the lock watcher's
//! `org.freedesktop.ScreenSaver` service. Logout, user switching and suspend
//! are not held off, and a request for only those is refused rather than
//! answered as if it were honoured.
//!
//! The Request exported at `handle` stays until the frontend closes it, or
//! until the frontend itself leaves the bus.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::future::{select, Either, FutureExt};

use zbus::message::Header;
use zbus::names::BusName;
use zbus::zvariant::OwnedObjectPath;
use zbus::{fdo, interface, Connection};

use crate::request::OptionMap;

/// The `flags` bit for "the session going idle".
pub const IDLE: u32 = 8;

const SAVER: &str = "org.freedesktop.ScreenSaver";
const SAVER_PATH: &str = "/org/freedesktop/ScreenSaver";
/// How long the screen saver may take. Nothing else is dispatched meanwhile.
const SAVER_WAIT: Duration = Duration::from_secs(5);

/// One request that has not been closed.
struct Holding {
    /// The bus name that asked: only it may close, and leaving the bus closes.
    creator: String,
    /// The screen saver's cookie, once it has answered.
    cookie: Option<u32>,
}

type Held = Arc<Mutex<HashMap<OwnedObjectPath, Holding>>>;

fn lock(held: &Held) -> MutexGuard<'_, HashMap<OwnedObjectPath, Holding>> {
    held.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub struct InhibitPortal {
    held: Held,
    /// A connection of its own for calling the screen saver. `Inhibit` is
    /// dispatched inline, and a reply arriving on the serving connection
    /// could be stuck behind the calls queued up meanwhile.
    saver: Connection,
}

/// End the request at `handle`: unexport it and give the cookie back.
async fn release(
    connection: &Connection,
    saver: &Connection,
    held: &Held,
    handle: &OwnedObjectPath,
) {
    let Some(holding) = lock(held).remove(handle) else {
        return;
    };
    let _ = connection
        .object_server()
        .remove::<InhibitRequest, _>(handle.as_ref())
        .await;
    if let Some(cookie) = holding.cookie {
        un_inhibit(saver, cookie).await;
    }
}

async fn is_on_the_bus(connection: &Connection, name: &str) -> bool {
    let Ok(name) = BusName::try_from(name) else {
        return false;
    };
    match zbus::fdo::DBusProxy::new(connection).await {
        Ok(bus) => bus.name_has_owner(name).await.unwrap_or(false),
        Err(_) => false,
    }
}

/// Ask the screen saver for a cookie, waiting at most [`SAVER_WAIT`].
async fn ask(saver: &Connection, app_id: &str, reason: &str) -> Result<u32, String> {
    let (connection, app_id, reason) = (saver.clone(), app_id.to_owned(), reason.to_owned());
    let call = async move {
        connection
            .call_method(
                Some(SAVER),
                SAVER_PATH,
                Some(SAVER),
                "Inhibit",
                &(app_id, reason),
            )
            .await
            .and_then(|reply| reply.body().deserialize::<u32>())
    }
    .boxed();
    match select(call, async_io::Timer::after(SAVER_WAIT)).await {
        Either::Left((reply, _)) => reply.map_err(|error| error.to_string()),
        Either::Right((_, late)) => {
            // Nobody is waiting for it any more: give it back if it comes.
            let connection = saver.clone();
            saver
                .executor()
                .spawn(
                    async move {
                        if let Ok(cookie) = late.await {
                            un_inhibit(&connection, cookie).await;
                        }
                    },
                    "late inhibition",
                )
                .detach();
            Err("the screen saver did not answer".into())
        }
    }
}

async fn un_inhibit(connection: &Connection, cookie: u32) {
    if let Err(error) = connection
        .call_method(Some(SAVER), SAVER_PATH, Some(SAVER), "UnInhibit", &cookie)
        .await
    {
        log::warn!("cannot release the idle lock: {error}");
    }
}

/// `org.freedesktop.impl.portal.Request` for one inhibition.
struct InhibitRequest {
    held: Held,
    saver: Connection,
    handle: OwnedObjectPath,
    creator: String,
}

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl InhibitRequest {
    async fn close(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) -> fdo::Result<()> {
        if header.sender().map(|sender| sender.as_str()) != Some(self.creator.as_str()) {
            return Err(fdo::Error::AccessDenied(
                "only the application that made the request may close it".into(),
            ));
        }
        release(connection, &self.saver, &self.held, &self.handle).await;
        Ok(())
    }
}

/// Release what a caller held when it leaves the bus without closing.
fn watch_callers(connection: &Connection, saver: Connection, held: Held) -> zbus::Result<()> {
    let connection = connection.clone();
    let blocking = zbus::blocking::Connection::from(connection.clone());
    let changes = zbus::blocking::fdo::DBusProxy::new(&blocking)?.receive_name_owner_changed()?;
    std::thread::Builder::new()
        .name("portal-inhibit".into())
        .spawn(move || {
            for change in changes {
                let Ok(change) = change.args() else {
                    continue;
                };
                if change.new_owner().is_some() {
                    continue;
                }
                let gone = change.name().to_string();
                let handles: Vec<OwnedObjectPath> = lock(&held)
                    .iter()
                    .filter(|(_, holding)| holding.creator == gone)
                    .map(|(handle, _)| handle.clone())
                    .collect();
                for handle in handles {
                    zbus::block_on(release(&connection, &saver, &held, &handle));
                }
            }
        })
        .map_err(zbus::Error::from)?;
    Ok(())
}

/// Export the portal on `connection`, calling the screen saver over `saver`,
/// which must be a second connection to the same bus.
pub fn serve_on(connection: &Connection, saver: Connection) -> zbus::Result<()> {
    let portal = InhibitPortal {
        held: Held::default(),
        saver: saver.clone(),
    };
    watch_callers(connection, saver, portal.held.clone())?;
    zbus::block_on(
        connection
            .object_server()
            .at(crate::service::OBJECT_PATH, portal),
    )?;
    Ok(())
}

// Dispatched inline, in message order: the frontend sends Request.Close right
// behind Inhibit, and a spawned Inhibit would not have exported the Request by
// the time Close looks for it. zbus 4.4 has this attribute inverted (`true`
// means inline; 5.x fixed it). The back-to-back test below holds it.
#[interface(name = "org.freedesktop.impl.portal.Inhibit", spawn = true)]
impl InhibitPortal {
    // The argument list is fixed by the Inhibit interface.
    #[allow(clippy::too_many_arguments)]
    async fn inhibit(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        handle: OwnedObjectPath,
        app_id: &str,
        _window: &str,
        flags: u32,
        options: OptionMap<'_>,
    ) -> fdo::Result<()> {
        if flags & IDLE == 0 {
            return Err(fdo::Error::NotSupported(
                "SLOPOS can hold off only the idle lock".into(),
            ));
        }
        let creator = header
            .sender()
            .map(ToString::to_string)
            .ok_or_else(|| fdo::Error::Failed("the caller has no bus name".into()))?;
        {
            let mut held = lock(&self.held);
            if held.contains_key(&handle) {
                return Err(fdo::Error::Failed(format!(
                    "a request already exists at {handle}"
                )));
            }
            held.insert(
                handle.clone(),
                Holding {
                    creator: creator.clone(),
                    cookie: None,
                },
            );
        }
        // The caller's departure can have been seen before it was recorded
        // above. Asked after recording: a later departure is reported.
        if !is_on_the_bus(&self.saver, &creator).await {
            lock(&self.held).remove(&handle);
            return Err(fdo::Error::Failed("the caller has left".into()));
        }
        // Exported before the screen saver is asked, so that a Close which
        // arrives meanwhile is not lost.
        let request = InhibitRequest {
            held: self.held.clone(),
            saver: self.saver.clone(),
            handle: handle.clone(),
            creator,
        };
        let added = connection
            .object_server()
            .at(handle.as_ref(), request)
            .await;
        if !matches!(added, Ok(true)) {
            lock(&self.held).remove(&handle);
            return Err(fdo::Error::Failed(format!("cannot export {handle}")));
        }
        let reason = options
            .get("reason")
            .and_then(|value| value.downcast_ref::<&str>().ok())
            .unwrap_or_default();
        let cookie = match ask(&self.saver, app_id, reason).await {
            Ok(cookie) => cookie,
            Err(error) => {
                release(connection, &self.saver, &self.held, &handle).await;
                return Err(fdo::Error::Failed(format!(
                    "nothing here can hold off the idle lock: {error}"
                )));
            }
        };
        let still_wanted = match lock(&self.held).get_mut(&handle) {
            Some(holding) => {
                holding.cookie = Some(cookie);
                true
            }
            None => false,
        };
        if !still_wanted {
            un_inhibit(&self.saver, cookie).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{OBJECT_PATH, REQUEST_INTERFACE};
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;
    use zbus::blocking::{connection, Connection as Blocking};
    use zbus::zvariant::{ObjectPath, Value};

    const INTERFACE: &str = "org.freedesktop.impl.portal.Inhibit";
    const HANDLE: &str = "/org/freedesktop/portal/desktop/request/t/one";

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

    fn connect(bus: &Bus) -> connection::Builder<'_> {
        connection::Builder::address(bus.1.as_str()).unwrap()
    }

    /// Records its calls; `Inhibit` waits at the gate when one is set.
    struct FakeScreenSaver(mpsc::Sender<String>, Gate);

    type Gate = Arc<Mutex<Option<Receiver<()>>>>;

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl FakeScreenSaver {
        fn inhibit(&self, application: String, reason: String) -> u32 {
            let _ = self.0.send(format!("Inhibit {application}: {reason}"));
            if let Some(gate) = self.1.lock().unwrap().take() {
                let _ = gate.recv_timeout(Duration::from_secs(10));
            }
            7
        }

        fn un_inhibit(&self, cookie: u32) {
            let _ = self.0.send(format!("UnInhibit {cookie}"));
        }
    }

    /// The bus, a screen saver that records its calls, and the portal.
    fn setup() -> (Bus, Blocking, Blocking, Receiver<String>) {
        setup_gated(Gate::default())
    }

    fn setup_gated(gate: Gate) -> (Bus, Blocking, Blocking, Receiver<String>) {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let saver = connect(&bus)
            .serve_at("/org/freedesktop/ScreenSaver", FakeScreenSaver(calls, gate))
            .unwrap()
            .name("org.freedesktop.ScreenSaver")
            .unwrap()
            .build()
            .unwrap();
        let portal = connect(&bus).build().unwrap();
        let saver_side = connect(&bus).build().unwrap();
        serve_on(portal.inner(), saver_side.into_inner()).unwrap();
        (bus, saver, portal, received)
    }

    fn next(calls: &Receiver<String>) -> String {
        calls
            .recv_timeout(Duration::from_secs(10))
            .expect("the screen saver was called")
    }

    fn inhibit(frontend: &Blocking, portal: &Blocking, flags: u32) -> zbus::Result<()> {
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("reason", Value::from("a film"));
        frontend
            .call_method(
                portal.unique_name(),
                OBJECT_PATH,
                Some(INTERFACE),
                "Inhibit",
                &(
                    ObjectPath::try_from(HANDLE).unwrap(),
                    "org.example.Player",
                    "",
                    flags,
                    options,
                ),
            )
            .map(drop)
    }

    fn close(frontend: &Blocking, portal: &Blocking) -> zbus::Result<()> {
        frontend
            .call_method(
                portal.unique_name(),
                HANDLE,
                Some(REQUEST_INTERFACE),
                "Close",
                &(),
            )
            .map(drop)
    }

    #[test]
    fn the_idle_flag_holds_the_lock_off_until_the_request_is_closed() {
        let (bus, _saver, portal, calls) = setup();
        let frontend = connect(&bus).build().unwrap();
        inhibit(&frontend, &portal, IDLE | 4).unwrap();
        assert_eq!(next(&calls), "Inhibit org.example.Player: a film");
        let other = connect(&bus).build().unwrap();
        assert!(close(&other, &portal).is_err(), "only its creator");
        close(&frontend, &portal).unwrap();
        assert_eq!(next(&calls), "UnInhibit 7");
        // The handle is free again once the object has gone.
        let gone = (0..100).any(|_| {
            let gone = close(&frontend, &portal).is_err();
            if !gone {
                std::thread::sleep(Duration::from_millis(20));
            }
            gone
        });
        assert!(gone, "the Request is unexported after Close");
    }

    #[test]
    fn a_frontend_that_leaves_the_bus_releases_what_it_asked_for() {
        let (bus, _saver, portal, calls) = setup();
        let frontend = connect(&bus).build().unwrap();
        inhibit(&frontend, &portal, IDLE).unwrap();
        next(&calls);
        drop(frontend);
        assert_eq!(next(&calls), "UnInhibit 7");
    }

    #[test]
    fn what_cannot_be_held_off_is_refused() {
        let (bus, _saver, portal, calls) = setup();
        let frontend = connect(&bus).build().unwrap();
        // Logout, user switch and suspend.
        assert!(inhibit(&frontend, &portal, 1 | 2 | 4).is_err());
        assert!(calls.recv_timeout(Duration::from_millis(300)).is_err());
    }

    /// `Inhibit` sent without waiting for its reply, as the frontend does.
    fn send_inhibit(frontend: &Blocking, portal: &Blocking) {
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        let message = zbus::message::Message::method(OBJECT_PATH, "Inhibit")
            .unwrap()
            .destination(portal.unique_name().unwrap().to_owned())
            .unwrap()
            .interface(INTERFACE)
            .unwrap()
            .build(&(
                ObjectPath::try_from(HANDLE).unwrap(),
                "org.example.Player",
                "",
                IDLE,
                options,
            ))
            .unwrap();
        zbus::block_on(frontend.inner().send(&message)).unwrap();
    }

    #[test]
    fn a_close_sent_right_behind_inhibit_is_not_lost() {
        let (bus, _saver, portal, calls) = setup();
        let frontend = connect(&bus).build().unwrap();
        for _ in 0..20 {
            send_inhibit(&frontend, &portal);
            close(&frontend, &portal).expect("the Request exists by then");
            assert!(next(&calls).starts_with("Inhibit"));
            assert_eq!(next(&calls), "UnInhibit 7");
        }
    }

    #[test]
    fn a_frontend_that_leaves_at_once_holds_nothing() {
        let (bus, _saver, portal, calls) = setup();
        for _ in 0..50 {
            let hasty = connect(&bus).build().unwrap();
            send_inhibit(&hasty, &portal);
        }
        let (mut taken, mut given_back) = (0, 0);
        while let Ok(call) = calls.recv_timeout(Duration::from_secs(2)) {
            if call.starts_with("Inhibit") {
                taken += 1;
            } else {
                given_back += 1;
            }
        }
        assert_eq!(taken, given_back);
    }

    #[test]
    fn a_frontend_that_leaves_before_the_screen_saver_answers_releases() {
        let (open, gate) = mpsc::channel();
        let (bus, _saver, portal, calls) = setup_gated(Arc::new(Mutex::new(Some(gate))));
        let frontend = connect(&bus).build().unwrap();
        send_inhibit(&frontend, &portal);
        next(&calls);
        drop(frontend);
        std::thread::sleep(Duration::from_millis(200));
        open.send(()).unwrap();
        assert_eq!(next(&calls), "UnInhibit 7");
    }
}
