//! The desktop's notification server (`org.freedesktop.Notifications`,
//! Desktop Notifications Specification 1.2) and the toast queue the bar
//! shows below its right end.
//!
//! The D-Bus methods run on zbus's thread and only queue messages for the
//! bar; the bar owns the toasts, their expiry timers and the
//! NotificationClosed/ActionInvoked signals.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};

use slopos_services::power::PowerEvent;
use zbus::blocking::Connection;
use zbus::zvariant::OwnedValue;
use zbus::SignalContext;

use crate::bar::history::clip;

pub const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// Toasts shown at once; older ones wait in the queue.
pub const VISIBLE: usize = 3;
/// Toasts kept at once, shown and waiting. A flood drops waiting ones.
pub const MAX_TOASTS: usize = 20;
/// Actions kept from one notification.
pub const MAX_ACTIONS: usize = 8;
/// The longest action key kept. A longer one is left out, not cut, because the
/// sender has to get its own key back.
const MAX_KEY_BYTES: usize = 2048;
/// Default display time when the sender leaves it to the server.
pub const DEFAULT_TIMEOUT_MS: u32 = 6_000;
/// The application name of the bar's own notices.
pub const POWER_APP: &str = "Power";
/// Ids of notices the bar makes itself start here. The server counts up from 1,
/// so the two ranges do not meet, and a notice with a local id is never reported
/// to the server as closed.
pub const LOCAL_ID_BASE: u32 = 0x8000_0000;

/// Whether an id belongs to a notice the bar made itself.
pub fn is_local(id: u32) -> bool {
    id >= LOCAL_ID_BASE
}

/// The notice for a power warning, with the id `id`, or `None` for an event that
/// is not a warning. A low battery times out like any notice; a critical one stays
/// until it is dismissed.
pub fn battery_notice(event: &PowerEvent, id: u32) -> Option<Toast> {
    match event {
        PowerEvent::LowBattery { percentage } => Some(Toast {
            id,
            app: POWER_APP.into(),
            summary: "Battery low".into(),
            body: format!(
                "{:.0}% left. Connect the charger.",
                percentage.clamp(0.0, 100.0)
            ),
            actions: Vec::new(),
            timeout_ms: Some(DEFAULT_TIMEOUT_MS),
        }),
        PowerEvent::CriticalBattery { percentage } => Some(Toast {
            id,
            app: POWER_APP.into(),
            summary: "Battery critically low".into(),
            body: format!(
                "{:.0}% left. Save your work and connect the charger.",
                percentage.clamp(0.0, 100.0)
            ),
            actions: Vec::new(),
            timeout_ms: None,
        }),
        PowerEvent::Changed(_) => None,
    }
}

/// Why a notification closed (spec values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Expired = 1,
    Dismissed = 2,
    Closed = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub id: u32,
    pub app: String,
    pub summary: String,
    pub body: String,
    /// (key, label) pairs; "default" is invoked by clicking the toast.
    pub actions: Vec<(String, String)>,
    /// `None` never expires (critical urgency or timeout 0).
    pub timeout_ms: Option<u32>,
}

impl Toast {
    pub fn default_action(&self) -> Option<&str> {
        self.actions
            .iter()
            .find(|(key, _)| key == "default")
            .map(|(key, _)| key.as_str())
    }
}

#[derive(Debug)]
pub enum Message {
    Show(Toast),
    Close(u32),
}

/// Strip the small markup subset some senders use; SLOPOS shows plain text.
pub fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// Build a toast from a Notify call's arguments.
pub fn toast(
    id: u32,
    app: &str,
    summary: &str,
    body: &str,
    actions: &[String],
    critical: bool,
    expire_timeout: i32,
) -> Toast {
    Toast {
        id,
        app: clip(&plain(app)),
        summary: clip(&plain(summary)),
        body: clip(&plain(body)),
        actions: actions
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|[key, _]| key.len() <= MAX_KEY_BYTES)
            .take(MAX_ACTIONS)
            .map(|[key, label]| (key.clone(), clip(label)))
            .collect(),
        timeout_ms: match (critical, expire_timeout) {
            (true, _) | (_, 0) => None,
            (_, t) if t < 0 => Some(DEFAULT_TIMEOUT_MS),
            (_, t) => Some(t as u32),
        },
    }
}

/// The id for a Notify call. A sender may replace only an id this server
/// issued: anything else, including the bar's own range, gets a new one.
fn assign_id(next: &AtomicU32, replaces_id: u32) -> u32 {
    if replaces_id != 0 && replaces_id < next.load(Ordering::Relaxed).min(LOCAL_ID_BASE) {
        return replaces_id;
    }
    (next.fetch_add(1, Ordering::Relaxed) % LOCAL_ID_BASE).max(1)
}

struct Server {
    sender: Mutex<Sender<Message>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    next_id: AtomicU32,
}

impl Server {
    fn send(&self, message: Message) {
        if let Ok(sender) = self.sender.lock() {
            let _ = sender.send(message);
        }
        (self.wake)();
    }
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into(), "actions".into(), "persistence".into()]
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let id = assign_id(&self.next_id, replaces_id);
        let critical = hints
            .get("urgency")
            .and_then(|value| u8::try_from(&**value).ok())
            == Some(2);
        self.send(Message::Show(toast(
            id,
            &app_name,
            &summary,
            &body,
            &actions,
            critical,
            expire_timeout,
        )));
        id
    }

    fn close_notification(&self, id: u32) {
        self.send(Message::Close(id));
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "SLOPOS".into(),
            "SLOPOS".into(),
            env!("CARGO_PKG_VERSION").into(),
            "1.2".into(),
        )
    }

    #[zbus(signal)]
    async fn notification_closed(
        context: &SignalContext<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(
        context: &SignalContext<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;
}

/// The running server: owns the bus name until dropped.
pub struct Notifications {
    connection: Connection,
    pub messages: Receiver<Message>,
}

impl Notifications {
    /// Serve the notification name, unless another daemon already does.
    pub fn start(wake: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        let (sender, messages) = mpsc::channel();
        let server = Server {
            sender: Mutex::new(sender),
            wake: Arc::new(wake),
            next_id: AtomicU32::new(1),
        };
        let connection = zbus::blocking::connection::Builder::session()
            .and_then(|builder| builder.name(NAME))
            .and_then(|builder| builder.serve_at(PATH, server))
            .and_then(|builder| builder.build());
        match connection {
            Ok(connection) => Some(Self {
                connection,
                messages,
            }),
            Err(error) => {
                log::info!("not serving notifications: {error}");
                None
            }
        }
    }

    pub fn closed(&self, id: u32, reason: Reason) {
        if let Ok(server) = self.connection.object_server().interface::<_, Server>(PATH) {
            let _ = zbus::block_on(Server::notification_closed(
                server.signal_context(),
                id,
                reason as u32,
            ));
        }
    }

    pub fn invoked(&self, id: u32, action: &str) {
        if let Ok(server) = self.connection.object_server().interface::<_, Server>(PATH) {
            let _ = zbus::block_on(Server::action_invoked(server.signal_context(), id, action));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_arguments_become_plain_toasts() {
        let toast = toast(
            4,
            "Mail",
            "<b>New</b> message",
            "From A &amp; B",
            &[
                "default".into(),
                "Open".into(),
                "later".into(),
                "Later".into(),
            ],
            false,
            -1,
        );
        assert_eq!(toast.summary, "New message");
        assert_eq!(toast.body, "From A & B");
        assert_eq!(toast.default_action(), Some("default"));
        assert_eq!(toast.actions.len(), 2);
        assert_eq!(toast.timeout_ms, Some(DEFAULT_TIMEOUT_MS));
        let critical = super::toast(5, "", "Battery low", "", &[], true, 3000);
        assert_eq!(critical.timeout_ms, None);
        assert_eq!(super::toast(6, "", "", "", &[], false, 0).timeout_ms, None);
        assert_eq!(
            super::toast(7, "", "", "", &[], false, 1500).timeout_ms,
            Some(1500)
        );
    }

    #[test]
    fn only_an_id_this_server_issued_can_be_replaced() {
        let next = AtomicU32::new(1);
        let first = assign_id(&next, 0);
        let second = assign_id(&next, 0);
        assert_eq!((first, second), (1, 2));
        assert_eq!(assign_id(&next, first), first);
        // An id never issued, and one in the bar's own range, get a new one.
        assert_eq!(assign_id(&next, 900), 3);
        assert_eq!(assign_id(&next, LOCAL_ID_BASE), 4);
        // The counter never reaches the bar's range.
        let next = AtomicU32::new(LOCAL_ID_BASE);
        assert!(!is_local(assign_id(&next, 0)));
    }

    #[test]
    fn a_senders_text_and_actions_are_bounded() {
        let long = "x".repeat(100_000);
        let mut actions = vec!["open".to_owned(), long.clone()];
        actions.extend([long.clone(), "too long a key".to_owned()]);
        for n in 0..100 {
            actions.extend([format!("key{n}"), long.clone()]);
        }
        let toast = super::toast(1, &long, &long, &long, &actions, false, -1);
        for text in [&toast.app, &toast.summary, &toast.body] {
            assert!(text.chars().count() <= 512, "{}", text.len());
        }
        assert_eq!(toast.actions.len(), MAX_ACTIONS);
        assert_eq!(toast.actions[0].0, "open");
        assert!(toast
            .actions
            .iter()
            .all(|(key, label)| key.len() <= 8 && label.chars().count() <= 512));
    }

    #[test]
    fn a_low_battery_notice_times_out_and_a_critical_one_waits_for_the_user() {
        let low = battery_notice(&PowerEvent::LowBattery { percentage: 15.4 }, LOCAL_ID_BASE)
            .expect("a low battery is a notice");
        assert_eq!(low.app, "Power");
        assert_eq!(low.summary, "Battery low");
        assert_eq!(low.body, "15% left. Connect the charger.");
        assert_eq!(low.timeout_ms, Some(DEFAULT_TIMEOUT_MS));
        let critical = battery_notice(
            &PowerEvent::CriticalBattery { percentage: 4.0 },
            LOCAL_ID_BASE + 1,
        )
        .expect("a critical battery is a notice");
        assert_eq!(critical.summary, "Battery critically low");
        assert_eq!(critical.timeout_ms, None, "critical notices are sticky");
    }

    #[test]
    fn a_state_change_is_not_a_notice_and_local_ids_are_kept_apart_from_the_server() {
        assert!(battery_notice(
            &PowerEvent::Changed(slopos_services::power::PowerSnapshot {
                revision: 1,
                availability: slopos_core::capability::Availability::Available,
                battery: None,
                source: slopos_services::power::PowerSource::External,
                suspend: slopos_services::power::SuspendCapability::Unknown,
                lid_present: false,
                lid_closed: None,
            }),
            LOCAL_ID_BASE,
        )
        .is_none());
        assert!(is_local(LOCAL_ID_BASE));
        assert!(!is_local(LOCAL_ID_BASE - 1));
        assert!(!is_local(1), "the server's ids count up from 1");
    }
}
