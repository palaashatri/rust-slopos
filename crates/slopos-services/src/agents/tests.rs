//! Pure state-machine and mapping tests, and fixtures on a private bus. The
//! fixtures run fake NetworkManager and BlueZ agent managers that call the
//! agents' methods, so each method's reply is checked over D-Bus.

use std::{
    collections::HashMap,
    io::BufRead,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use super::PromptOutcome;
use super::{
    bluez::{
        self, BluezAgent, Interaction, PairingDialogs, PairingFailure, PairingReply,
        PairingRequest, Refused,
    },
    close_bounded,
    network_secret::{
        self, NetworkSecretAgent, SecretAgentError, SecretFailure, SecretFlags, SecretKind,
        SecretRefusal, SecretRequest, SecretRequests, SettingsMap,
    },
    owner_connected, register_while_owned, serve_session_agents_on, undo_registration, AgentError,
    DialogAnswer, DialogSpec, FieldKind, FieldSpec, Presenter, PromptCommand, Secret,
    AGENT_IDENTIFIER,
};

const WIFI: &str = "802-11-wireless-security";
const NM_SECRET_IFACE: &str = "org.freedesktop.NetworkManager.SecretAgent";
const NM_ERROR_PREFIX: &str = "org.freedesktop.NetworkManager.SecretAgent.Error.";
const BLUEZ_AGENT_IFACE: &str = "org.bluez.Agent1";
const DEVICE_PATH: &str = "/org/bluez/hci0/dev_00_11_22_33_44_55";
const CONNECTION_PATH: &str = "/org/freedesktop/NetworkManager/Settings/7";

fn chosen(index: usize, text: Option<&str>) -> PromptOutcome {
    PromptOutcome::Answered(DialogAnswer::Chosen {
        index,
        text: text.map(Secret::new),
    })
}

fn wifi_request(flags: u32) -> SecretRequest {
    SecretRequest {
        connection_path: CONNECTION_PATH.into(),
        connection_id: "Home".into(),
        setting: WIFI.into(),
        hints: vec!["psk".into()],
        flags: SecretFlags::from_raw(flags),
        key_mgmt: Some("wpa-psk".into()),
    }
}

// ----- NetworkManager: pure state and mapping ----------------------------

#[test]
fn secret_flags_read_allow_interaction_bit() {
    assert!(SecretFlags::from_raw(0x1).allow_interaction());
    assert!(SecretFlags::from_raw(0x1 | 0x4).allow_interaction());
    assert!(!SecretFlags::from_raw(0x2 | 0x4).allow_interaction());
    assert!(!SecretFlags::from_raw(0).allow_interaction());
}

#[test]
fn wifi_psk_request_maps_to_a_wifi_password_dialog() {
    let (kind, spec) = network_secret::prompt_for(&wifi_request(0x1)).unwrap();
    assert_eq!(kind, SecretKind::WifiPsk);
    assert_eq!(spec.title, "Wi-Fi password");
    assert!(spec.message.contains("Home"));
    assert_eq!(spec.buttons, ["Cancel", "Connect"]);
    assert_eq!(spec.default_button(), 1);
    let field = spec.field.unwrap();
    assert_eq!((field.min_len, field.max_len), (8, 64));
}

#[test]
fn vpn_password_request_maps_to_a_vpn_dialog() {
    let mut request = wifi_request(0x1);
    request.setting = network_secret::VPN.into();
    request.hints = vec!["password".into()];
    let (kind, spec) = network_secret::prompt_for(&request).unwrap();
    assert_eq!(kind, SecretKind::VpnPassword);
    assert_eq!(spec.title, "VPN password");
}

#[test]
fn unsupported_settings_and_hints_are_refused_and_no_prompt_is_shown_without_interaction() {
    let mut eap = wifi_request(0x1);
    eap.setting = "802-1x".into();
    assert_eq!(
        network_secret::prompt_for(&eap),
        Err(SecretRefusal::Unsupported)
    );

    let mut wep = wifi_request(0x1);
    wep.hints = vec!["wep-key0".into()];
    assert_eq!(
        network_secret::prompt_for(&wep),
        Err(SecretRefusal::Unsupported)
    );

    assert_eq!(
        network_secret::prompt_for(&wifi_request(0)),
        Err(SecretRefusal::NoInteraction)
    );
}

#[test]
fn answers_are_validated_per_secret_kind() {
    assert!(network_secret::valid_answer(
        SecretKind::WifiPsk,
        "12345678"
    ));
    assert!(!network_secret::valid_answer(
        SecretKind::WifiPsk,
        "1234567"
    ));
    assert!(network_secret::valid_answer(
        SecretKind::WifiPsk,
        &"ab".repeat(32)
    ));
    assert!(!network_secret::valid_answer(
        SecretKind::WifiPsk,
        &"x".repeat(64)
    ));
    assert!(network_secret::valid_answer(SecretKind::VpnPassword, "p"));
    assert!(!network_secret::valid_answer(SecretKind::VpnPassword, ""));
}

#[test]
fn dialog_outcomes_map_to_nm_secret_results() {
    let ok = network_secret::secret_outcome(SecretKind::WifiPsk, chosen(1, Some("password1")));
    assert_eq!(ok.unwrap().expose(), "password1");
    assert_eq!(
        network_secret::secret_outcome(SecretKind::WifiPsk, chosen(0, Some("password1"))),
        Err(SecretFailure::UserCanceled)
    );
    assert_eq!(
        network_secret::secret_outcome(
            SecretKind::WifiPsk,
            PromptOutcome::Answered(DialogAnswer::Dismissed)
        ),
        Err(SecretFailure::UserCanceled)
    );
    assert_eq!(
        network_secret::secret_outcome(SecretKind::WifiPsk, PromptOutcome::Cancelled),
        Err(SecretFailure::AgentCanceled)
    );
    assert!(matches!(
        network_secret::secret_outcome(SecretKind::WifiPsk, PromptOutcome::Unavailable),
        Err(SecretFailure::NoSecrets(_))
    ));
    assert!(matches!(
        network_secret::secret_outcome(SecretKind::WifiPsk, chosen(1, Some("short"))),
        Err(SecretFailure::NoSecrets(_))
    ));
}

#[test]
fn reply_nests_the_secret_under_the_setting_nm_asked_about() {
    let wifi =
        network_secret::secrets_reply(SecretKind::WifiPsk, &Secret::new("password1")).unwrap();
    assert_eq!(string_at(&wifi, WIFI, "psk"), "password1");

    let vpn =
        network_secret::secrets_reply(SecretKind::VpnPassword, &Secret::new("vpn-pass")).unwrap();
    let secrets = wifi_value(&vpn, "vpn", "secrets");
    let map: HashMap<String, String> = HashMap::try_from(secrets).unwrap();
    assert_eq!(map.get("password").map(String::as_str), Some("vpn-pass"));
}

#[test]
fn open_requests_are_unique_per_connection_and_setting() {
    let mut requests = SecretRequests::default();
    assert!(requests.begin(CONNECTION_PATH, WIFI, 1, ":1.10"));
    assert!(
        !requests.begin(CONNECTION_PATH, WIFI, 2, ":1.10"),
        "duplicate refused"
    );
    assert!(
        requests.begin(CONNECTION_PATH, "vpn", 3, ":1.10"),
        "other setting allowed"
    );

    // A stale id from a superseded request changes nothing, and is not a
    // late answer that may be returned.
    assert!(!requests.finish(CONNECTION_PATH, WIFI, 99));
    assert_eq!(requests.len(), 2);

    assert_eq!(requests.cancel(CONNECTION_PATH, WIFI, ":1.10"), Some(1));
    assert_eq!(requests.cancel(CONNECTION_PATH, WIFI, ":1.10"), None);
    assert!(
        !requests.finish(CONNECTION_PATH, WIFI, 1),
        "cancelled, so late"
    );
    assert!(requests.finish(CONNECTION_PATH, "vpn", 3));
    assert!(requests.is_empty());
}

#[test]
fn a_departed_networkmanager_owner_cancels_only_its_own_requests() {
    let mut requests = SecretRequests::default();
    assert!(requests.begin(CONNECTION_PATH, WIFI, 1, ":1.10"));
    assert!(requests.begin(CONNECTION_PATH, "vpn", 2, ":1.11"));

    assert_eq!(requests.cancel_owner(":1.10"), vec![1]);
    assert!(
        !requests.finish(CONNECTION_PATH, WIFI, 1),
        "its answer is late"
    );
    assert!(
        requests.finish(CONNECTION_PATH, "vpn", 2),
        "other owner keeps its request"
    );
    assert!(requests.is_empty());
}

#[test]
fn wifi_profiles_are_refused_unless_they_use_a_preshared_key() {
    let with_mode = |mode: Option<&str>, hints: Vec<&str>| {
        let mut request = wifi_request(0x1);
        request.key_mgmt = mode.map(str::to_owned);
        request.hints = hints.into_iter().map(str::to_owned).collect();
        network_secret::prompt_for(&request).map(|(kind, _)| kind)
    };
    assert_eq!(
        with_mode(Some("wpa-psk"), vec!["psk"]),
        Ok(SecretKind::WifiPsk)
    );
    assert_eq!(with_mode(Some("sae"), vec![]), Ok(SecretKind::WifiSae));
    assert_eq!(
        with_mode(Some("wpa-psk"), vec![]),
        Ok(SecretKind::WifiPsk),
        "empty hints are valid for a PSK profile"
    );
    // WEP: key-mgmt "none" with an empty hint list used to open a PSK dialog.
    assert_eq!(
        with_mode(Some("none"), vec![]),
        Err(SecretRefusal::Unsupported)
    );
    assert_eq!(
        with_mode(Some("none"), vec!["wep-key0"]),
        Err(SecretRefusal::Unsupported)
    );
    // Enterprise profiles and profiles without key management are refused.
    assert_eq!(
        with_mode(Some("wpa-eap"), vec![]),
        Err(SecretRefusal::Unsupported)
    );
    assert_eq!(
        with_mode(Some("ieee8021x"), vec![]),
        Err(SecretRefusal::Unsupported)
    );
    assert_eq!(with_mode(None, vec![]), Err(SecretRefusal::Unsupported));
}

#[test]
fn sae_profiles_take_short_passwords_under_their_own_rule() {
    let mut request = wifi_request(0x1);
    request.key_mgmt = Some("sae".into());
    let (kind, spec) = network_secret::prompt_for(&request).unwrap();
    assert_eq!(kind, SecretKind::WifiSae);
    let field = spec.field.unwrap();
    assert_eq!(field.kind, FieldKind::SaePassphrase);
    assert_eq!((field.min_len, field.max_len), (1, 255));
    // A one-byte SAE password is valid; the WPA-PSK rule would refuse it.
    assert!(field.accepts("p"));
    assert!(network_secret::valid_answer(SecretKind::WifiSae, "p"));
    assert!(!network_secret::valid_answer(SecretKind::WifiSae, ""));
    assert!(!network_secret::valid_answer(
        SecretKind::WifiSae,
        &"x".repeat(256)
    ));
    assert!(
        !network_secret::valid_answer(SecretKind::WifiPsk, "p"),
        "WPA-PSK keeps its own rule"
    );
    // The password goes under the same psk key as a WPA-PSK passphrase.
    let secret = network_secret::secret_outcome(SecretKind::WifiSae, chosen(1, Some("p"))).unwrap();
    let reply = network_secret::secrets_reply(SecretKind::WifiSae, &secret).unwrap();
    assert_eq!(string_at(&reply, WIFI, "psk"), "p");
}

#[test]
fn the_wifi_connect_check_is_the_same_rule_as_the_answer_check() {
    let (_, spec) = network_secret::prompt_for(&wifi_request(0x1)).unwrap();
    let field = spec.field.unwrap();
    assert_eq!(field.kind, FieldKind::WpaPassphrase);
    // Sixty-four characters that are not hex: Connect stays disabled, and the
    // agent refuses the same text.
    let not_hex = "x".repeat(64);
    assert!(!field.accepts(&not_hex));
    assert!(!network_secret::valid_answer(SecretKind::WifiPsk, &not_hex));
    let hex = "ab".repeat(32);
    assert!(field.accepts(&hex));
    assert!(network_secret::valid_answer(SecretKind::WifiPsk, &hex));
    // Eight to sixty-three bytes: 31 two-byte characters is 62 bytes.
    let multibyte = "é".repeat(31);
    assert!(field.accepts(&multibyte));
    assert!(network_secret::valid_answer(
        SecretKind::WifiPsk,
        &multibyte
    ));
    // Thirty-two two-byte characters are 64 bytes, not a hex key.
    let too_long = "é".repeat(32);
    assert!(!field.accepts(&too_long));
    assert!(!network_secret::valid_answer(
        SecretKind::WifiPsk,
        &too_long
    ));
}

#[test]
fn field_limits_count_bytes() {
    let pin = FieldSpec {
        label: "PIN".into(),
        kind: FieldKind::Secret,
        min_len: 1,
        max_len: 16,
    };
    assert!(pin.accepts(&"é".repeat(8)));
    assert!(!pin.accepts(&"é".repeat(9)));
}

#[test]
fn the_vpn_password_limit_is_the_same_in_the_dialog_and_the_answer_check() {
    let mut request = wifi_request(0x1);
    request.setting = network_secret::VPN.into();
    request.hints = vec!["password".into()];
    let (kind, spec) = network_secret::prompt_for(&request).unwrap();
    let field = spec.field.expect("a VPN password has a field");
    let limit = network_secret::VPN_PASSWORD_MAX_LEN;
    assert_eq!(field.max_len, limit, "the dialog states the shared limit");
    for length in [0, 1, limit, limit + 1] {
        let text = "x".repeat(length);
        assert_eq!(
            field.accepts(&text),
            network_secret::valid_answer(kind, &text),
            "the dialog and the answer check agree at {length} bytes"
        );
    }
    assert!(network_secret::valid_answer(kind, &"x".repeat(limit)));
    assert!(!network_secret::valid_answer(kind, &"x".repeat(limit + 1)));
    assert!(!network_secret::valid_answer(kind, ""));
}

#[test]
fn connection_id_comes_from_the_settings_and_falls_back_to_the_path() {
    let mut settings = SettingsMap::new();
    settings.insert(
        "connection".into(),
        HashMap::from([("id".into(), owned("Cafe"))]),
    );
    let named = SecretRequest::new(
        &settings,
        CONNECTION_PATH,
        WIFI,
        vec![],
        SecretFlags::from_raw(1),
    );
    assert_eq!(named.connection_id, "Cafe");
    let unnamed = SecretRequest::new(
        &SettingsMap::new(),
        CONNECTION_PATH,
        WIFI,
        vec![],
        SecretFlags::from_raw(1),
    );
    assert_eq!(unnamed.connection_id, CONNECTION_PATH);
}

// ----- BlueZ: pure state and mapping ---------------------------------------

#[test]
fn device_label_prefers_alias_then_address_then_path() {
    assert_eq!(
        bluez::label_from(Some("Keyboard"), Some("00:11"), DEVICE_PATH),
        "Keyboard"
    );
    assert_eq!(
        bluez::label_from(Some(""), Some("00:11"), DEVICE_PATH),
        "00:11"
    );
    assert_eq!(
        bluez::label_from(None, None, DEVICE_PATH),
        "dev_00_11_22_33_44_55"
    );
}

#[test]
fn pin_and_passkey_validation() {
    assert!(bluez::valid_pin("0000"));
    assert!(!bluez::valid_pin(""));
    assert!(!bluez::valid_pin(&"1".repeat(17)));
    // Nine copies of "é" are 18 bytes, which BlueZ rejects.
    assert!(!bluez::valid_pin(&"é".repeat(9)));
    assert!(bluez::valid_pin(&"é".repeat(8)), "16 bytes is the limit");
    assert_eq!(bluez::parse_passkey("123456"), Some(123_456));
    assert_eq!(bluez::parse_passkey("000000"), Some(0));
    assert_eq!(bluez::parse_passkey("12345"), None);
    assert_eq!(bluez::parse_passkey("1234567"), None);
    assert_eq!(bluez::parse_passkey("12a456"), None);
}

#[test]
fn display_requests_are_detached_and_interactive_ones_wait() {
    let device = DEVICE_PATH.to_owned();
    assert_eq!(
        PairingRequest::DisplayPasskey {
            device: device.clone(),
            passkey: 1,
            entered: 0
        }
        .interaction(),
        Interaction::Display
    );
    assert_eq!(
        PairingRequest::PinCode { device }.interaction(),
        Interaction::Answer
    );
}

#[test]
fn pairing_dialogs_are_specified_per_request_kind() {
    let pin = bluez::pairing_dialog(
        &PairingRequest::PinCode {
            device: DEVICE_PATH.into(),
        },
        "Keyboard",
    );
    assert_eq!(pin.buttons, ["Cancel", "Pair"]);
    assert_eq!(pin.field.as_ref().unwrap().max_len, 16);
    assert!(pin.message.contains("Keyboard"));

    let passkey = bluez::pairing_dialog(
        &PairingRequest::Passkey {
            device: DEVICE_PATH.into(),
        },
        "Keyboard",
    );
    assert_eq!(passkey.field.as_ref().unwrap().min_len, 6);
    assert_eq!(
        passkey.field.as_ref().unwrap().kind,
        super::FieldKind::Digits
    );

    let display = bluez::pairing_dialog(
        &PairingRequest::DisplayPasskey {
            device: DEVICE_PATH.into(),
            passkey: 123,
            entered: 2,
        },
        "Keyboard",
    );
    assert_eq!(display.buttons, ["Close"]);
    assert!(display.field.is_none());
    assert!(display.message.contains("000123"));

    let confirm = bluez::pairing_dialog(
        &PairingRequest::Confirmation {
            device: DEVICE_PATH.into(),
            passkey: 654_321,
        },
        "Keyboard",
    );
    assert_eq!(confirm.buttons, ["No", "Yes"]);
    assert!(confirm.message.contains("654321"));
}

#[test]
fn interactive_answers_map_to_bluez_replies_and_errors() {
    let pin = PairingRequest::PinCode {
        device: DEVICE_PATH.into(),
    };
    assert_eq!(
        bluez::pairing_reply(&pin, chosen(1, Some("0000"))),
        Ok(PairingReply::Pin(Secret::new("0000")))
    );
    assert!(matches!(
        bluez::pairing_reply(&pin, chosen(0, Some("0000"))),
        Err(PairingFailure::Canceled(_))
    ));
    assert!(matches!(
        bluez::pairing_reply(&pin, chosen(1, Some(""))),
        Err(PairingFailure::Rejected(_))
    ));

    let passkey = PairingRequest::Passkey {
        device: DEVICE_PATH.into(),
    };
    assert_eq!(
        bluez::pairing_reply(&passkey, chosen(1, Some("123456"))),
        Ok(PairingReply::Passkey(123_456))
    );
    assert!(matches!(
        bluez::pairing_reply(&passkey, chosen(1, Some("1234567"))),
        Err(PairingFailure::Rejected(_))
    ));

    let confirm = PairingRequest::Confirmation {
        device: DEVICE_PATH.into(),
        passkey: 1,
    };
    assert_eq!(
        bluez::pairing_reply(&confirm, chosen(1, None)),
        Ok(PairingReply::Accepted)
    );
    assert!(matches!(
        bluez::pairing_reply(&confirm, chosen(0, None)),
        Err(PairingFailure::Rejected(_))
    ));

    let service = PairingRequest::AuthorizeService {
        device: DEVICE_PATH.into(),
        uuid: "0000110b".into(),
    };
    assert!(matches!(
        bluez::pairing_reply(&service, chosen(0, None)),
        Err(PairingFailure::Rejected(_))
    ));
    assert!(matches!(
        bluez::pairing_reply(&confirm, PromptOutcome::Cancelled),
        Err(PairingFailure::Canceled(_))
    ));
    assert!(matches!(
        bluez::pairing_reply(&confirm, PromptOutcome::Unavailable),
        Err(PairingFailure::Rejected(_))
    ));
    assert!(matches!(
        bluez::pairing_reply(&confirm, PromptOutcome::Answered(DialogAnswer::Dismissed)),
        Err(PairingFailure::Canceled(_))
    ));
}

#[test]
fn a_passkey_update_behind_the_shown_one_is_superseded() {
    // BlueZ reports how many digits were typed. A handler that runs late must
    // not put an older count back on screen.
    let mut dialogs = PairingDialogs::default();
    assert_eq!(
        dialogs.begin_passkey(1, ":1.5", "/org/bluez/hci0/dev_A", 123456, 2),
        Ok(None)
    );
    assert_eq!(
        dialogs.begin_passkey(2, ":1.5", "/org/bluez/hci0/dev_A", 123456, 1),
        Err(Refused::Busy),
        "a lower count arriving later is stale"
    );
    assert_eq!(
        dialogs.begin_passkey(3, ":1.5", "/org/bluez/hci0/dev_A", 123456, 3),
        Ok(Some(1)),
        "a higher count replaces the one on screen"
    );
    // A different passkey is a different pairing, so its count does not compare.
    assert_eq!(
        dialogs.begin_passkey(4, ":1.5", "/org/bluez/hci0/dev_A", 654321, 1),
        Ok(Some(3))
    );
}

#[test]
fn only_one_interactive_dialog_is_open_and_displays_are_replaced() {
    let mut dialogs = PairingDialogs::default();
    assert_eq!(dialogs.begin(1, Interaction::Answer, ":1.5"), Ok(None));
    assert_eq!(
        dialogs.begin(2, Interaction::Answer, ":1.5"),
        Err(Refused::Busy)
    );
    assert!(!dialogs.finish(2));
    assert!(dialogs.finish(1));

    assert_eq!(dialogs.begin(3, Interaction::Display, ":1.5"), Ok(None));
    assert_eq!(dialogs.begin(4, Interaction::Display, ":1.5"), Ok(Some(3)));
    assert_eq!(dialogs.begin(5, Interaction::Answer, ":1.5"), Ok(Some(4)));
    assert!(!dialogs.finish(4)); // stale: changes nothing
    assert_eq!(dialogs.cancel(), Some(5));
    assert_eq!(dialogs.cancel(), None);
}

#[test]
fn an_older_request_cannot_claim_the_slot_after_a_newer_one() {
    // Lookups finish in any order, so a display update that started first
    // must not replace the newer one.
    let mut dialogs = PairingDialogs::default();
    assert_eq!(dialogs.begin(10, Interaction::Display, ":1.5"), Ok(None));
    assert_eq!(
        dialogs.begin(9, Interaction::Display, ":1.5"),
        Err(Refused::Busy)
    );
    assert!(dialogs.owns(10));
    assert!(!dialogs.owns(9));
    // The older one is refused even after the newer one has finished.
    dialogs.cancel();
    assert_eq!(
        dialogs.begin(9, Interaction::Answer, ":1.5"),
        Err(Refused::Busy)
    );
}

#[test]
fn a_request_must_still_own_the_slot_before_it_is_shown() {
    let mut dialogs = PairingDialogs::default();
    assert_eq!(dialogs.begin(1, Interaction::Answer, ":1.5"), Ok(None));
    // Cancel arrives while the label is being looked up.
    assert_eq!(dialogs.cancel(), Some(1));
    assert!(!dialogs.owns(1));
    assert!(
        !dialogs.finish(1),
        "a cancelled request gives a late answer no effect"
    );
}

#[test]
fn a_departed_bluez_owner_closes_only_its_own_dialog() {
    let mut dialogs = PairingDialogs::default();
    assert_eq!(dialogs.begin(1, Interaction::Display, ":1.20"), Ok(None));
    assert_eq!(
        dialogs.cancel_owner(":1.21"),
        None,
        "another owner's dialog stays"
    );
    assert_eq!(dialogs.cancel_owner(":1.20"), Some(1));
    assert_eq!(dialogs.cancel(), None);
}

#[test]
fn a_closed_slot_admits_nothing_and_hands_back_the_open_dialog() {
    let mut dialogs = PairingDialogs::default();
    assert_eq!(dialogs.begin(1, Interaction::Display, ":1.5"), Ok(None));
    // Teardown closes the slot and takes the dialog it has open to close.
    assert_eq!(dialogs.close(), Some(1));
    assert_eq!(
        dialogs.begin(2, Interaction::Display, ":1.5"),
        Err(Refused::Closed),
        "a display request is refused once closed"
    );
    assert_eq!(
        dialogs.begin(3, Interaction::Answer, ":1.5"),
        Err(Refused::Closed),
        "an interactive request is refused once closed"
    );
    assert_eq!(dialogs.close(), None, "nothing is left to close");
}

// ----- Fixtures on a private bus -------------------------------------------

struct BusDaemon(Child);

impl Drop for BusDaemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn private_bus() -> (BusDaemon, String) {
    let mut daemon = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon must be installed for agent fixture tests");
    let mut address = String::new();
    std::io::BufReader::new(daemon.stdout.as_mut().unwrap())
        .read_line(&mut address)
        .expect("private bus must print its address");
    (BusDaemon(daemon), address.trim().to_owned())
}

type Held = Arc<Mutex<HashMap<u64, oneshot::Sender<DialogAnswer>>>>;

/// What the fixture host did, for assertions.
#[derive(Clone, Default)]
struct HostLog {
    shown: Arc<Mutex<Vec<(u64, DialogSpec)>>>,
    closed: Arc<Mutex<Vec<u64>>>,
}

impl HostLog {
    fn shown_count(&self) -> usize {
        self.shown.lock().unwrap().len()
    }

    fn last_shown(&self) -> (u64, DialogSpec) {
        self.shown.lock().unwrap().last().cloned().unwrap()
    }
}

/// Answers each dialog with `answer`, or holds it open when `answer` returns
/// None, as a host does until the user acts or an agent closes the dialog.
fn spawn_host(
    answer: impl Fn(&DialogSpec) -> Option<DialogAnswer> + Send + 'static,
) -> (Presenter, HostLog) {
    let (presenter, commands) = mpsc::channel::<PromptCommand>(16);
    (presenter, spawn_host_on(commands, answer))
}

/// Run the host loop on `commands`. A withdrawn Show is not shown, as the
/// protocol requires.
fn spawn_host_on(
    mut commands: mpsc::Receiver<PromptCommand>,
    answer: impl Fn(&DialogSpec) -> Option<DialogAnswer> + Send + 'static,
) -> HostLog {
    let log = HostLog::default();
    let host_log = log.clone();
    tokio::spawn(async move {
        let held: Held = Arc::new(Mutex::new(HashMap::new()));
        while let Some(command) = commands.recv().await {
            match command {
                PromptCommand::Show {
                    withdrawn,
                    reply,
                    accepted,
                    ..
                } if *withdrawn.borrow() => {
                    // The request has already ended, so dropping the reply is
                    // the answer the agent gets. The receipt says it was not shown.
                    drop(reply);
                    let _ = accepted.send(false);
                }
                PromptCommand::Show {
                    id,
                    spec,
                    reply,
                    accepted,
                    ..
                } => {
                    let _ = accepted.send(true);
                    host_log.shown.lock().unwrap().push((id, spec.clone()));
                    match answer(&spec) {
                        Some(answer) => {
                            let _ = reply.send(answer);
                        }
                        None => {
                            held.lock().unwrap().insert(id, reply);
                        }
                    }
                }
                PromptCommand::Close { id } => {
                    host_log.closed.lock().unwrap().push(id);
                    // Dropping the reply tells the agent it was cancelled.
                    held.lock().unwrap().remove(&id);
                }
            }
        }
    });
    log
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    for _ in 0..400 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition not reached in time");
}

/// Like [`wait_until`], for a condition that takes seconds to become true.
async fn wait_until_within(limit: Duration, mut condition: impl FnMut() -> bool) {
    timeout(limit, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition not reached in time");
}

fn owned(text: &str) -> OwnedValue {
    OwnedValue::try_from(Value::from(text)).unwrap()
}

fn owned_path(path: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(path).unwrap()
}

fn string_of(value: &OwnedValue) -> String {
    String::try_from(value.try_clone().unwrap()).unwrap()
}

fn wifi_value(reply: &SettingsMap, setting: &str, key: &str) -> OwnedValue {
    reply[setting][key].try_clone().unwrap()
}

fn string_at(reply: &SettingsMap, setting: &str, key: &str) -> String {
    string_of(&reply[setting][key])
}

fn error_name(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, _, _) => name.as_str().to_owned(),
        other => panic!("expected a D-Bus method error, got {other}"),
    }
}

#[derive(Clone, Default)]
struct FakeNetworkManager {
    /// (sender, identifier) for each `Register` call.
    registrations: Arc<Mutex<Vec<(String, String)>>>,
    /// The sender of each `Unregister` call.
    unregistrations: Arc<Mutex<Vec<String>>>,
    /// Makes `Register` accept the call and never reply.
    hang_register: Arc<AtomicBool>,
    /// Set once a `Register` call has arrived while `hang_register` is set.
    register_entered: Arc<AtomicBool>,
    /// Makes `Unregister` fail.
    fail_unregister: Arc<AtomicBool>,
    /// Makes `Register` refuse the call.
    fail_register: Arc<AtomicBool>,
    /// Every `Register` call, refused or not.
    register_calls: Arc<AtomicUsize>,
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.AgentManager")]
impl FakeNetworkManager {
    async fn register(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        identifier: String,
    ) -> zbus::fdo::Result<()> {
        self.register_calls.fetch_add(1, Ordering::SeqCst);
        if self.hang_register.load(Ordering::SeqCst) {
            self.register_entered.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        if self.fail_register.load(Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed("register refused".into()));
        }
        let sender = header.sender().map(ToString::to_string).unwrap_or_default();
        self.registrations
            .lock()
            .unwrap()
            .push((sender, identifier));
        Ok(())
    }

    async fn unregister(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        if self.fail_unregister.load(Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed("unregister refused".into()));
        }
        let sender = header.sender().map(ToString::to_string).unwrap_or_default();
        self.unregistrations.lock().unwrap().push(sender);
        Ok(())
    }
}

/// BlueZ's errors, as the fake manager returns them.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum FakeBluezError {
    #[zbus(error)]
    ZBus(zbus::Error),
    AlreadyExists(String),
    Failed(String),
}

#[derive(Clone, Default)]
struct FakeBluez {
    /// (sender, agent path, capability) for each agent that is registered.
    registrations: Arc<Mutex<Vec<(String, String, String)>>>,
    /// The agent path of each successful `RequestDefaultAgent`.
    defaults: Arc<Mutex<Vec<String>>>,
    /// The agent path of each successful `UnregisterAgent`.
    unregistrations: Arc<Mutex<Vec<String>>>,
    /// Makes `RequestDefaultAgent` fail, as BlueZ does while it is busy.
    fail_default: Arc<AtomicBool>,
    /// Every `RegisterAgent` call, answered or not.
    register_calls: Arc<AtomicUsize>,
    /// Every `RequestDefaultAgent` call, answered or not.
    default_calls: Arc<AtomicUsize>,
    /// Makes the next `RegisterAgent` take effect and then never reply.
    hang_register_once: Arc<AtomicBool>,
    /// Makes `UnregisterAgent` never reply.
    hang_unregister: Arc<AtomicBool>,
    /// Set once an `UnregisterAgent` call has arrived while `hang_unregister`
    /// is set.
    unregister_entered: Arc<AtomicBool>,
}

impl FakeBluez {
    /// Whether `sender` registered `agent`. An agent is identified by its
    /// sender and its path, so another client registering the same path does
    /// not count.
    fn is_registered_by(&self, sender: &str, agent: &str) -> bool {
        self.registrations
            .lock()
            .unwrap()
            .iter()
            .any(|(registered_by, path, _)| registered_by.as_str() == sender && path == agent)
    }
}

#[zbus::interface(name = "org.bluez.AgentManager1")]
impl FakeBluez {
    async fn register_agent(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        agent: OwnedObjectPath,
        capability: String,
    ) -> Result<(), FakeBluezError> {
        self.register_calls.fetch_add(1, Ordering::SeqCst);
        let sender = header.sender().map(ToString::to_string).unwrap_or_default();
        if self.hang_register_once.swap(false, Ordering::SeqCst) {
            // The registration takes effect, but its reply never arrives.
            self.registrations.lock().unwrap().push((
                sender.clone(),
                agent.to_string(),
                capability.clone(),
            ));
            std::future::pending::<()>().await;
        }
        // As BlueZ 5.72 does, a connection that already has an agent at any
        // path gets AlreadyExists.
        let has_agent = self
            .registrations
            .lock()
            .unwrap()
            .iter()
            .any(|(registered_by, _, _)| registered_by.as_str() == sender.as_str());
        if has_agent {
            return Err(FakeBluezError::AlreadyExists("already registered".into()));
        }
        self.registrations
            .lock()
            .unwrap()
            .push((sender, agent.to_string(), capability));
        Ok(())
    }

    async fn request_default_agent(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        agent: OwnedObjectPath,
    ) -> Result<(), FakeBluezError> {
        self.default_calls.fetch_add(1, Ordering::SeqCst);
        let sender = header.sender().map(ToString::to_string).unwrap_or_default();
        if !self.is_registered_by(&sender, agent.as_str()) {
            return Err(FakeBluezError::Failed("the agent is not registered".into()));
        }
        if self.fail_default.load(Ordering::SeqCst) {
            return Err(FakeBluezError::Failed("busy".into()));
        }
        self.defaults.lock().unwrap().push(agent.to_string());
        Ok(())
    }

    async fn unregister_agent(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        agent: OwnedObjectPath,
    ) -> Result<(), FakeBluezError> {
        if self.hang_unregister.load(Ordering::SeqCst) {
            self.unregister_entered.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        let sender = header.sender().map(ToString::to_string).unwrap_or_default();
        let mut registrations = self.registrations.lock().unwrap();
        let before = registrations.len();
        registrations.retain(|(registered_by, path, _)| {
            !(registered_by.as_str() == sender.as_str() && path.as_str() == agent.as_str())
        });
        if registrations.len() == before {
            return Err(FakeBluezError::Failed("the agent is not registered".into()));
        }
        self.unregistrations.lock().unwrap().push(agent.to_string());
        Ok(())
    }
}

fn wifi_connection() -> SettingsMap {
    HashMap::from([
        (
            "connection".to_owned(),
            HashMap::from([("id".to_owned(), owned("Home"))]),
        ),
        (
            WIFI.to_owned(),
            HashMap::from([("key-mgmt".to_owned(), owned("wpa-psk"))]),
        ),
    ])
}

/// A fake NetworkManager on the private bus plus an agent connection that
/// serves the secret agent and registers it, as `serve` does on the system
/// bus.
struct Fixture<M> {
    _bus: BusDaemon,
    _manager_conn: zbus::Connection,
    client: zbus::Connection,
    agent: zbus::Connection,
    fake: M,
    address: String,
    /// The NetworkManager agent's open requests, for the closed-state test.
    secret_state: Option<Arc<Mutex<network_secret::SecretRequests>>>,
}

async fn network_fixture(presenter: Presenter) -> Fixture<FakeNetworkManager> {
    let (bus, address) = private_bus();
    let manager = FakeNetworkManager::default();
    let manager_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.freedesktop.NetworkManager")
        .unwrap()
        .serve_at(
            "/org/freedesktop/NetworkManager/AgentManager",
            manager.clone(),
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let agent_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let agent = NetworkSecretAgent::new(presenter);
    // The fake NetworkManager is the caller of GetSecrets, so the agent serves
    // that owner, as the watch does once it has seen the owner.
    agent
        .manager_owner()
        .set(&manager_conn.unique_name().unwrap().to_string());
    let secret_state = agent.pending_handle();
    agent_conn
        .object_server()
        .at(network_secret::AGENT_PATH, agent)
        .await
        .unwrap();
    network_secret::register_at(&agent_conn, "org.freedesktop.NetworkManager")
        .await
        .unwrap();
    Fixture {
        _bus: bus,
        client: manager_conn.clone(),
        _manager_conn: manager_conn,
        agent: agent_conn,
        fake: manager,
        address,
        secret_state: Some(secret_state),
    }
}

async fn secret_proxy(client: &zbus::Connection, agent: &zbus::Connection) -> zbus::Proxy<'static> {
    zbus::Proxy::new(
        client,
        agent.unique_name().unwrap().to_owned(),
        network_secret::AGENT_PATH,
        NM_SECRET_IFACE,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn network_agent_registers_and_returns_the_typed_wifi_password() {
    let (presenter, host) = spawn_host(|spec| {
        (spec.title == "Wi-Fi password").then(|| chosen_answer(1, "correct horse"))
    });
    let fixture = network_fixture(presenter).await;
    let (client, agent, manager) = (
        fixture.client.clone(),
        fixture.agent.clone(),
        fixture.fake.clone(),
    );

    let registrations = manager.registrations.lock().unwrap().clone();
    assert_eq!(
        registrations,
        vec![(
            agent.unique_name().unwrap().to_string(),
            AGENT_IDENTIFIER.to_owned()
        )]
    );

    let proxy = secret_proxy(&client, &agent).await;
    let reply: SettingsMap = proxy
        .call(
            "GetSecrets",
            &(
                wifi_connection(),
                owned_path(CONNECTION_PATH),
                WIFI,
                vec!["psk".to_owned()],
                0x1u32,
            ),
        )
        .await
        .unwrap();
    assert_eq!(string_at(&reply, WIFI, "psk"), "correct horse");
    // The host records the dialog before it answers, but the log is read only
    // after the D-Bus reply, so wait for the record rather than assume it.
    wait_until(|| host.shown_count() == 1).await;
    assert!(host.last_shown().1.message.contains("Home"));
}

fn chosen_answer(index: usize, text: &str) -> DialogAnswer {
    DialogAnswer::Chosen {
        index,
        text: Some(Secret::new(text)),
    }
}

#[tokio::test]
async fn network_agent_refuses_without_interaction_and_reports_user_cancel() {
    // The command queue is not drained by a host yet, so a Show that the
    // refusal should not have sent stays in it until the test looks.
    let (presenter, mut commands) = mpsc::channel::<PromptCommand>(16);
    let fixture = network_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = secret_proxy(&client, &agent).await;

    let refused: Result<SettingsMap, zbus::Error> = proxy
        .call(
            "GetSecrets",
            &(
                wifi_connection(),
                owned_path(CONNECTION_PATH),
                WIFI,
                vec!["psk".to_owned()],
                0u32,
            ),
        )
        .await;
    assert_eq!(
        error_name(&refused.unwrap_err()),
        format!("{NM_ERROR_PREFIX}NoSecrets")
    );
    // The agent has replied, so any dialog it was going to show is queued now.
    assert!(
        matches!(commands.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
        "no dialog without interaction"
    );

    // A host now answers the next request with the user's cancellation.
    let _host = spawn_host_on(commands, |_| Some(DialogAnswer::Dismissed));
    let cancelled: Result<SettingsMap, zbus::Error> = proxy
        .call(
            "GetSecrets",
            &(
                wifi_connection(),
                owned_path(CONNECTION_PATH),
                WIFI,
                vec!["psk".to_owned()],
                0x1u32,
            ),
        )
        .await;
    assert_eq!(
        error_name(&cancelled.unwrap_err()),
        format!("{NM_ERROR_PREFIX}UserCanceled")
    );
}

#[tokio::test]
async fn cancel_get_secrets_closes_the_open_dialog_and_fails_the_request() {
    let (presenter, host) = spawn_host(|_| None);
    let fixture = network_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = secret_proxy(&client, &agent).await;

    let pending = {
        let proxy = proxy.clone();
        tokio::spawn(async move {
            proxy
                .call::<_, _, SettingsMap>(
                    "GetSecrets",
                    &(
                        wifi_connection(),
                        owned_path(CONNECTION_PATH),
                        WIFI,
                        vec!["psk".to_owned()],
                        0x1u32,
                    ),
                )
                .await
        })
    };
    wait_until(|| host.shown_count() == 1).await;
    let (dialog_id, _) = host.last_shown();

    let _: () = proxy
        .call("CancelGetSecrets", &(owned_path(CONNECTION_PATH), WIFI))
        .await
        .unwrap();
    let result = pending.await.unwrap();
    assert_eq!(
        error_name(&result.unwrap_err()),
        format!("{NM_ERROR_PREFIX}AgentCanceled")
    );
    wait_until(|| host.closed.lock().unwrap().contains(&dialog_id)).await;
}

#[tokio::test]
async fn network_agent_without_a_host_reports_no_secrets_and_save_and_delete_succeed() {
    let (presenter, receiver) = mpsc::channel::<PromptCommand>(1);
    drop(receiver);
    let fixture = network_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = secret_proxy(&client, &agent).await;

    let result: Result<SettingsMap, zbus::Error> = proxy
        .call(
            "GetSecrets",
            &(
                wifi_connection(),
                owned_path(CONNECTION_PATH),
                WIFI,
                vec!["psk".to_owned()],
                0x1u32,
            ),
        )
        .await;
    assert_eq!(
        error_name(&result.unwrap_err()),
        format!("{NM_ERROR_PREFIX}NoSecrets")
    );

    let _: () = proxy
        .call(
            "SaveSecrets",
            &(wifi_connection(), owned_path(CONNECTION_PATH)),
        )
        .await
        .unwrap();
    let _: () = proxy
        .call(
            "DeleteSecrets",
            &(wifi_connection(), owned_path(CONNECTION_PATH)),
        )
        .await
        .unwrap();
}

// ----- BlueZ fixture --------------------------------------------------------

async fn bluez_fixture(presenter: Presenter) -> Fixture<FakeBluez> {
    let (bus, address) = private_bus();
    let fake = FakeBluez::default();
    let manager_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.bluez")
        .unwrap()
        .serve_at("/org/bluez", fake.clone())
        .unwrap()
        .build()
        .await
        .unwrap();
    let client = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let agent_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    agent_conn
        .object_server()
        .at(
            bluez::AGENT_PATH,
            BluezAgent::new(agent_conn.clone(), presenter),
        )
        .await
        .unwrap();
    bluez::register(&agent_conn).await.unwrap();
    Fixture {
        _bus: bus,
        _manager_conn: manager_conn,
        client,
        agent: agent_conn,
        fake,
        address,
        secret_state: None,
    }
}

async fn bluez_proxy(client: &zbus::Connection, agent: &zbus::Connection) -> zbus::Proxy<'static> {
    zbus::Proxy::new(
        client,
        agent.unique_name().unwrap().to_owned(),
        bluez::AGENT_PATH,
        BLUEZ_AGENT_IFACE,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn bluez_agent_registers_as_default_with_keyboard_display_capability() {
    let (presenter, _host) = spawn_host(|_| None);
    let fixture = bluez_fixture(presenter).await;
    let (agent, fake) = (fixture.agent.clone(), fixture.fake.clone());
    let sender = agent.unique_name().unwrap().to_string();
    assert_eq!(
        fake.registrations.lock().unwrap().clone(),
        vec![(
            sender,
            bluez::AGENT_PATH.to_owned(),
            bluez::CAPABILITY.to_owned()
        )]
    );
    assert_eq!(
        fake.defaults.lock().unwrap().clone(),
        vec![bluez::AGENT_PATH.to_owned()]
    );
}

#[tokio::test]
async fn bluez_agent_answers_pin_passkey_confirmation_and_authorization_requests() {
    let (presenter, host) = spawn_host(|spec| match spec.title.as_str() {
        "Pair device" if spec.field.as_ref().is_some_and(|f| f.max_len == 16) => {
            Some(chosen_answer(1, "0000"))
        }
        "Pair device" if spec.field.as_ref().is_some_and(|f| f.max_len == 6) => {
            Some(chosen_answer(1, "123456"))
        }
        "Pair device" if spec.buttons == ["No", "Yes"] => {
            // Confirmation (yes) and authorization (yes) both accept.
            Some(DialogAnswer::Chosen {
                index: 1,
                text: None,
            })
        }
        _ => None,
    });
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = bluez_proxy(&client, &agent).await;
    let device = owned_path(DEVICE_PATH);

    let pin: String = proxy.call("RequestPinCode", &(&device,)).await.unwrap();
    assert_eq!(pin, "0000");
    let passkey: u32 = proxy.call("RequestPasskey", &(&device,)).await.unwrap();
    assert_eq!(passkey, 123_456);
    let _: () = proxy
        .call("RequestConfirmation", &(&device, 123_456u32))
        .await
        .unwrap();
    let _: () = proxy
        .call("RequestAuthorization", &(&device,))
        .await
        .unwrap();
    assert_eq!(host.shown_count(), 4);
}

#[tokio::test]
async fn bluez_agent_rejects_declined_confirmation_and_service_authorization() {
    let (presenter, _host) = spawn_host(|_| {
        Some(DialogAnswer::Chosen {
            index: 0,
            text: None,
        })
    });
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = bluez_proxy(&client, &agent).await;
    let device = owned_path(DEVICE_PATH);

    let confirm: Result<(), zbus::Error> =
        proxy.call("RequestConfirmation", &(&device, 1u32)).await;
    assert_eq!(
        error_name(&confirm.unwrap_err()),
        "org.bluez.Error.Rejected"
    );

    let service: Result<(), zbus::Error> = proxy
        .call(
            "AuthorizeService",
            &(&device, "0000110b-0000-1000-8000-00805f9b34fb"),
        )
        .await;
    assert_eq!(
        error_name(&service.unwrap_err()),
        "org.bluez.Error.Rejected"
    );
}

#[tokio::test]
async fn bluez_display_requests_return_at_once_and_stay_open_until_cancel() {
    let (presenter, host) = spawn_host(|_| None);
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = bluez_proxy(&client, &agent).await;
    let device = owned_path(DEVICE_PATH);

    let _: () = proxy
        .call("DisplayPasskey", &(&device, 123_456u32, 0u16))
        .await
        .unwrap();
    // The call returns once the dialog is queued, so wait for the host to record it.
    wait_until(|| host.shown_count() == 1).await;
    let (dialog_id, spec) = host.last_shown();
    assert!(spec.message.contains("123456"));
    assert_eq!(spec.buttons, ["Close"]);

    let _: () = proxy.call("Cancel", &()).await.unwrap();
    wait_until(|| host.closed.lock().unwrap().contains(&dialog_id)).await;
}

#[tokio::test]
async fn bluez_display_pin_code_is_closed_by_release() {
    let (presenter, host) = spawn_host(|_| None);
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = bluez_proxy(&client, &agent).await;
    let device = owned_path(DEVICE_PATH);

    let _: () = proxy
        .call("DisplayPinCode", &(&device, "4321"))
        .await
        .unwrap();
    wait_until(|| host.shown_count() == 1).await;
    assert!(host.last_shown().1.message.contains("4321"));
    let (dialog_id, _) = host.last_shown();
    let _: () = proxy.call("Release", &()).await.unwrap();
    wait_until(|| host.closed.lock().unwrap().contains(&dialog_id)).await;
}

#[tokio::test]
async fn bluez_cancel_ends_a_pending_pin_request_and_a_second_one_is_refused() {
    let (presenter, host) = spawn_host(|_| None);
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = bluez_proxy(&client, &agent).await;
    let device = owned_path(DEVICE_PATH);

    let pending = {
        let proxy = proxy.clone();
        let device = device.clone();
        tokio::spawn(async move {
            proxy
                .call::<_, _, String>("RequestPinCode", &(&device,))
                .await
        })
    };
    wait_until(|| host.shown_count() == 1).await;

    // A second interactive request while the first is open is refused.
    let second: Result<String, zbus::Error> = proxy.call("RequestPinCode", &(&device,)).await;
    assert_eq!(error_name(&second.unwrap_err()), "org.bluez.Error.Canceled");

    let _: () = proxy.call("Cancel", &()).await.unwrap();
    let first = pending.await.unwrap();
    assert_eq!(error_name(&first.unwrap_err()), "org.bluez.Error.Canceled");
}

#[tokio::test]
async fn bluez_pairing_without_a_host_is_rejected_and_release_succeeds() {
    let (presenter, receiver) = mpsc::channel::<PromptCommand>(1);
    drop(receiver);
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = bluez_proxy(&client, &agent).await;
    let device = owned_path(DEVICE_PATH);

    let result: Result<u32, zbus::Error> = proxy.call("RequestPasskey", &(&device,)).await;
    assert_eq!(error_name(&result.unwrap_err()), "org.bluez.Error.Rejected");
    let _: () = proxy.call("Release", &()).await.unwrap();
}

#[tokio::test]
async fn bluez_display_pin_code_is_rejected_when_no_host_can_show_it() {
    let (presenter, receiver) = mpsc::channel::<PromptCommand>(1);
    drop(receiver);
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = bluez_proxy(&client, &agent).await;
    let device = owned_path(DEVICE_PATH);

    let result: Result<(), zbus::Error> = proxy.call("DisplayPinCode", &(&device, "4321")).await;
    assert_eq!(error_name(&result.unwrap_err()), "org.bluez.Error.Rejected");
}

#[tokio::test]
async fn bluez_register_treats_already_registered_as_success_and_still_requests_default() {
    let (presenter, _host) = spawn_host(|_| None);
    let fixture = bluez_fixture(presenter).await;
    let (agent, fake) = (fixture.agent.clone(), fixture.fake.clone());

    bluez::register(&agent)
        .await
        .expect("AlreadyExists is not an error");
    assert_eq!(
        fake.registrations.lock().unwrap().len(),
        1,
        "not registered twice"
    );
    assert_eq!(
        fake.defaults.lock().unwrap().len(),
        2,
        "the default step runs again"
    );
}

#[tokio::test]
async fn bluez_register_reports_a_failed_default_step() {
    let (presenter, _host) = spawn_host(|_| None);
    let fixture = bluez_fixture(presenter).await;
    let (agent, fake) = (fixture.agent.clone(), fixture.fake.clone());

    fake.fail_default.store(true, Ordering::SeqCst);
    let error = bluez::register(&agent).await.unwrap_err();
    assert_eq!(error_name(&error), "org.bluez.Error.Failed");
}

/// A BlueZ device object: the properties the pairing label reads.
struct FakeDevice {
    alias: String,
}

#[zbus::interface(name = "org.bluez.Device1")]
impl FakeDevice {
    #[zbus(property)]
    fn alias(&self) -> String {
        self.alias.clone()
    }

    #[zbus(property)]
    fn address(&self) -> String {
        "00:11:22:33:44:55".into()
    }
}

#[tokio::test]
async fn device_label_comes_from_the_owner_that_sent_the_request() {
    let (presenter, host) = spawn_host(|_| None);
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    // The owner that sends the request serves the device under its own alias.
    client
        .object_server()
        .at(
            DEVICE_PATH,
            FakeDevice {
                alias: "Keyboard".into(),
            },
        )
        .await
        .unwrap();
    // The current org.bluez owner serves another device at the same path.
    fixture
        ._manager_conn
        .object_server()
        .at(
            DEVICE_PATH,
            FakeDevice {
                alias: "Impostor".into(),
            },
        )
        .await
        .unwrap();
    let proxy = bluez_proxy(&client, &agent).await;
    let call = tokio::spawn(async move {
        let device = owned_path(DEVICE_PATH);
        proxy.call::<_, _, u32>("RequestPasskey", &(&device,)).await
    });
    wait_until(|| host.shown_count() == 1).await;
    let (_, spec) = host.last_shown();
    assert!(spec.message.contains("Keyboard"), "{}", spec.message);
    assert!(!spec.message.contains("Impostor"), "{}", spec.message);
    call.abort();
}

#[tokio::test]
async fn device_label_falls_back_to_the_path_and_never_uses_a_replacement_owner() {
    let (presenter, host) = spawn_host(|_| None);
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    // The requesting owner serves no such device, so its label lookup fails.
    // The current org.bluez owner has one, and must not supply the label.
    fixture
        ._manager_conn
        .object_server()
        .at(
            DEVICE_PATH,
            FakeDevice {
                alias: "Impostor".into(),
            },
        )
        .await
        .unwrap();
    let proxy = bluez_proxy(&client, &agent).await;
    let call = tokio::spawn(async move {
        let device = owned_path(DEVICE_PATH);
        proxy.call::<_, _, u32>("RequestPasskey", &(&device,)).await
    });
    wait_until(|| host.shown_count() == 1).await;
    let (_, spec) = host.last_shown();
    assert!(
        spec.message.contains("dev_00_11_22_33_44_55"),
        "the object path's last segment is the fallback: {}",
        spec.message
    );
    assert!(!spec.message.contains("Impostor"), "{}", spec.message);
    call.abort();
}

#[tokio::test]
async fn a_cancelled_pairing_ends_even_when_its_close_cannot_be_queued() {
    // A queue of one: the Show fills it and no host drains it, so the Close
    // that Cancel sends cannot be queued until the test drains the queue.
    let (presenter, mut commands) = mpsc::channel::<PromptCommand>(1);
    let fixture = bluez_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = bluez_proxy(&client, &agent).await;

    let pending = {
        let proxy = proxy.clone();
        tokio::spawn(async move {
            let device = owned_path(DEVICE_PATH);
            proxy.call::<_, _, u32>("RequestPasskey", &(&device,)).await
        })
    };
    wait_until_within(Duration::from_secs(5), || !commands.is_empty()).await;

    let cancel = {
        let proxy = proxy.clone();
        tokio::spawn(async move { proxy.call::<_, _, ()>("Cancel", &()).await })
    };
    // The withdrawal alone ends the request, so it fails without a Close.
    let result = timeout(Duration::from_secs(2), pending)
        .await
        .expect("the withdrawal ends the request without a Close reaching the host")
        .unwrap();
    assert_eq!(error_name(&result.unwrap_err()), "org.bluez.Error.Canceled");

    // Draining the queue shows the Show as withdrawn, then the Close that was
    // blocked behind it.
    let Some(PromptCommand::Show { withdrawn, .. }) = commands.recv().await else {
        panic!("the queued Show comes first");
    };
    assert!(*withdrawn.borrow(), "a host must not show it");
    assert!(
        matches!(commands.recv().await, Some(PromptCommand::Close { .. })),
        "the Close follows once there is room"
    );
    timeout(Duration::from_secs(5), cancel)
        .await
        .expect("Cancel returns once its Close is queued")
        .unwrap()
        .unwrap();
}

async fn private_connection(address: &str) -> zbus::Connection {
    zbus::connection::Builder::address(address)
        .unwrap()
        .build()
        .await
        .unwrap()
}

#[tokio::test]
async fn register_while_owned_reports_a_departed_owner_by_unique_name() {
    let (_bus, address) = private_bus();
    let watcher = private_connection(&address).await;
    let owner = private_connection(&address).await;
    owner.request_name("org.slopos.Test.Owner").await.unwrap();
    let owner_name = owner.unique_name().unwrap().to_string();

    let (registered_tx, mut registered_rx) = mpsc::channel::<()>(4);
    let (lost_tx, mut lost_rx) = mpsc::channel::<String>(4);
    let task = tokio::spawn({
        let watcher = watcher.clone();
        async move {
            // The sender is kept alive, so the watch runs until it is aborted.
            let (_stop_tx, mut stop) = oneshot::channel::<()>();
            register_while_owned(
                &watcher,
                "org.slopos.Test.Owner",
                move |_owner: String| {
                    let tx = registered_tx.clone();
                    async move {
                        let _ = tx.send(()).await;
                        Ok(())
                    }
                },
                move |name: String| {
                    let tx = lost_tx.clone();
                    async move {
                        let _ = tx.send(name).await;
                    }
                },
                &mut stop,
            )
            .await
        }
    });
    // The first registration runs after the owner-change subscription, so a
    // departure from here on is seen.
    timeout(Duration::from_secs(5), registered_rx.recv())
        .await
        .expect("the owner is registered for")
        .expect("the registration ran");
    drop(owner);
    let lost = timeout(Duration::from_secs(5), lost_rx.recv())
        .await
        .expect("the owner's departure is reported")
        .expect("the loop is still running");
    assert_eq!(lost, owner_name);
    task.abort();
}

#[tokio::test]
async fn register_while_owned_neither_registers_nor_starts_an_absent_service() {
    let (_bus, address) = private_bus();
    let watcher = private_connection(&address).await;
    let calls = Arc::new(Mutex::new(0));
    let counter = calls.clone();
    let (_stop_tx, mut stop) = oneshot::channel::<()>();
    let waited = timeout(
        Duration::from_millis(300),
        register_while_owned(
            &watcher,
            "org.slopos.Test.Absent",
            move |_owner: String| {
                *counter.lock().unwrap() += 1;
                async { Ok(()) }
            },
            |_name: String| async {},
            &mut stop,
        ),
    )
    .await;
    assert!(waited.is_err(), "the loop keeps waiting for an owner");
    assert_eq!(
        *calls.lock().unwrap(),
        0,
        "no registration without an owner"
    );
}

#[tokio::test]
async fn a_watch_stopped_before_the_bus_answers_returns_so_teardown_can_run() {
    let (_bus, address) = private_bus();
    let watcher = private_connection(&address).await;
    let calls = Arc::new(Mutex::new(0));
    let counter = calls.clone();
    // The stop is already sent, so the subscription and the owner lookup are
    // both still waiting on the bus when the watch is asked to stop.
    let (stop_tx, mut stop) = oneshot::channel::<()>();
    stop_tx.send(()).unwrap();
    let outcome = timeout(
        Duration::from_secs(5),
        register_while_owned(
            &watcher,
            "org.slopos.Test.Absent",
            move |_owner: String| {
                *counter.lock().unwrap() += 1;
                async { Ok(()) }
            },
            |_name: String| async {},
            &mut stop,
        ),
    )
    .await
    .expect("the stop ends the watch without waiting for the bus");
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(*calls.lock().unwrap(), 0, "nothing is registered");
}

#[tokio::test]
async fn a_failed_agent_is_reported_without_waiting_for_the_other() {
    let (_bus, address) = private_bus();
    let system = private_connection(&address).await;
    let (presenter, _host) = spawn_host(|_| None);
    // Another object already holds NetworkManager's agent path, so that
    // agent's serve fails at once while BlueZ's stays healthy.
    system
        .object_server()
        .at(
            network_secret::AGENT_PATH,
            NetworkSecretAgent::new(presenter.clone()),
        )
        .await
        .unwrap();
    let mut agents = serve_session_agents_on(&system, presenter);
    let result = timeout(Duration::from_secs(5), agents.wait())
        .await
        .expect("the NetworkManager failure is reported, not held back by BlueZ");
    assert!(matches!(result, Err(AgentError::Bus(_))));
    agents
        .shutdown()
        .await
        .expect("the healthy BlueZ watcher stops cleanly");
}

#[tokio::test]
async fn shutdown_undoes_the_registrations_and_frees_the_agent_paths() {
    let (_bus, address) = private_bus();
    let network = FakeNetworkManager::default();
    let bluez = FakeBluez::default();
    let _network_manager = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.freedesktop.NetworkManager")
        .unwrap()
        .serve_at(
            "/org/freedesktop/NetworkManager/AgentManager",
            network.clone(),
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let _bluez_manager = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.bluez")
        .unwrap()
        .serve_at("/org/bluez", bluez.clone())
        .unwrap()
        .build()
        .await
        .unwrap();
    let system = private_connection(&address).await;

    let (presenter, _host) = spawn_host(|_| None);
    let agents = serve_session_agents_on(&system, presenter);
    wait_until(|| {
        network.registrations.lock().unwrap().len() == 1
            && bluez.defaults.lock().unwrap().len() == 1
    })
    .await;
    agents.shutdown().await.expect("both watchers stop");
    assert_eq!(network.unregistrations.lock().unwrap().len(), 1);
    assert_eq!(bluez.unregistrations.lock().unwrap().len(), 1);
    assert!(bluez.registrations.lock().unwrap().is_empty());

    // The agent objects were removed, so the paths serve again.
    let (presenter, _host) = spawn_host(|_| None);
    let again = serve_session_agents_on(&system, presenter);
    wait_until(|| network.registrations.lock().unwrap().len() == 2).await;
    again.shutdown().await.expect("both watchers stop again");
}

// ----- Sender and owner rules, teardown ordering ----------------------------

#[test]
fn cancel_removes_only_the_request_its_sender_opened() {
    let mut requests = SecretRequests::default();
    assert!(requests.begin(CONNECTION_PATH, WIFI, 1, ":1.10"));
    // Another sender's CancelGetSecrets leaves the owner's prompt in place.
    assert_eq!(requests.cancel(CONNECTION_PATH, WIFI, ":1.11"), None);
    assert!(requests.owns(CONNECTION_PATH, WIFI, 1));
    assert_eq!(requests.cancel(CONNECTION_PATH, WIFI, ":1.10"), Some(1));
}

#[test]
fn a_closed_agent_admits_no_request_and_returns_its_open_dialogs_to_close() {
    let mut requests = SecretRequests::default();
    assert!(requests.begin(CONNECTION_PATH, WIFI, 1, ":1.10"));
    assert_eq!(requests.close_all(), vec![1]);
    assert!(requests.is_closed());
    assert!(
        !requests.begin(CONNECTION_PATH, "vpn", 2, ":1.10"),
        "no request after the agent closed"
    );
    assert!(requests.is_empty());
}

#[tokio::test]
async fn closed_agent_refuses_new_requests_without_a_dialog() {
    // No consumer drains this queue, so a Show that slipped through stays in it.
    let (presenter, mut commands) = mpsc::channel::<PromptCommand>(4);
    let fixture = network_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let state = fixture
        .secret_state
        .clone()
        .expect("the NetworkManager fixture");
    assert!(state.lock().unwrap().close_all().is_empty());

    let proxy = secret_proxy(&client, &agent).await;
    let refused: Result<SettingsMap, zbus::Error> = proxy
        .call(
            "GetSecrets",
            &(
                wifi_connection(),
                owned_path(CONNECTION_PATH),
                WIFI,
                vec!["psk".to_owned()],
                0x1u32,
            ),
        )
        .await;
    assert_eq!(
        error_name(&refused.unwrap_err()),
        format!("{NM_ERROR_PREFIX}AgentCanceled")
    );
    // The refusal came back over D-Bus, so any Show would already be queued.
    assert!(
        commands.try_recv().is_err(),
        "no dialog once the agent is closed"
    );
}

#[tokio::test]
async fn a_get_secrets_call_from_another_sender_is_refused_without_a_dialog() {
    // No consumer drains this queue, so a Show that slipped through stays in it.
    let (presenter, mut commands) = mpsc::channel::<PromptCommand>(4);
    let fixture = network_fixture(presenter).await;
    let (other, agent) = (
        private_connection(&fixture.address).await,
        fixture.agent.clone(),
    );
    let proxy = secret_proxy(&other, &agent).await;
    let refused: Result<SettingsMap, zbus::Error> = proxy
        .call(
            "GetSecrets",
            &(
                wifi_connection(),
                owned_path(CONNECTION_PATH),
                WIFI,
                vec!["psk".to_owned()],
                0x1u32,
            ),
        )
        .await;
    assert_eq!(
        error_name(&refused.unwrap_err()),
        format!("{NM_ERROR_PREFIX}NoSecrets")
    );
    // The refusal came back over D-Bus, so any Show would already be queued.
    assert!(
        commands.try_recv().is_err(),
        "no dialog for a stranger's request"
    );
}

#[tokio::test]
async fn cancel_from_another_sender_leaves_the_owners_prompt_open() {
    let (presenter, host) = spawn_host(|_| None);
    let fixture = network_fixture(presenter).await;
    let (client, agent) = (fixture.client.clone(), fixture.agent.clone());
    let proxy = secret_proxy(&client, &agent).await;
    let in_flight = {
        let proxy = proxy.clone();
        tokio::spawn(async move {
            proxy
                .call::<_, _, SettingsMap>(
                    "GetSecrets",
                    &(
                        wifi_connection(),
                        owned_path(CONNECTION_PATH),
                        WIFI,
                        vec!["psk".to_owned()],
                        0x1u32,
                    ),
                )
                .await
        })
    };
    wait_until(|| host.shown_count() == 1).await;
    let (dialog_id, _) = host.last_shown();

    let other = private_connection(&fixture.address).await;
    let other_proxy = secret_proxy(&other, &agent).await;
    let _: () = other_proxy
        .call("CancelGetSecrets", &(owned_path(CONNECTION_PATH), WIFI))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !host.closed.lock().unwrap().contains(&dialog_id),
        "a stranger cannot close the prompt"
    );
    assert!(
        !in_flight.is_finished(),
        "the owner's request is still open"
    );

    // The owner's own cancel still ends the request.
    let _: () = proxy
        .call("CancelGetSecrets", &(owned_path(CONNECTION_PATH), WIFI))
        .await
        .unwrap();
    let result = in_flight.await.unwrap();
    assert_eq!(
        error_name(&result.unwrap_err()),
        format!("{NM_ERROR_PREFIX}AgentCanceled")
    );
    wait_until(|| host.closed.lock().unwrap().contains(&dialog_id)).await;
}

#[tokio::test]
async fn unregister_is_sent_to_the_owner_it_names_not_the_well_known_name() {
    let (_bus, address) = private_bus();
    let well_known = FakeNetworkManager::default();
    let _named = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.freedesktop.NetworkManager")
        .unwrap()
        .serve_at(
            "/org/freedesktop/NetworkManager/AgentManager",
            well_known.clone(),
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let recorded = FakeNetworkManager::default();
    let recorded_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .serve_at(
            "/org/freedesktop/NetworkManager/AgentManager",
            recorded.clone(),
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let agent = private_connection(&address).await;
    let owner = recorded_conn.unique_name().unwrap().to_string();
    network_secret::unregister_at(&agent, &owner)
        .await
        .expect("the recorded owner answers");
    assert_eq!(recorded.unregistrations.lock().unwrap().len(), 1);
    assert!(well_known.unregistrations.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bluez_unregister_is_sent_to_the_owner_it_names() {
    let (_bus, address) = private_bus();
    let well_known = FakeBluez::default();
    let _named = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.bluez")
        .unwrap()
        .serve_at("/org/bluez", well_known.clone())
        .unwrap()
        .build()
        .await
        .unwrap();
    let recorded = FakeBluez::default();
    let recorded_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .serve_at("/org/bluez", recorded.clone())
        .unwrap()
        .build()
        .await
        .unwrap();
    let agent = private_connection(&address).await;
    let owner = recorded_conn.unique_name().unwrap().to_string();
    bluez::register_agent_at(&agent, &owner).await.unwrap();
    bluez::unregister_at(&agent, &owner)
        .await
        .expect("the recorded owner answers");
    assert_eq!(recorded.unregistrations.lock().unwrap().len(), 1);
    assert!(well_known.unregistrations.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bluez_teardown_undoes_an_accepted_agent_whose_default_step_failed() {
    let (_bus, address) = private_bus();
    let fake = FakeBluez::default();
    fake.fail_default.store(true, Ordering::SeqCst);
    let _manager = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.bluez")
        .unwrap()
        .serve_at("/org/bluez", fake.clone())
        .unwrap()
        .build()
        .await
        .unwrap();
    let system = private_connection(&address).await;
    let (presenter, _host) = spawn_host(|_| None);
    let (stop_tx, stop) = oneshot::channel();
    let serving = tokio::spawn({
        let system = system.clone();
        async move { bluez::serve(&system, presenter, stop).await }
    });
    // Wait for every try of the failing default step. The registration was
    // recorded before that step, so the outcome does not depend on the timing
    // of the stop: whatever call is still in flight, teardown undoes it.
    wait_until(|| fake.default_calls.load(Ordering::SeqCst) == 3).await;
    stop_tx.send(()).unwrap();
    let result = timeout(Duration::from_secs(10), serving)
        .await
        .expect("teardown finishes")
        .unwrap();
    result.expect("the watch stopped cleanly");
    assert_eq!(
        fake.unregistrations.lock().unwrap().len(),
        1,
        "the accepted registration is undone although the default step never succeeded"
    );
}

#[tokio::test]
async fn shutdown_interrupts_a_registration_the_manager_never_answers() {
    let (_bus, address) = private_bus();
    let manager = FakeNetworkManager::default();
    manager.hang_register.store(true, Ordering::SeqCst);
    let _manager_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.freedesktop.NetworkManager")
        .unwrap()
        .serve_at(
            "/org/freedesktop/NetworkManager/AgentManager",
            manager.clone(),
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let system = private_connection(&address).await;
    let (presenter, _host) = spawn_host(|_| None);
    let (stop_tx, stop) = oneshot::channel();
    let serving = tokio::spawn({
        let system = system.clone();
        async move { network_secret::serve(&system, presenter, stop).await }
    });
    wait_until(|| manager.register_entered.load(Ordering::SeqCst)).await;
    stop_tx.send(()).unwrap();
    let result = timeout(Duration::from_secs(5), serving)
        .await
        .expect("shutdown does not wait for the unanswered Register")
        .unwrap();
    result.expect("the watch stopped cleanly");
    assert_eq!(
        manager.unregistrations.lock().unwrap().len(),
        1,
        "the call may have taken effect, so teardown still asks the owner to undo it"
    );
}

#[tokio::test]
async fn shutdown_reports_a_failed_unregister_while_the_manager_is_still_there() {
    let (_bus, address) = private_bus();
    let manager = FakeNetworkManager::default();
    manager.fail_unregister.store(true, Ordering::SeqCst);
    let _manager_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.freedesktop.NetworkManager")
        .unwrap()
        .serve_at(
            "/org/freedesktop/NetworkManager/AgentManager",
            manager.clone(),
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let system = private_connection(&address).await;
    let (presenter, _host) = spawn_host(|_| None);
    let (stop_tx, stop) = oneshot::channel();
    let serving = tokio::spawn({
        let system = system.clone();
        async move { network_secret::serve(&system, presenter, stop).await }
    });
    wait_until(|| manager.registrations.lock().unwrap().len() == 1).await;
    stop_tx.send(()).unwrap();
    let result = timeout(Duration::from_secs(5), serving)
        .await
        .expect("teardown finishes")
        .unwrap();
    assert!(
        matches!(result, Err(AgentError::Bus(_))),
        "the remote cleanup failure is reported: {result:?}"
    );
}

#[tokio::test]
async fn a_failed_registration_is_not_recorded_for_teardown() {
    let (_bus, address) = private_bus();
    let manager = FakeNetworkManager::default();
    manager.fail_register.store(true, Ordering::SeqCst);
    let _manager_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.freedesktop.NetworkManager")
        .unwrap()
        .serve_at(
            "/org/freedesktop/NetworkManager/AgentManager",
            manager.clone(),
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let system = private_connection(&address).await;
    let (presenter, _host) = spawn_host(|_| None);
    let (stop_tx, stop) = oneshot::channel();
    let serving = tokio::spawn({
        let system = system.clone();
        async move { network_secret::serve(&system, presenter, stop).await }
    });
    // Every try is refused, so the watch gives up on this owner after its retries.
    wait_until_within(Duration::from_secs(10), || {
        manager.register_calls.load(Ordering::SeqCst) == 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    stop_tx.send(()).unwrap();
    timeout(Duration::from_secs(5), serving)
        .await
        .expect("teardown finishes")
        .unwrap()
        .expect("the watch stopped cleanly");
    assert!(
        manager.unregistrations.lock().unwrap().is_empty(),
        "a refused registration is not undone, because nothing was registered"
    );
}

// ----- Registration records and teardown, per review finding -----------------

/// A BlueZ manager served as `org.bluez` on `address`.
async fn bluez_manager(address: &str, fake: &FakeBluez) -> zbus::Connection {
    zbus::connection::Builder::address(address)
        .unwrap()
        .name("org.bluez")
        .unwrap()
        .serve_at("/org/bluez", fake.clone())
        .unwrap()
        .build()
        .await
        .unwrap()
}

#[tokio::test]
async fn bluez_teardown_leaves_a_registration_it_did_not_make() {
    let (_bus, address) = private_bus();
    let fake = FakeBluez::default();
    let _manager = bluez_manager(&address, &fake).await;
    let system = private_connection(&address).await;
    // The connection already has the agent at this path before the watch starts.
    bluez::register_agent_at(&system, "org.bluez")
        .await
        .unwrap();

    let (presenter, _host) = spawn_host(|_| None);
    let (stop_tx, stop) = oneshot::channel();
    let serving = tokio::spawn({
        let system = system.clone();
        async move { bluez::serve(&system, presenter, stop).await }
    });
    // BlueZ answers AlreadyExists, and the default step still runs.
    wait_until(|| fake.defaults.lock().unwrap().len() == 1).await;
    stop_tx.send(()).unwrap();
    timeout(Duration::from_secs(10), serving)
        .await
        .expect("teardown finishes")
        .unwrap()
        .expect("the watch stopped cleanly");
    assert!(
        fake.unregistrations.lock().unwrap().is_empty(),
        "AlreadyExists alone is no proof this watch made the registration, so teardown does not undo it"
    );
    assert_eq!(fake.registrations.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn bluez_teardown_does_not_undo_an_agent_registered_at_another_path() {
    let (_bus, address) = private_bus();
    let fake = FakeBluez::default();
    let _manager = bluez_manager(&address, &fake).await;
    let system = private_connection(&address).await;
    // The connection's agent sits at another path, which this watch does not serve.
    let other = owned_path("/org/slopos/OtherAgent");
    system
        .call_method(
            Some("org.bluez"),
            "/org/bluez",
            Some("org.bluez.AgentManager1"),
            "RegisterAgent",
            &(&other, bluez::CAPABILITY),
        )
        .await
        .unwrap();

    let (presenter, _host) = spawn_host(|_| None);
    let (stop_tx, stop) = oneshot::channel();
    let serving = tokio::spawn({
        let system = system.clone();
        async move { bluez::serve(&system, presenter, stop).await }
    });
    // BlueZ answers AlreadyExists, and every default step fails: the agent is not at this path.
    wait_until_within(Duration::from_secs(10), || {
        fake.default_calls.load(Ordering::SeqCst) == 3
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    stop_tx.send(()).unwrap();
    timeout(Duration::from_secs(10), serving)
        .await
        .expect("teardown finishes")
        .unwrap()
        .expect("the watch stopped cleanly");
    assert!(
        fake.unregistrations.lock().unwrap().is_empty(),
        "the agent at the other path is not this watch's to undo"
    );
    assert_eq!(
        fake.registrations.lock().unwrap().len(),
        1,
        "that registration is left in place"
    );
}

#[tokio::test]
async fn bluez_teardown_undoes_a_registration_whose_reply_timed_out() {
    let (_bus, address) = private_bus();
    let fake = FakeBluez::default();
    // The first RegisterAgent takes effect, but its reply never arrives.
    fake.hang_register_once.store(true, Ordering::SeqCst);
    let _manager = bluez_manager(&address, &fake).await;
    let system = private_connection(&address).await;

    let (presenter, _host) = spawn_host(|_| None);
    let (stop_tx, stop) = oneshot::channel();
    let serving = tokio::spawn({
        let system = system.clone();
        async move { bluez::serve(&system, presenter, stop).await }
    });
    // The call times out after its bound. The retry finds the agent there
    // already, and the default step runs.
    wait_until_within(Duration::from_secs(20), || {
        fake.defaults.lock().unwrap().len() == 1
    })
    .await;
    stop_tx.send(()).unwrap();
    timeout(Duration::from_secs(10), serving)
        .await
        .expect("teardown finishes")
        .unwrap()
        .expect("the watch stopped cleanly");
    assert_eq!(
        fake.unregistrations.lock().unwrap().len(),
        1,
        "a reply that never came may have registered the agent, so teardown undoes it"
    );
}

#[tokio::test]
async fn bluez_teardown_refuses_a_display_request_that_arrives_while_it_unregisters() {
    let (_bus, address) = private_bus();
    let fake = FakeBluez::default();
    let _manager = bluez_manager(&address, &fake).await;
    let system = private_connection(&address).await;
    let client = private_connection(&address).await;
    // The test reads this queue itself, so every Show and Close is seen.
    let (presenter, mut commands) = mpsc::channel::<PromptCommand>(8);
    let (stop_tx, stop) = oneshot::channel();
    let serving = tokio::spawn({
        let system = system.clone();
        async move { bluez::serve(&system, presenter, stop).await }
    });
    wait_until(|| fake.defaults.lock().unwrap().len() == 1).await;
    let proxy = bluez_proxy(&client, &system).await;
    let device = owned_path(DEVICE_PATH);

    // A display dialog is open when teardown starts. The call returns once the
    // host has the dialog on screen, so it runs alongside this reader, and the
    // reader acknowledges the Show the way a real host does.
    let shown_call = tokio::spawn({
        let (proxy, device) = (proxy.clone(), device.clone());
        async move {
            let _: () = proxy
                .call("DisplayPasskey", &(&device, 123_456u32, 0u16))
                .await?;
            Ok::<(), zbus::Error>(())
        }
    });
    let Some(PromptCommand::Show {
        id: shown,
        accepted,
        ..
    }) = commands.recv().await
    else {
        panic!("expected the first Show");
    };
    accepted
        .send(true)
        .expect("the agent waits for the receipt");
    shown_call.await.unwrap().unwrap();
    fake.hang_unregister.store(true, Ordering::SeqCst);
    stop_tx.send(()).unwrap();
    // Teardown now waits in UnregisterAgent, with the agent still served and
    // its dialog slot already closed.
    wait_until(|| fake.unregister_entered.load(Ordering::SeqCst)).await;
    let refused: Result<(), zbus::Error> = proxy
        .call("DisplayPasskey", &(&device, 654_321u32, 0u16))
        .await;
    assert_eq!(
        error_name(&refused.unwrap_err()),
        "org.bluez.Error.Rejected"
    );
    assert!(
        matches!(commands.try_recv(), Ok(PromptCommand::Close { id }) if id == shown),
        "teardown closed the dialog it had open"
    );
    assert!(
        commands.try_recv().is_err(),
        "no Show was queued while the agent was stopping"
    );
    serving.abort();
}

#[tokio::test]
async fn a_lost_owner_that_stays_connected_is_still_undone_at_teardown() {
    let (_bus, address) = private_bus();
    let first = FakeNetworkManager::default();
    let first_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.freedesktop.NetworkManager")
        .unwrap()
        .serve_at(
            "/org/freedesktop/NetworkManager/AgentManager",
            first.clone(),
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    let system = private_connection(&address).await;
    let (presenter, _host) = spawn_host(|_| None);
    let (stop_tx, stop) = oneshot::channel();
    let serving = tokio::spawn({
        let system = system.clone();
        async move { network_secret::serve(&system, presenter, stop).await }
    });
    wait_until(|| first.registrations.lock().unwrap().len() == 1).await;

    // The first owner gives up the name but stays connected. A second owner
    // takes the name and is registered with as well.
    first_conn
        .release_name("org.freedesktop.NetworkManager")
        .await
        .unwrap();
    let second = FakeNetworkManager::default();
    let _second_conn = zbus::connection::Builder::address(address.as_str())
        .unwrap()
        .name("org.freedesktop.NetworkManager")
        .unwrap()
        .serve_at(
            "/org/freedesktop/NetworkManager/AgentManager",
            second.clone(),
        )
        .unwrap()
        .build()
        .await
        .unwrap();
    wait_until_within(Duration::from_secs(5), || {
        second.registrations.lock().unwrap().len() == 1
    })
    .await;

    stop_tx.send(()).unwrap();
    timeout(Duration::from_secs(10), serving)
        .await
        .expect("teardown finishes")
        .unwrap()
        .expect("the watch stopped cleanly");
    assert_eq!(
        first.unregistrations.lock().unwrap().len(),
        1,
        "the first owner is still connected and holds the agent, so it is asked to undo it"
    );
    assert_eq!(
        second.unregistrations.lock().unwrap().len(),
        1,
        "the replacement's own registration is undone as well"
    );
}

#[tokio::test]
async fn a_failed_unregister_stands_while_its_owner_is_connected() {
    let (_bus, address) = private_bus();
    let system = private_connection(&address).await;
    let owner = private_connection(&address).await;
    // The owner held the well-known name and lost it to another connection,
    // which must not make the owner's error disappear.
    owner.request_name("org.slopos.Test.Moved").await.unwrap();
    owner.release_name("org.slopos.Test.Moved").await.unwrap();
    let other = private_connection(&address).await;
    other.request_name("org.slopos.Test.Moved").await.unwrap();
    let unique = owner.unique_name().unwrap().to_string();

    let result = undo_registration(
        || async { Err(zbus::Error::Failure("refused".into())) },
        || owner_connected(&system, &unique),
    )
    .await;
    assert!(matches!(result, Err(AgentError::Bus(_))), "{result:?}");
    drop(owner);
}

#[tokio::test]
async fn a_failed_unregister_is_suppressed_only_once_its_owner_is_gone() {
    let (_bus, address) = private_bus();
    let system = private_connection(&address).await;
    let owner = private_connection(&address).await;
    let unique = owner.unique_name().unwrap().to_string();
    assert!(
        owner_connected(&system, &unique).await.unwrap(),
        "a live connection is reported by its unique name"
    );
    drop(owner);
    timeout(Duration::from_secs(5), async {
        while owner_connected(&system, &unique).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the bus drops the departed connection");

    let result = undo_registration(
        || async { Err(zbus::Error::Failure("refused".into())) },
        || owner_connected(&system, &unique),
    )
    .await;
    assert!(result.is_ok(), "a gone owner took its registration with it");
}

#[tokio::test]
async fn an_inconclusive_check_keeps_the_unregister_error() {
    let result = undo_registration(
        || async { Err(zbus::Error::Failure("refused".into())) },
        || async { Err(zbus::Error::Failure("bus busy".into())) },
    )
    .await;
    assert!(matches!(result, Err(AgentError::Bus(_))), "{result:?}");
}

#[tokio::test]
async fn a_check_that_never_answers_keeps_the_unregister_error_at_its_deadline() {
    // The check's own bound is CALL_TIMEOUT (5 seconds). This outer deadline is
    // longer, so a return inside it shows the bound, not the test, ended the wait.
    let result = timeout(
        Duration::from_secs(15),
        undo_registration(
            || async { Err(zbus::Error::Failure("refused".into())) },
            std::future::pending::<zbus::Result<bool>>,
        ),
    )
    .await
    .expect("the presence check gives up before the outer deadline");
    match result {
        Err(AgentError::Bus(zbus::Error::Failure(message))) => {
            assert_eq!(message, "refused", "the original unregister error is kept");
        }
        other => panic!("expected the unregister error, got {other:?}"),
    }
}

#[tokio::test]
async fn a_successful_unregister_needs_no_check() {
    // The check never answers, so the call would hang if it were consulted.
    let result = undo_registration(
        || async { Ok(()) },
        std::future::pending::<zbus::Result<bool>>,
    )
    .await;
    assert!(result.is_ok());
}

#[test]
fn a_request_from_an_owner_that_went_away_is_refused_at_admission() {
    let (presenter, _receiver) = mpsc::channel::<PromptCommand>(4);
    let agent = NetworkSecretAgent::new(presenter);
    agent.manager_owner().set(":1.10");
    // The owner goes away, as the watch handles it: its manager is cleared
    // and its open requests are drained.
    agent.manager_owner().clear_if(":1.10");
    agent.pending_handle().lock().unwrap().cancel_owner(":1.10");
    // A request that passed the early sender check reaches admission now.
    let refused = agent.admit(&wifi_request(0x1), 7, ":1.10");
    assert!(
        matches!(refused, Err(SecretAgentError::NoSecrets(_))),
        "{refused:?}"
    );
    assert!(
        agent.pending_handle().lock().unwrap().is_empty(),
        "no request stays open for a departed owner"
    );
}

#[test]
fn admission_holds_the_owner_and_closed_checks_under_one_lock() {
    let (presenter, _receiver) = mpsc::channel::<PromptCommand>(4);
    let agent = NetworkSecretAgent::new(presenter);
    agent.manager_owner().set(":1.10");
    assert!(agent.admit(&wifi_request(0x1), 1, ":1.10").is_ok());
    assert!(
        matches!(
            agent.admit(&wifi_request(0x1), 2, ":1.10"),
            Err(SecretAgentError::InternalError(_))
        ),
        "a second request for the same connection is refused"
    );
    // Once closed, no request is admitted, whoever sends it.
    agent.pending_handle().lock().unwrap().close_all();
    assert!(matches!(
        agent.admit(&wifi_request(0x1), 3, ":1.10"),
        Err(SecretAgentError::AgentCanceled(_))
    ));
}

#[tokio::test]
async fn teardown_close_gives_up_on_a_host_that_does_not_drain_its_queue() {
    let (presenter, _receiver) = mpsc::channel::<PromptCommand>(1);
    presenter
        .send(PromptCommand::Close { id: 1 })
        .await
        .unwrap();
    // The queue is full and nobody drains it, as with a host that waits for
    // the shutdown before it reads its queue.
    let started = Instant::now();
    timeout(Duration::from_secs(5), close_bounded(&presenter, 2))
        .await
        .expect("teardown close stalled instead of giving up on its own bound");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "teardown does not wait for the queue indefinitely"
    );
}
