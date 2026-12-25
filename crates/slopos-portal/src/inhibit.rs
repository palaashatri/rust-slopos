//! `org.freedesktop.impl.portal.Inhibit`: what xdg-desktop-portal calls when a
//! sandboxed application asks to hold something off. SLOPOS can hold off one
//! thing, the idle lock, through the lock watcher's
//! `org.freedesktop.ScreenSaver` service. Logout, user switching and suspend
//! are not held off, and a request for only those is refused rather than
//! answered as if it were honoured.
//!
//! The Request exported at `handle` stays until the frontend closes it, or
//! until the frontend itself leaves the bus. Nothing waits on the screen saver
//! on the serving connection: `Inhibit` only records and exports the request,
//! and the screen saver is asked in the background. A cookie is remembered
//! with the unique name of the instance that issued it, and given back only to
//! that instance, so a watcher that was replaced never releases a hold made by
//! its successor.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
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
/// How long the screen saver may take to answer a call. Past that the call is
/// left to finish in the background and nothing waits for it.
#[cfg(not(test))]
const SAVER_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const SAVER_WAIT: Duration = Duration::from_millis(800);
/// How long the bus may take to answer a question asked during `Inhibit`.
const BUS_WAIT: Duration = Duration::from_secs(2);

/// Tells one exported Request from an earlier one at the same handle.
static SERIALS: AtomicU64 = AtomicU64::new(1);

fn next_serial() -> u64 {
    SERIALS.fetch_add(1, Ordering::Relaxed)
}

/// Held while a Request object is exported or taken down. Looking at whose
/// object is at a handle and removing it are two steps; without this, a
/// second cleanup could remove a successor exported between them.
static OBJECTS: LazyLock<futures::lock::Mutex<()>> = LazyLock::new(Default::default);

/// A cookie and the unique bus name of the instance that issued it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Cookie {
    value: u32,
    owner: String,
}

/// One request that has not been closed.
struct Holding {
    /// The bus name that asked: only it may close, and leaving the bus closes.
    creator: String,
    serial: u64,
    /// What the screen saver is asked on the request's behalf.
    app_id: String,
    reason: String,
    /// The screen saver's cookie, while it holds the hold for this request.
    cookie: Option<Cookie>,
    /// A question to the screen saver is in flight.
    asking: bool,
}

type Table = HashMap<OwnedObjectPath, Holding>;
/// What the portal and its background tasks share.
#[derive(Default)]
struct Shared {
    table: Mutex<Table>,
    /// Calls each screen saver, by unique name, has not replied to, including
    /// those nobody waits for any longer.
    unanswered: Mutex<HashMap<String, usize>>,
}

type Held = Arc<Shared>;

/// No `Inhibit` is sent to a screen saver that has this many calls open. A
/// healthy one holds no more than this many inhibitions at all.
#[cfg(not(test))]
const MOST_UNANSWERED: usize = 256;
#[cfg(test)]
const MOST_UNANSWERED: usize = 4;

/// The same across all screen savers, so that one silent instance after
/// another cannot collect calls without end.
const MOST_UNANSWERED_IN_ALL: usize = 2 * MOST_UNANSWERED;

/// One call a screen saver has not replied to yet.
struct Slot {
    held: Held,
    owner: String,
}

impl Slot {
    fn counted(held: &Held, open: &mut HashMap<String, usize>, owner: &str) -> Slot {
        *open.entry(owner.to_owned()).or_default() += 1;
        Slot {
            held: held.clone(),
            owner: owner.to_owned(),
        }
    }

    /// Count a release, which is always sent.
    fn charge(held: &Held, owner: &str) -> Slot {
        let mut open = held.unanswered.lock().unwrap_or_else(|p| p.into_inner());
        Slot::counted(held, &mut open, owner)
    }

    /// Count an `Inhibit`, unless `owner` or all of them have too many open.
    fn admit(held: &Held, owner: &str) -> Option<Slot> {
        let mut open = held.unanswered.lock().unwrap_or_else(|p| p.into_inner());
        let full = open.get(owner).is_some_and(|&n| n >= MOST_UNANSWERED)
            || open.values().sum::<usize>() >= MOST_UNANSWERED_IN_ALL;
        (!full).then(|| Slot::counted(held, &mut open, owner))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self
            .held
            .unanswered
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(n) = open.get_mut(&self.owner) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.owner);
            }
        }
    }
}

fn lock(held: &Held) -> MutexGuard<'_, Table> {
    held.table
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// Remove the holding at `handle`, but only if it is the one with `serial`.
fn take(table: &mut Table, handle: &OwnedObjectPath, serial: u64) -> Option<Holding> {
    if table
        .get(handle)
        .is_some_and(|holding| holding.serial == serial)
    {
        table.remove(handle)
    } else {
        None
    }
}

/// The requests `creator` has open, each with its serial.
fn opened_by(table: &Table, creator: &str) -> Vec<(OwnedObjectPath, u64)> {
    table
        .iter()
        .filter(|(_, holding)| holding.creator == creator)
        .map(|(handle, holding)| (handle.clone(), holding.serial))
        .collect()
}

pub struct InhibitPortal {
    held: Held,
    /// A connection of its own for calling the screen saver. Replies to those
    /// calls must not queue behind the portal calls on the serving connection.
    saver: Connection,
}

/// Answer `call` if it comes within `wait`; past that it is dropped.
async fn within_deadline<T>(
    wait: Duration,
    call: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    match select(call.boxed(), async_io::Timer::after(wait)).await {
        Either::Left((value, _)) => Some(value),
        Either::Right(_) => None,
    }
}

/// Whether `name` has an owner on the bus, answered within [`BUS_WAIT`].
async fn bus_has_owner(connection: &Connection, name: &str) -> bool {
    let connection = connection.clone();
    let name = name.to_owned();
    within_deadline(BUS_WAIT, async move {
        let Ok(name) = BusName::try_from(name) else {
            return false;
        };
        match fdo::DBusProxy::new(&connection).await {
            Ok(bus) => bus.name_has_owner(name).await.unwrap_or(false),
            Err(_) => false,
        }
    })
    .await
    .unwrap_or(false)
}

/// The unique name that owns the screen saver name, or `None` when nobody
/// does. An unanswered question is an error.
async fn saver_owner(connection: &Connection) -> Result<Option<String>, Refusal> {
    let connection = connection.clone();
    let unanswered = || Refusal::Other("the bus did not name a screen saver".into());
    within_deadline(BUS_WAIT, async move {
        let bus = fdo::DBusProxy::new(&connection).await.ok()?;
        let name = BusName::try_from(SAVER).ok()?;
        match bus.get_name_owner(name).await {
            Ok(owner) => Some(Some(owner.to_string())),
            Err(fdo::Error::NameHasNoOwner(_)) => Some(None),
            Err(_) => None,
        }
    })
    .await
    .flatten()
    .ok_or_else(unanswered)
}

/// Whether the screen saver name has moved away from `issuer`. An unanswered
/// question says nothing, so it counts as no.
async fn replaced(connection: &Connection, issuer: &str) -> bool {
    saver_owner(connection)
        .await
        .is_ok_and(|owner| owner.as_deref() != Some(issuer))
}

#[cfg(test)]
thread_local! {
    /// Told once a wait for [`OBJECTS`] on this thread has found it taken.
    static AT_OBJECTS: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> =
        const { std::cell::RefCell::new(None) };
    /// Makes a removal on this thread stop between its check and the removal:
    /// it reports there and waits to be let on.
    static CHECKED: std::cell::RefCell<
        Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    > = const { std::cell::RefCell::new(None) };
}

async fn objects() -> futures::lock::MutexGuard<'static, ()> {
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut waiting = OBJECTS.lock();
    #[cfg(test)]
    if let std::task::Poll::Ready(guard) = futures::poll!(&mut waiting) {
        return guard;
    } else {
        AT_OBJECTS.with(|told| {
            if let Some(told) = told.borrow_mut().take() {
                let _ = told.send(());
            }
        });
    }
    waiting.await
}

/// Take the Request object at `handle` down, but only if it is the one that
/// `serial` made. A successor exported at the same handle is left alone.
async fn unexport(connection: &Connection, handle: &OwnedObjectPath, serial: u64) {
    let _objects = objects().await;
    let object_server = connection.object_server();
    let ours = match object_server
        .interface::<_, InhibitRequest>(handle.as_ref())
        .await
    {
        Ok(request) => request.get().await.serial == serial,
        Err(_) => false,
    };
    #[cfg(test)]
    CHECKED.with(|pause| {
        if let Some((reached, go)) = pause.borrow_mut().take() {
            let _ = reached.send(());
            let _ = go.recv_timeout(Duration::from_secs(10));
        }
    });
    if ours {
        let _ = object_server
            .remove::<InhibitRequest, _>(handle.as_ref())
            .await;
    }
}

/// End the request made as `serial` at `handle`: unexport it and give the
/// cookie back, if it has one.
async fn release(
    connection: &Connection,
    saver: &Connection,
    held: &Held,
    handle: &OwnedObjectPath,
    serial: u64,
) {
    let holding = take(&mut lock(held), handle, serial);
    unexport(connection, handle, serial).await;
    if let Some(Holding {
        cookie: Some(cookie),
        ..
    }) = holding
    {
        un_inhibit(saver, held, &cookie).await;
    }
}

/// Why the screen saver gave no hold.
#[derive(Debug)]
enum Refusal {
    /// No screen saver is on the bus. One may appear later.
    Absent,
    /// It answered with an error, or it did not answer in time.
    Other(String),
}

fn refusal(error: zbus::Error) -> Refusal {
    match &error {
        zbus::Error::MethodError(name, _, _)
            if matches!(
                name.as_str(),
                "org.freedesktop.DBus.Error.ServiceUnknown"
                    | "org.freedesktop.DBus.Error.NameHasNoOwner"
            ) =>
        {
            Refusal::Absent
        }
        other => Refusal::Other(other.to_string()),
    }
}

/// Ask the screen saver for a cookie, waiting at most [`SAVER_WAIT`]. A reply
/// that comes later is given back at once.
async fn ask(
    saver: &Connection,
    held: &Held,
    app_id: &str,
    reason: &str,
) -> Result<Cookie, Refusal> {
    let owner = saver_owner(saver).await?.ok_or(Refusal::Absent)?;
    let slot = Slot::admit(held, &owner)
        .ok_or_else(|| Refusal::Other("the screen saver is not answering".into()))?;
    let call = inhibit_call(
        saver.clone(),
        owner.clone(),
        app_id.to_owned(),
        reason.to_owned(),
    )
    .boxed();
    match select(call, async_io::Timer::after(SAVER_WAIT)).await {
        Either::Left((reply, _)) => {
            drop(slot);
            match reply {
                // It left, or gave the name up, while it was asked: not a
                // refusal, so whoever follows is asked.
                Err(Refusal::Other(_)) if replaced(saver, &owner).await => Err(Refusal::Absent),
                reply => reply,
            }
        }
        Either::Right((_, late)) => {
            // Nobody is waiting for it any more: give it back if it comes.
            let (connection, held) = (saver.clone(), held.clone());
            saver
                .executor()
                .spawn(
                    async move {
                        let reply = late.await;
                        drop(slot);
                        if let Ok(cookie) = reply {
                            un_inhibit(&connection, &held, &cookie).await;
                        }
                    },
                    "late inhibition",
                )
                .detach();
            // A successor that took the name meanwhile has not been asked.
            if replaced(saver, &owner).await {
                Err(Refusal::Absent)
            } else {
                Err(Refusal::Other("the screen saver did not answer".into()))
            }
        }
    }
}

/// Ask the screen saver for the hold of the request `serial` at `handle`,
/// unless that request already has one or is being asked. Nothing waits for
/// the answer here.
fn start_asking(
    connection: &Connection,
    saver: &Connection,
    held: &Held,
    handle: &OwnedObjectPath,
    serial: u64,
) {
    let (app_id, reason) = {
        let mut table = lock(held);
        match table.get_mut(handle) {
            Some(holding)
                if holding.serial == serial && holding.cookie.is_none() && !holding.asking =>
            {
                holding.asking = true;
                (holding.app_id.clone(), holding.reason.clone())
            }
            _ => return,
        }
    };
    let (connection, saver, held, handle) = (
        connection.clone(),
        saver.clone(),
        held.clone(),
        handle.clone(),
    );
    let runner = saver.clone();
    runner
        .executor()
        .spawn(
            async move {
                ask_for(
                    &connection,
                    &saver,
                    &held,
                    &handle,
                    serial,
                    &app_id,
                    &reason,
                )
                .await;
            },
            "idle inhibition",
        )
        .detach();
}

/// Record the answer for the request `serial`. A cookie is kept for it, or
/// given back if the request has gone meanwhile. A screen saver that is not on
/// the bus leaves the request standing, to be asked when one appears; any
/// other refusal ends it, as a hold that never began.
async fn ask_for(
    connection: &Connection,
    saver: &Connection,
    held: &Held,
    handle: &OwnedObjectPath,
    serial: u64,
    app_id: &str,
    reason: &str,
) {
    match ask(saver, held, app_id, reason).await {
        Ok(cookie) => {
            let kept = match lock(held).get_mut(handle) {
                Some(holding) if holding.serial == serial => {
                    holding.asking = false;
                    holding.cookie = Some(cookie.clone());
                    true
                }
                _ => false,
            };
            if !kept {
                un_inhibit(saver, held, &cookie).await;
            } else if replaced(saver, &cookie.owner).await {
                // The screen saver changed while it was being asked, and the
                // notice skipped this request. Any later change is seen by
                // `saver_changed`, now that the cookie is recorded.
                let stale = match lock(held).get_mut(handle) {
                    Some(holding)
                        if holding.serial == serial && holding.cookie.as_ref() == Some(&cookie) =>
                    {
                        holding.cookie = None;
                        true
                    }
                    _ => false,
                };
                if stale {
                    un_inhibit(saver, held, &cookie).await;
                    start_asking(connection, saver, held, handle, serial);
                }
            }
        }
        Err(Refusal::Absent) => {
            if let Some(holding) = lock(held).get_mut(handle) {
                if holding.serial == serial {
                    holding.asking = false;
                }
            }
            log::info!("idle lock hold waits for a screen saver to appear");
            // One may have appeared while this question was in flight.
            if bus_has_owner(saver, SAVER).await {
                start_asking(connection, saver, held, handle, serial);
            }
        }
        Err(Refusal::Other(error)) => {
            log::warn!("cannot hold off the idle lock: {error}");
            release(connection, saver, held, handle, serial).await;
        }
    }
}

/// The owner of the screen saver name changed. A cookie from the instance
/// that has gone is void, so its request is asked again of whoever answers
/// now. Requests without a cookie that are not being asked are asked too: that
/// covers a screen saver that appeared after the request was made.
fn saver_changed(
    connection: &Connection,
    saver: &Connection,
    held: &Held,
    gone_owner: Option<&str>,
) {
    let (waiting, given_back): (Vec<(OwnedObjectPath, u64)>, Vec<Cookie>) = {
        let mut table = lock(held);
        let mut given_back = Vec::new();
        if let Some(gone_owner) = gone_owner {
            for holding in table.values_mut() {
                if holding
                    .cookie
                    .as_ref()
                    .is_some_and(|cookie| cookie.owner == gone_owner)
                {
                    given_back.extend(holding.cookie.take());
                }
            }
        }
        let waiting = table
            .iter()
            .filter(|(_, holding)| holding.cookie.is_none() && !holding.asking)
            .map(|(handle, holding)| (handle.clone(), holding.serial))
            .collect();
        (waiting, given_back)
    };
    // The cookies were issued by the owner that is no longer the name's
    // owner, but it may still be connected: give each one back to it. Nothing
    // waits for the answer, and `un_inhibit` bounds the call.
    for cookie in given_back {
        let (runner, saver, held) = (saver.clone(), saver.clone(), held.clone());
        runner
            .executor()
            .spawn(
                async move { un_inhibit(&saver, &held, &cookie).await },
                "release of a replaced hold",
            )
            .detach();
    }
    for (handle, serial) in waiting {
        start_asking(connection, saver, held, &handle, serial);
    }
}

/// The `Inhibit` call itself. The cookie is tagged with the unique name of
/// whichever instance answered.
async fn inhibit_call(
    connection: Connection,
    destination: String,
    app_id: String,
    reason: String,
) -> Result<Cookie, Refusal> {
    let reply = connection
        .call_method(
            Some(destination.as_str()),
            SAVER_PATH,
            Some(SAVER),
            "Inhibit",
            &(app_id, reason),
        )
        .await
        .map_err(refusal)?;
    let owner = reply
        .header()
        .sender()
        .map(ToString::to_string)
        .ok_or_else(|| Refusal::Other("the screen saver has no bus name".into()))?;
    let value = reply
        .body()
        .deserialize::<u32>()
        .map_err(|error| Refusal::Other(error.to_string()))?;
    Ok(Cookie { value, owner })
}

/// Give `cookie` back to the instance that issued it, and to no other. The
/// call is bounded by [`SAVER_WAIT`]: past that it finishes in the background,
/// and the caller moves on.
async fn un_inhibit(connection: &Connection, held: &Held, cookie: &Cookie) {
    let slot = Slot::charge(held, &cookie.owner);
    let (saver, owner, value) = (connection.clone(), cookie.owner.clone(), cookie.value);
    let call = async move {
        let _slot = slot;
        saver
            .call_method(
                Some(owner.as_str()),
                SAVER_PATH,
                Some(SAVER),
                "UnInhibit",
                &value,
            )
            .await
            .map(drop)
    }
    .boxed();
    let report = |result: zbus::Result<()>| {
        if let Err(error) = result {
            log::warn!("cannot release the idle lock: {error}");
        }
    };
    match select(call, async_io::Timer::after(SAVER_WAIT)).await {
        Either::Left((result, _)) => report(result),
        Either::Right((_, late)) => {
            connection
                .executor()
                .spawn(async move { report(late.await) }, "late release")
                .detach();
        }
    }
}

/// `org.freedesktop.impl.portal.Request` for one inhibition.
struct InhibitRequest {
    held: Held,
    saver: Connection,
    handle: OwnedObjectPath,
    creator: String,
    serial: u64,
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
        release(
            connection,
            &self.saver,
            &self.held,
            &self.handle,
            self.serial,
        )
        .await;
        Ok(())
    }
}

/// Release what a caller held when it leaves the bus without closing, and
/// keep the screen saver's holds in step with its owner.
fn watch_callers(connection: &Connection, saver: Connection, held: Held) -> zbus::Result<()> {
    let serving = connection.clone();
    let blocking = zbus::blocking::Connection::from(connection.clone());
    let changes = zbus::blocking::fdo::DBusProxy::new(&blocking)?.receive_name_owner_changed()?;
    std::thread::Builder::new()
        .name("portal-inhibit".into())
        .spawn(move || {
            for change in changes {
                let Ok(change) = change.args() else {
                    continue;
                };
                if change.name().as_str() == SAVER {
                    let gone_owner = change.old_owner().as_ref().map(ToString::to_string);
                    saver_changed(&serving, &saver, &held, gone_owner.as_deref());
                    continue;
                }
                if change.new_owner().is_some() {
                    continue;
                }
                let gone = change.name().to_string();
                let opened = opened_by(&lock(&held), &gone);
                // Each release runs on the executor: a slow screen saver
                // delays only its own release, not the next departure.
                for (handle, serial) in opened {
                    let (serving, saver, held) = (serving.clone(), saver.clone(), held.clone());
                    let runner = serving.clone();
                    runner
                        .executor()
                        .spawn(
                            async move {
                                release(&serving, &saver, &held, &handle, serial).await;
                            },
                            "release for a departed caller",
                        )
                        .detach();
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
// means inline; 5.x fixed it). Inline work here is bounded: bus questions
// and the export. The screen saver is asked afterwards, in the background, so
// a slow screen saver never holds up the other calls the serving connection
// carries. The back-to-back test below holds the ordering.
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
        let serial = next_serial();
        let reason = options
            .get("reason")
            .and_then(|value| value.downcast_ref::<&str>().ok())
            .unwrap_or_default()
            .to_owned();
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
                    serial,
                    app_id: app_id.to_owned(),
                    reason,
                    cookie: None,
                    asking: false,
                },
            );
        }
        // The caller's departure can have been seen before it was recorded
        // above. Asked after recording: a later departure is reported.
        if !bus_has_owner(&self.saver, &creator).await {
            release(connection, &self.saver, &self.held, &handle, serial).await;
            return Err(fdo::Error::Failed("the caller has left".into()));
        }
        if !bus_has_owner(&self.saver, SAVER).await {
            release(connection, &self.saver, &self.held, &handle, serial).await;
            return Err(fdo::Error::Failed(
                "nothing here can hold off the idle lock: no screen saver is running".into(),
            ));
        }
        // Exported before the screen saver is asked, so that a Close which
        // arrives meanwhile is not lost.
        let request = InhibitRequest {
            held: self.held.clone(),
            saver: self.saver.clone(),
            handle: handle.clone(),
            creator: creator.clone(),
            serial,
        };
        let added = {
            let _objects = objects().await;
            connection
                .object_server()
                .at(handle.as_ref(), request)
                .await
        };
        if !matches!(added, Ok(true)) {
            release(connection, &self.saver, &self.held, &handle, serial).await;
            return Err(fdo::Error::Failed(format!("cannot export {handle}")));
        }
        // Cleanup for a departed caller may have run between the checks above
        // and the export. Then nothing would ever take this Request down.
        let still_ours = lock(&self.held)
            .get(&handle)
            .is_some_and(|holding| holding.serial == serial);
        if !still_ours {
            unexport(connection, &handle, serial).await;
            return Err(fdo::Error::Failed("the caller has left".into()));
        }
        start_asking(connection, &self.saver, &self.held, &handle, serial);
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
    use std::time::Instant;
    use zbus::blocking::{connection, Connection as Blocking};
    use zbus::zvariant::{ObjectPath, Value};

    const INTERFACE: &str = "org.freedesktop.impl.portal.Inhibit";
    const HANDLE: &str = "/org/freedesktop/portal/desktop/request/t/one";
    const OTHER_HANDLE: &str = "/org/freedesktop/portal/desktop/request/t/two";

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

    /// A gate that a call waits at until the test opens it. Taken by the first
    /// call that finds it, so only one call is held.
    type Gate = Arc<Mutex<Option<Receiver<()>>>>;

    /// Records its calls; `Inhibit` and `UnInhibit` wait at their gates when
    /// one is set.
    struct FakeScreenSaver {
        calls: mpsc::Sender<String>,
        inhibit_gate: Gate,
        release_gate: Gate,
    }

    fn wait_at(gate: &Gate) {
        let gate = gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.recv_timeout(Duration::from_secs(10));
        }
    }

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl FakeScreenSaver {
        fn inhibit(&self, application: String, reason: String) -> u32 {
            let _ = self.calls.send(format!("Inhibit {application}: {reason}"));
            wait_at(&self.inhibit_gate);
            7
        }

        fn un_inhibit(&self, cookie: u32) {
            wait_at(&self.release_gate);
            let _ = self.calls.send(format!("UnInhibit {cookie}"));
        }
    }

    fn screen_saver(
        bus: &Bus,
        calls: mpsc::Sender<String>,
        inhibit_gate: Gate,
        release_gate: Gate,
    ) -> Blocking {
        connect(bus)
            .serve_at(
                "/org/freedesktop/ScreenSaver",
                FakeScreenSaver {
                    calls,
                    inhibit_gate,
                    release_gate,
                },
            )
            .unwrap()
            .name("org.freedesktop.ScreenSaver")
            .unwrap()
            .build()
            .unwrap()
    }

    /// The bus, a screen saver that records its calls, and the portal.
    fn setup() -> (Bus, Blocking, Blocking, Receiver<String>) {
        setup_gated(Gate::default(), Gate::default())
    }

    fn setup_gated(
        inhibit_gate: Gate,
        release_gate: Gate,
    ) -> (Bus, Blocking, Blocking, Receiver<String>) {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let saver = screen_saver(&bus, calls, inhibit_gate, release_gate);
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

    fn inhibit_at(
        frontend: &Blocking,
        portal: &Blocking,
        handle: &str,
        flags: u32,
    ) -> zbus::Result<()> {
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("reason", Value::from("a film"));
        frontend
            .call_method(
                portal.unique_name(),
                OBJECT_PATH,
                Some(INTERFACE),
                "Inhibit",
                &(
                    ObjectPath::try_from(handle).unwrap(),
                    "org.example.Player",
                    "",
                    flags,
                    options,
                ),
            )
            .map(drop)
    }

    fn inhibit(frontend: &Blocking, portal: &Blocking, flags: u32) -> zbus::Result<()> {
        inhibit_at(frontend, portal, HANDLE, flags)
    }

    fn close_at(frontend: &Blocking, portal: &Blocking, handle: &str) -> zbus::Result<()> {
        frontend
            .call_method(
                portal.unique_name(),
                handle,
                Some(REQUEST_INTERFACE),
                "Close",
                &(),
            )
            .map(drop)
    }

    fn close(frontend: &Blocking, portal: &Blocking) -> zbus::Result<()> {
        close_at(frontend, portal, HANDLE)
    }

    /// The tests that look at who holds [`OBJECTS`] take turns, or one of them
    /// would see the other's hold and pass for the wrong reason.
    static LOCK_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn a_second_cleanup_cannot_take_down_the_request_that_followed() {
        let _turn = LOCK_TESTS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let bus = private_bus();
        let connection = connect(&bus).build().unwrap();
        let handle = OwnedObjectPath::try_from(HANDLE).unwrap();
        let request = |serial| InhibitRequest {
            saver: connection.inner().clone(),
            held: Held::default(),
            handle: handle.clone(),
            creator: ":1.0".into(),
            serial,
        };
        let server = connection.object_server();
        server.at(HANDLE, request(1)).unwrap();

        // Another cleanup of request 1 is in the middle of its removal.
        let removing = zbus::block_on(OBJECTS.lock());
        let (cleaning, target) = (connection.inner().clone(), handle.clone());
        let (told, reached) = mpsc::channel();
        let late = std::thread::spawn(move || {
            AT_OBJECTS.with(|slot| slot.replace(Some(told)));
            zbus::block_on(unexport(&cleaning, &target, 1));
        });
        // It has found the lock taken, so it is waiting before the swap below.
        reached
            .recv_timeout(Duration::from_secs(10))
            .expect("the second removal waits at the lock");
        server.remove::<InhibitRequest, _>(HANDLE).unwrap();
        server.at(HANDLE, request(2)).unwrap();
        drop(removing);
        late.join().unwrap();

        let successor = server.interface::<_, InhibitRequest>(HANDLE).unwrap();
        assert_eq!(successor.get().serial, 2);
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
    fn a_failed_inhibit_setup_is_not_fatal_to_the_backend() {
        let bus = private_bus();
        let portal = connect(&bus).build().unwrap();
        let added = crate::service::add_inhibit(portal.inner(), || {
            Err(zbus::Error::Failure("no second connection".into()))
        });
        assert!(!added);
        portal
            .request_name("org.freedesktop.impl.portal.desktop.slopos")
            .expect("the backend name can still be taken");
    }

    #[test]
    fn what_cannot_be_held_off_is_refused() {
        let (bus, _saver, portal, calls) = setup();
        let frontend = connect(&bus).build().unwrap();
        // Logout, user switch and suspend.
        assert!(inhibit(&frontend, &portal, 1 | 2 | 4).is_err());
        assert!(calls.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn an_idle_hold_is_refused_when_no_screen_saver_is_running() {
        let bus = private_bus();
        let portal = connect(&bus).build().unwrap();
        let saver_side = connect(&bus).build().unwrap();
        serve_on(portal.inner(), saver_side.into_inner()).unwrap();
        let frontend = connect(&bus).build().unwrap();
        assert!(inhibit(&frontend, &portal, IDLE).is_err());
        assert!(
            close(&frontend, &portal).is_err(),
            "no Request is left exported for a hold that never began"
        );
    }

    /// `Inhibit` sent without waiting for its reply, as the frontend does.
    fn send_inhibit(frontend: &Blocking, portal: &Blocking) {
        send_inhibit_at(frontend, portal, HANDLE);
    }

    fn send_inhibit_at(frontend: &Blocking, portal: &Blocking, handle: &str) {
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        let message = zbus::message::Message::method(OBJECT_PATH, "Inhibit")
            .unwrap()
            .destination(portal.unique_name().unwrap().to_owned())
            .unwrap()
            .interface(INTERFACE)
            .unwrap()
            .build(&(
                ObjectPath::try_from(handle).unwrap(),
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
        // Nothing was left exported at the handle they all shared.
        let frontend = connect(&bus).build().unwrap();
        inhibit(&frontend, &portal, IDLE).expect("the handle is free again");
    }

    #[test]
    fn a_frontend_that_leaves_before_the_screen_saver_answers_releases() {
        let (open, gate) = mpsc::channel();
        let (bus, _saver, portal, calls) =
            setup_gated(Arc::new(Mutex::new(Some(gate))), Gate::default());
        let frontend = connect(&bus).build().unwrap();
        send_inhibit(&frontend, &portal);
        next(&calls);
        drop(frontend);
        std::thread::sleep(Duration::from_millis(200));
        open.send(()).unwrap();
        assert_eq!(next(&calls), "UnInhibit 7");
    }

    #[test]
    fn a_slow_screen_saver_does_not_hold_up_other_calls() {
        let (open, gate) = mpsc::channel();
        let (bus, _saver, portal, calls) =
            setup_gated(Arc::new(Mutex::new(Some(gate))), Gate::default());
        let frontend = connect(&bus).build().unwrap();
        let started = Instant::now();
        inhibit_at(&frontend, &portal, HANDLE, IDLE).unwrap();
        // The first hold is still waiting for the screen saver ...
        let other = connect(&bus).build().unwrap();
        inhibit_at(&other, &portal, OTHER_HANDLE, IDLE).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Inhibit returns without waiting for the screen saver"
        );
        open.send(()).unwrap();
        assert!(next(&calls).starts_with("Inhibit"));
        assert!(next(&calls).starts_with("Inhibit"));
    }

    #[test]
    fn a_release_gives_up_on_a_screen_saver_that_never_answers() {
        let (open, gate) = mpsc::channel();
        let (bus, _saver, portal, calls) =
            setup_gated(Gate::default(), Arc::new(Mutex::new(Some(gate))));
        let frontend = connect(&bus).build().unwrap();
        inhibit(&frontend, &portal, IDLE).unwrap();
        next(&calls);
        let started = Instant::now();
        close(&frontend, &portal).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "Close does not wait for a release that is never answered"
        );
        open.send(()).unwrap();
    }

    #[test]
    fn nothing_is_exported_between_the_check_and_the_removal() {
        let _turn = LOCK_TESTS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let bus = private_bus();
        let connection = connect(&bus).build().unwrap();
        let handle = OwnedObjectPath::try_from(HANDLE).unwrap();
        connection
            .object_server()
            .at(
                HANDLE,
                InhibitRequest {
                    saver: connection.inner().clone(),
                    held: Held::default(),
                    handle: handle.clone(),
                    creator: ":1.0".into(),
                    serial: 1,
                },
            )
            .unwrap();
        let (reached_there, reached) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let (cleaning, target) = (connection.inner().clone(), handle.clone());
        let cleanup = std::thread::spawn(move || {
            CHECKED.with(|slot| slot.replace(Some((reached_there, wait))));
            zbus::block_on(unexport(&cleaning, &target, 1));
        });
        reached
            .recv_timeout(Duration::from_secs(10))
            .expect("the removal checked the serial");
        assert!(
            OBJECTS.try_lock().is_none(),
            "an export has to wait until the removal is done"
        );
        go.send(()).unwrap();
        cleanup.join().unwrap();
    }

    #[test]
    fn a_reply_from_a_replaced_screen_saver_is_not_kept() {
        let bus = private_bus();
        let (portal, saver_side) = (
            connect(&bus).build().unwrap(),
            connect(&bus).build().unwrap(),
        );
        serve_on(portal.inner(), saver_side.into_inner()).unwrap();
        let (open, gate) = mpsc::channel();
        let (first_calls, first_received) = mpsc::channel();
        let first = connect(&bus)
            .serve_at(
                SAVER_PATH,
                FakeScreenSaver {
                    calls: first_calls,
                    inhibit_gate: Arc::new(Mutex::new(Some(gate))),
                    release_gate: Gate::default(),
                },
            )
            .unwrap()
            .build()
            .unwrap();
        first
            .request_name_with_flags(SAVER, fdo::RequestNameFlags::AllowReplacement.into())
            .unwrap();
        let frontend = connect(&bus).build().unwrap();
        inhibit(&frontend, &portal, IDLE).unwrap();
        assert!(next(&first_received).starts_with("Inhibit"));

        // Another screen saver takes the name while the first still has not
        // answered.
        let (second_calls, second_received) = mpsc::channel();
        let second = connect(&bus)
            .serve_at(
                SAVER_PATH,
                FakeScreenSaver {
                    calls: second_calls,
                    inhibit_gate: Gate::default(),
                    release_gate: Gate::default(),
                },
            )
            .unwrap()
            .build()
            .unwrap();
        second
            .request_name_with_flags(SAVER, fdo::RequestNameFlags::ReplaceExisting.into())
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        open.send(()).unwrap();

        assert!(next(&second_received).starts_with("Inhibit"));
        assert_eq!(
            next(&first_received),
            "UnInhibit 7",
            "the old hold is given back"
        );
        std::thread::sleep(Duration::from_millis(200));
        close(&frontend, &portal).unwrap();
        assert_eq!(next(&second_received), "UnInhibit 7");
    }

    #[test]
    fn a_hold_is_asked_again_of_a_replacement_and_released_there() {
        let bus = private_bus();
        let (portal, saver_side) = (
            connect(&bus).build().unwrap(),
            connect(&bus).build().unwrap(),
        );
        serve_on(portal.inner(), saver_side.into_inner()).unwrap();
        let (first_calls, first_received) = mpsc::channel();
        let first = screen_saver(&bus, first_calls, Gate::default(), Gate::default());
        let frontend = connect(&bus).build().unwrap();
        inhibit(&frontend, &portal, IDLE).unwrap();
        assert!(next(&first_received).starts_with("Inhibit"));
        // The reply reaches the portal, which keeps the cookie.
        std::thread::sleep(Duration::from_millis(300));

        // The watcher is replaced. The request stays open and is asked again
        // of the replacement, and the release goes to the instance that
        // issued the cookie it then holds.
        drop(first);
        let (second_calls, second_received) = mpsc::channel();
        let _second = screen_saver(&bus, second_calls, Gate::default(), Gate::default());
        assert!(
            next(&second_received).starts_with("Inhibit"),
            "the replacement is asked for the hold"
        );
        close(&frontend, &portal).unwrap();
        assert_eq!(next(&second_received), "UnInhibit 7");
        assert!(
            second_received
                .recv_timeout(Duration::from_millis(300))
                .is_err(),
            "nothing more is sent"
        );
    }

    /// Never answers `Inhibit`.
    struct SilentScreenSaver(mpsc::Sender<()>);

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl SilentScreenSaver {
        async fn inhibit(&self, _application: String, _reason: String) -> u32 {
            let _ = self.0.send(());
            std::future::pending().await
        }
    }

    #[test]
    fn a_silent_screen_saver_is_left_only_so_many_questions() {
        let bus = private_bus();
        let (calls, received) = mpsc::channel();
        let _saver = connect(&bus)
            .serve_at(SAVER_PATH, SilentScreenSaver(calls))
            .unwrap()
            .name(SAVER)
            .unwrap()
            .build()
            .unwrap();
        let portal = connect(&bus).build().unwrap();
        let saver_side = connect(&bus).build().unwrap();
        serve_on(portal.inner(), saver_side.into_inner()).unwrap();
        let frontend = connect(&bus).build().unwrap();
        for number in 0..MOST_UNANSWERED + 3 {
            let handle = format!("{HANDLE}{number}");
            inhibit_at(&frontend, &portal, &handle, IDLE).unwrap();
        }
        for _ in 0..MOST_UNANSWERED {
            received.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        assert!(received.recv_timeout(Duration::from_millis(500)).is_err());
    }

    /// Grants every hold and never answers `UnInhibit`.
    struct KeepingScreenSaver(mpsc::Sender<()>);

    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl KeepingScreenSaver {
        fn inhibit(&self, _application: String, _reason: String) -> u32 {
            let _ = self.0.send(());
            7
        }

        async fn un_inhibit(&self, _cookie: u32) {
            std::future::pending().await
        }
    }

    fn serving<I: zbus::Interface>(bus: &Bus, interface: I) -> Blocking {
        connect(bus)
            .serve_at(SAVER_PATH, interface)
            .unwrap()
            .name(SAVER)
            .unwrap()
            .build()
            .unwrap()
    }

    fn portal_on(bus: &Bus) -> Blocking {
        let portal = connect(bus).build().unwrap();
        let saver_side = connect(bus).build().unwrap();
        serve_on(portal.inner(), saver_side.into_inner()).unwrap();
        portal
    }

    #[test]
    fn a_screen_saver_that_leaves_while_asked_does_not_end_the_request() {
        let bus = private_bus();
        let (calls, asked) = mpsc::channel();
        let first = serving(&bus, SilentScreenSaver(calls));
        let portal = portal_on(&bus);
        let frontend = connect(&bus).build().unwrap();
        inhibit_at(&frontend, &portal, HANDLE, IDLE).unwrap();
        asked.recv_timeout(Duration::from_secs(10)).unwrap();
        first.close().unwrap();

        let (calls, received) = mpsc::channel();
        let _second = screen_saver(&bus, calls, Gate::default(), Gate::default());
        assert_eq!(next(&received), "Inhibit org.example.Player: a film");
    }

    #[test]
    fn a_replaced_screen_saver_that_stays_silent_does_not_end_the_request() {
        let bus = private_bus();
        let (calls, asked) = mpsc::channel();
        let former = serving(&bus, SilentScreenSaver(calls));
        let portal = portal_on(&bus);
        let frontend = connect(&bus).build().unwrap();
        inhibit_at(&frontend, &portal, HANDLE, IDLE).unwrap();
        asked.recv_timeout(Duration::from_secs(10)).unwrap();
        former.release_name(SAVER).unwrap();

        let (calls, received) = mpsc::channel();
        let _successor = screen_saver(&bus, calls, Gate::default(), Gate::default());
        assert_eq!(next(&received), "Inhibit org.example.Player: a film");
    }

    #[test]
    fn calls_left_with_a_former_screen_saver_do_not_count_against_its_successor() {
        let bus = private_bus();
        let (calls, asked) = mpsc::channel();
        let former = serving(&bus, SilentScreenSaver(calls));
        let portal = portal_on(&bus);
        let frontend = connect(&bus).build().unwrap();
        for number in 0..MOST_UNANSWERED {
            let handle = format!("{HANDLE}{number}");
            inhibit_at(&frontend, &portal, &handle, IDLE).unwrap();
        }
        for _ in 0..MOST_UNANSWERED {
            asked.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        former.release_name(SAVER).unwrap();

        let (calls, received) = mpsc::channel();
        let _successor = screen_saver(&bus, calls, Gate::default(), Gate::default());
        inhibit_at(&frontend, &portal, HANDLE, IDLE).unwrap();
        assert_eq!(next(&received), "Inhibit org.example.Player: a film");
    }

    #[test]
    fn unanswered_releases_stop_further_holds_being_taken() {
        let bus = private_bus();
        let (calls, asked) = mpsc::channel();
        let _saver = serving(&bus, KeepingScreenSaver(calls));
        let portal = portal_on(&bus);
        let frontend = connect(&bus).build().unwrap();
        for number in 0..MOST_UNANSWERED {
            let handle = format!("{HANDLE}{number}");
            inhibit_at(&frontend, &portal, &handle, IDLE).unwrap();
            asked.recv_timeout(Duration::from_secs(10)).unwrap();
            close_at(&frontend, &portal, &handle).unwrap();
        }
        inhibit_at(&frontend, &portal, HANDLE, IDLE).unwrap();
        assert!(asked.recv_timeout(Duration::from_millis(500)).is_err());
    }

    #[test]
    fn a_cookie_dropped_for_a_new_owner_is_given_back_to_the_old_one() {
        let bus = private_bus();
        let (portal, saver_side) = (
            connect(&bus).build().unwrap(),
            connect(&bus).build().unwrap(),
        );
        let (calls, received) = mpsc::channel();
        // The instance that issued the cookie: still connected, but the name
        // is no longer its own.
        let departed = connect(&bus)
            .serve_at(
                SAVER_PATH,
                FakeScreenSaver {
                    calls,
                    inhibit_gate: Gate::default(),
                    release_gate: Gate::default(),
                },
            )
            .unwrap()
            .build()
            .unwrap();
        let owner = departed.unique_name().unwrap().to_string();
        let held = Held::default();
        lock(&held).insert(
            ObjectPath::try_from(HANDLE).unwrap().into(),
            Holding {
                creator: ":1.0".into(),
                serial: 1,
                app_id: "org.example.Player".into(),
                reason: String::new(),
                cookie: Some(Cookie {
                    value: 7,
                    owner: owner.clone(),
                }),
                asking: false,
            },
        );
        saver_changed(portal.inner(), saver_side.inner(), &held, Some(&owner));
        assert_eq!(next(&received), "UnInhibit 7");
    }

    #[test]
    fn a_stale_request_never_takes_down_a_successor_at_the_same_handle() {
        let mut table = Table::new();
        let handle = OwnedObjectPath::try_from(HANDLE).unwrap();
        table.insert(
            handle.clone(),
            Holding {
                creator: ":1.5".into(),
                serial: 2,
                app_id: "org.example.Player".into(),
                reason: "a film".into(),
                cookie: None,
                asking: false,
            },
        );
        // A cleanup that collected the first request (serial 1) finds the
        // successor's holding instead.
        assert!(take(&mut table, &handle, 1).is_none());
        assert!(table.contains_key(&handle));
        assert_eq!(opened_by(&table, ":1.5"), vec![(handle.clone(), 2)]);
        assert!(take(&mut table, &handle, 2).is_some());
        assert!(table.is_empty());
    }
}
