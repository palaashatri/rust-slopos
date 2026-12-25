//! Live `ext-foreign-toplevel-list-v1` client → [`ForeignToplevelRegistry`].
//!
//! Pure event application is unit-tested. On Linux, [`ForeignToplevelWatcher`]
//! keeps one connection to `WAYLAND_DISPLAY` open on a background thread that
//! blocks on the Wayland socket. The shell never connects on its own tick: it
//! polls the watcher's wake socket and drains the queued list events only when
//! the compositor has actually changed the toplevel list.

use crate::foreign_toplevel::{ForeignToplevelEntry, ForeignToplevelRegistry};

/// Protocol event applied to the registry (pure; mirrors compositor list events).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForeignToplevelListEvent {
    /// New or updated handle.
    Toplevel {
        handle_id: String,
        title: String,
        app_id: String,
    },
    /// Handle closed.
    Closed { handle_id: String },
    /// List finished initial dump.
    Finished,
}

/// Apply one protocol event to the registry (shipped pure path).
pub fn apply_foreign_toplevel_list_event(
    registry: &mut ForeignToplevelRegistry,
    event: ForeignToplevelListEvent,
) {
    match event {
        ForeignToplevelListEvent::Toplevel {
            handle_id,
            title,
            app_id,
        } => {
            if registry.get(&handle_id).is_some() {
                registry.update(&handle_id, Some(title), Some(app_id), None);
            } else {
                registry.add(ForeignToplevelEntry::new(handle_id, title, app_id, None));
            }
        }
        ForeignToplevelListEvent::Closed { handle_id } => {
            registry.close(&handle_id);
        }
        ForeignToplevelListEvent::Finished => {}
    }
}

/// Apply a batch of events (as received during a roundtrip).
pub fn apply_foreign_toplevel_list_events(
    registry: &mut ForeignToplevelRegistry,
    events: &[ForeignToplevelListEvent],
) {
    for e in events {
        apply_foreign_toplevel_list_event(registry, e.clone());
    }
}

/// Live `ext_foreign_toplevel_list_v1` watcher.
///
/// The watcher owns one Wayland connection on a background thread. That thread
/// blocks on the socket and queues list events; it writes one byte to a wake
/// socket only when it queued something. The shell polls [`Self::wake_fd`]
/// beside its own Wayland socket and calls [`Self::take_events`] to apply the
/// queue. An unchanged list costs no wakeups and no connections.
#[cfg(target_os = "linux")]
pub use linux::ForeignToplevelWatcher;

/// Non-Linux hosts have no Wayland compositor to watch, so the watcher never starts.
#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
pub struct ForeignToplevelWatcher(());

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
impl ForeignToplevelWatcher {
    pub fn start() -> Option<Self> {
        None
    }
    pub fn take_events(&self) -> Vec<ForeignToplevelListEvent> {
        Vec::new()
    }
    pub fn wake_fd(&self) -> i32 {
        -1
    }
    pub fn acknowledge_wake(&self) {}
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::collections::BTreeSet;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Duration;

    /// First delay before reconnecting after the compositor connection drops.
    const BACKOFF_MIN: Duration = Duration::from_millis(250);
    /// Reconnect delay never grows past this, so a compositor restart is picked up promptly.
    const BACKOFF_MAX: Duration = Duration::from_secs(30);

    type Queue = Arc<Mutex<Vec<ForeignToplevelListEvent>>>;

    /// Shell side of the watcher. Holds the read end of the wake socket.
    pub struct ForeignToplevelWatcher {
        queued: Queue,
        wake_rx: UnixStream,
    }

    /// Thread side of the watcher. Queues events and wakes the shell.
    struct Sink {
        queued: Queue,
        wake_tx: UnixStream,
    }

    fn lock_queue(queue: &Queue) -> MutexGuard<'_, Vec<ForeignToplevelListEvent>> {
        queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Create the queue and wake socket without starting a thread.
    fn channel() -> std::io::Result<(ForeignToplevelWatcher, Sink)> {
        let (wake_rx, wake_tx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        wake_tx.set_nonblocking(true)?;
        let queued: Queue = Arc::new(Mutex::new(Vec::new()));
        Ok((
            ForeignToplevelWatcher {
                queued: Arc::clone(&queued),
                wake_rx,
            },
            Sink { queued, wake_tx },
        ))
    }

    impl ForeignToplevelWatcher {
        /// Start the background watcher. Returns `None` without a `WAYLAND_DISPLAY`,
        /// since there is no compositor list to follow.
        pub fn start() -> Option<Self> {
            std::env::var_os("WAYLAND_DISPLAY")?;
            let (watcher, sink) = channel().ok()?;
            std::thread::Builder::new()
                .name("foreign-toplevel-watch".into())
                .spawn(move || watch_forever(sink))
                .ok()?;
            Some(watcher)
        }

        /// Drain every queued event. Called from the shell's own thread only.
        pub fn take_events(&self) -> Vec<ForeignToplevelListEvent> {
            std::mem::take(&mut *lock_queue(&self.queued))
        }

        /// Descriptor that becomes readable when the watcher queues events.
        pub fn wake_fd(&self) -> RawFd {
            self.wake_rx.as_raw_fd()
        }

        /// Empty the wake socket. Call before [`Self::take_events`] so a wake
        /// that arrives mid-drain is not lost.
        pub fn acknowledge_wake(&self) {
            let mut buf = [0u8; 64];
            loop {
                match (&self.wake_rx).read(&mut buf) {
                    Ok(n) if n > 0 => continue,
                    _ => break,
                }
            }
        }
    }

    impl Sink {
        /// Queue a batch and wake the shell. An empty batch costs nothing.
        fn publish(&self, batch: Vec<ForeignToplevelListEvent>) {
            if batch.is_empty() {
                return;
            }
            lock_queue(&self.queued).extend(batch);
            // The wake socket is non-blocking. If it is already full, a wake
            // byte is pending, which is all the shell needs.
            let _ = (&self.wake_tx).write(&[1]);
        }
    }

    /// Record the handles announced by `events`. A `Closed` removes its handle.
    fn note_batch(known: &mut BTreeSet<String>, events: &[ForeignToplevelListEvent]) {
        for event in events {
            match event {
                ForeignToplevelListEvent::Toplevel { handle_id, .. } => {
                    known.insert(handle_id.clone());
                }
                ForeignToplevelListEvent::Closed { handle_id } => {
                    known.remove(handle_id);
                }
                ForeignToplevelListEvent::Finished => {}
            }
        }
    }

    /// Closed events for every announced handle. Used when the connection drops.
    fn retract_all(known: &mut BTreeSet<String>) -> Vec<ForeignToplevelListEvent> {
        std::mem::take(known)
            .into_iter()
            .map(|handle_id| ForeignToplevelListEvent::Closed { handle_id })
            .collect()
    }

    fn next_backoff(current: Duration) -> Duration {
        (current * 2).min(BACKOFF_MAX)
    }

    /// Queue what the compositor sent since the last call. Returns `true` when
    /// the compositor has finished the list and this connection must be replaced.
    fn publish_batch(
        sink: &Sink,
        known: &mut BTreeSet<String>,
        events: &mut Vec<ForeignToplevelListEvent>,
    ) -> bool {
        let finished = events
            .iter()
            .any(|e| matches!(e, ForeignToplevelListEvent::Finished));
        let batch: Vec<ForeignToplevelListEvent> = events
            .drain(..)
            .filter(|e| !matches!(e, ForeignToplevelListEvent::Finished))
            .collect();
        note_batch(known, &batch);
        sink.publish(batch);
        finished
    }

    /// Why a watch session ended.
    enum Ended {
        /// The compositor does not offer `ext_foreign_toplevel_list_v1`. Not retried.
        Unavailable,
        /// The connection failed or was finished. `was_live` means the list was
        /// bound, so the next reconnect starts from the shortest delay.
        Lost { was_live: bool, reason: String },
    }

    fn watch_forever(sink: Sink) {
        let mut known = BTreeSet::new();
        let mut backoff = BACKOFF_MIN;
        loop {
            match watch_session(&sink, &mut known) {
                Ended::Unavailable => {
                    tracing::info!(
                        "ext_foreign_toplevel_list_v1 not offered; foreign-toplevel watch stopped"
                    );
                    // Keep `sink` alive. Dropping it would close the wake socket,
                    // which then reads as permanently ready and spins the shell.
                    loop {
                        std::thread::park();
                    }
                }
                Ended::Lost { was_live, reason } => {
                    tracing::debug!(error = %reason, "foreign-toplevel-list connection ended; reconnecting");
                    if was_live {
                        backoff = BACKOFF_MIN;
                    }
                }
            }
            // The list died with the connection. Retract what we announced so a
            // window closed in the gap is not kept; the next session re-announces
            // whatever is still open.
            sink.publish(retract_all(&mut known));
            std::thread::sleep(backoff);
            backoff = next_backoff(backoff);
        }
    }

    fn watch_session(sink: &Sink, known: &mut BTreeSet<String>) -> Ended {
        let conn = match Connection::connect_to_env() {
            Ok(conn) => conn,
            Err(e) => {
                return Ended::Lost {
                    was_live: false,
                    reason: format!("wayland connect: {e}"),
                }
            }
        };
        let mut event_queue = conn.new_event_queue();
        let qh = event_queue.handle();
        let _reg = conn.display().get_registry(&qh, ());

        let mut state = State {
            list: None,
            events: Vec::new(),
            pending: std::collections::HashMap::new(),
        };
        if let Err(e) = event_queue.roundtrip(&mut state) {
            return Ended::Lost {
                was_live: false,
                reason: format!("registry roundtrip: {e}"),
            };
        }
        if state.list.is_none() {
            return Ended::Unavailable;
        }

        let mut finished = publish_batch(sink, known, &mut state.events);
        tracing::info!(
            toplevels = known.len(),
            "foreign-toplevel-list synced from compositor"
        );
        while !finished {
            // Blocks until the compositor sends something; no timer involved.
            let result = event_queue.blocking_dispatch(&mut state);
            finished = publish_batch(sink, known, &mut state.events);
            if let Err(e) = result {
                return Ended::Lost {
                    was_live: true,
                    reason: format!("dispatch: {e}"),
                };
            }
        }
        Ended::Lost {
            was_live: true,
            reason: "compositor finished the foreign-toplevel list".into(),
        }
    }

    use wayland_client::{protocol::wl_registry, Connection, Dispatch, Proxy, QueueHandle};
    use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
        ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
    };

    struct State {
        list: Option<ExtForeignToplevelListV1>,
        events: Vec<ForeignToplevelListEvent>,
        /// handle ptr id → pending title/app
        pending: std::collections::HashMap<u32, (String, String, String)>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for State {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                if interface == "ext_foreign_toplevel_list_v1" {
                    let v = version.min(1);
                    state.list =
                        Some(registry.bind::<ExtForeignToplevelListV1, _, _>(name, v, qh, ()));
                }
            }
        }
    }

    impl Dispatch<ExtForeignToplevelListV1, ()> for State {
        fn event(
            state: &mut Self,
            _: &ExtForeignToplevelListV1,
            event: ext_foreign_toplevel_list_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                    let id = toplevel.id().protocol_id();
                    state
                        .pending
                        .insert(id, (format!("ftl-{id}"), String::new(), String::new()));
                }
                ext_foreign_toplevel_list_v1::Event::Finished => {
                    state.events.push(ForeignToplevelListEvent::Finished);
                }
                _ => {}
            }
        }

        // The `toplevel` event carries a new_id: wayland-client requires this
        // specialization to build the child proxy's dispatch data, and its
        // default implementation is a hard `panic!` in a non-unwinding
        // context — i.e. without this, the first toplevel a real compositor
        // (labwc, KDE) announces aborts the whole shell. Found live on
        // 2026-07-27: opening Force Quit under labwc killed the session.
        wayland_client::event_created_child!(State, ExtForeignToplevelListV1, [
            ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
        ]);
    }

    impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
        fn event(
            state: &mut Self,
            handle: &ExtForeignToplevelHandleV1,
            event: ext_foreign_toplevel_handle_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            let id = handle.id().protocol_id();
            match event {
                ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                    if let Some(e) = state.pending.get_mut(&id) {
                        e.1 = title;
                    }
                }
                ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                    if let Some(e) = state.pending.get_mut(&id) {
                        e.2 = app_id;
                    }
                }
                ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                    if let Some(e) = state.pending.get_mut(&id) {
                        e.0 = identifier;
                    }
                }
                ext_foreign_toplevel_handle_v1::Event::Done => {
                    if let Some((hid, title, app_id)) = state.pending.get(&id).cloned() {
                        state.events.push(ForeignToplevelListEvent::Toplevel {
                            handle_id: hid,
                            title,
                            app_id,
                        });
                    }
                }
                ext_foreign_toplevel_handle_v1::Event::Closed => {
                    let hid = state
                        .pending
                        .get(&id)
                        .map(|e| e.0.clone())
                        .unwrap_or_else(|| format!("ftl-{id}"));
                    state
                        .events
                        .push(ForeignToplevelListEvent::Closed { handle_id: hid });
                    state.pending.remove(&id);
                    // The watcher keeps one connection for hours, so release the
                    // closed handle object instead of leaking one per window.
                    handle.destroy();
                }
                _ => {}
            }
        }
    }

    #[cfg(test)]
    mod watcher_tests {
        use super::*;
        use std::collections::BTreeSet;
        use std::io::Read;
        use std::time::Duration;

        fn toplevel(id: &str) -> ForeignToplevelListEvent {
            ForeignToplevelListEvent::Toplevel {
                handle_id: id.into(),
                title: format!("title-{id}"),
                app_id: "app".into(),
            }
        }

        fn wake_is_pending(watcher: &ForeignToplevelWatcher) -> bool {
            let mut buf = [0u8; 8];
            matches!((&watcher.wake_rx).read(&mut buf), Ok(n) if n > 0)
        }

        #[test]
        fn publish_queues_events_and_wakes_the_shell() {
            let (watcher, sink) = channel().unwrap();
            let mut known = BTreeSet::new();
            let mut events = vec![toplevel("a"), ForeignToplevelListEvent::Finished];

            let finished = publish_batch(&sink, &mut known, &mut events);

            assert!(finished, "a Finished in the batch ends the connection");
            assert!(wake_is_pending(&watcher), "non-empty batch must wake");
            assert_eq!(
                watcher.take_events(),
                vec![toplevel("a")],
                "Finished is not queued"
            );
            assert!(watcher.take_events().is_empty());
        }

        #[test]
        fn empty_batch_does_not_wake_the_shell() {
            let (watcher, sink) = channel().unwrap();
            let mut known = BTreeSet::new();
            let mut events = Vec::new();

            publish_batch(&sink, &mut known, &mut events);

            assert!(!wake_is_pending(&watcher), "no change means no wakeup");
        }

        #[test]
        fn acknowledge_clears_pending_wakes() {
            let (watcher, sink) = channel().unwrap();
            sink.publish(vec![toplevel("a")]);
            sink.publish(vec![toplevel("b")]);
            watcher.acknowledge_wake();
            assert!(!wake_is_pending(&watcher));
        }

        #[test]
        fn known_handles_track_announcements_and_closes() {
            let mut known = BTreeSet::new();
            note_batch(
                &mut known,
                &[
                    toplevel("a"),
                    toplevel("b"),
                    ForeignToplevelListEvent::Closed {
                        handle_id: "a".into(),
                    },
                ],
            );
            assert_eq!(known, BTreeSet::from(["b".to_string()]));
        }

        #[test]
        fn retract_all_closes_each_announced_handle_once() {
            let mut known = BTreeSet::from(["a".to_string(), "b".to_string()]);
            let retracted = retract_all(&mut known);
            assert_eq!(retracted.len(), 2);
            assert!(retracted.contains(&ForeignToplevelListEvent::Closed {
                handle_id: "a".into()
            }));
            assert!(known.is_empty());
            assert!(retract_all(&mut known).is_empty());
        }

        #[test]
        fn reconnect_backoff_doubles_and_caps() {
            assert_eq!(
                next_backoff(Duration::from_millis(250)),
                Duration::from_millis(500)
            );
            assert_eq!(
                next_backoff(Duration::from_secs(20)),
                Duration::from_secs(30)
            );
            assert_eq!(
                next_backoff(Duration::from_secs(30)),
                Duration::from_secs(30)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_toplevel_and_closed() {
        let mut reg = ForeignToplevelRegistry::new();
        apply_foreign_toplevel_list_event(
            &mut reg,
            ForeignToplevelListEvent::Toplevel {
                handle_id: "h1".into(),
                title: "Finder".into(),
                app_id: "finder".into(),
            },
        );
        assert_eq!(reg.len(), 1);
        assert!(reg.force_quit_labels().iter().any(|l| l.contains("Finder")));
        apply_foreign_toplevel_list_event(
            &mut reg,
            ForeignToplevelListEvent::Closed {
                handle_id: "h1".into(),
            },
        );
        assert_eq!(reg.len(), 0);
    }

    #[test]
    fn apply_update_existing() {
        let mut reg = ForeignToplevelRegistry::new();
        apply_foreign_toplevel_list_events(
            &mut reg,
            &[
                ForeignToplevelListEvent::Toplevel {
                    handle_id: "a".into(),
                    title: "Old".into(),
                    app_id: "app".into(),
                },
                ForeignToplevelListEvent::Toplevel {
                    handle_id: "a".into(),
                    title: "New".into(),
                    app_id: "app".into(),
                },
            ],
        );
        assert_eq!(reg.len(), 1);
        let labels = reg.force_quit_labels();
        assert!(labels.iter().any(|l| l.contains("New")));
        assert!(!labels.iter().any(|l| l.contains("Old")));
    }

    #[test]
    fn watcher_does_not_start_without_a_compositor() {
        // Only meaningful where the test environment has no WAYLAND_DISPLAY.
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            assert!(ForeignToplevelWatcher::start().is_none());
        }
    }
}
