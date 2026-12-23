//! One-shot handling of the volume and brightness keys.
//!
//! Openbox runs `slopos-shell --media-key <action>` for each key. The process
//! changes the level through the same `slopos-services` providers the bar uses,
//! then exits. It draws nothing: the running bar sees the change through its
//! own sound-server and backlight watches and shows the OSD, so the overlay
//! always reports the level the providers read back. Nothing here polls or
//! keeps a timer. Argument parsing and step sizes are plain logic, tested
//! without X or a sound server.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use slopos_services::audio::AudioClient;
use slopos_services::brightness::{BrightnessClient, BrightnessDevice};

/// Volume moves by this many percent per key press.
pub const VOLUME_STEP: i16 = 5;
/// Brightness moves by this share of the device's range per key press.
pub const BRIGHTNESS_STEP_PERCENT: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    VolumeUp,
    VolumeDown,
    ToggleMute,
    BrightnessUp,
    BrightnessDown,
}

impl Action {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "volume-up" => Self::VolumeUp,
            "volume-down" => Self::VolumeDown,
            "mute" => Self::ToggleMute,
            "brightness-up" => Self::BrightnessUp,
            "brightness-down" => Self::BrightnessDown,
            _ => return None,
        })
    }
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// No media-key flag: start the shell.
    None,
    Run(Action),
    /// A media-key flag with a missing or unknown action.
    Invalid(String),
}

pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Request {
    let mut args = args.into_iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--media-key" {
            return match args.next() {
                Some(name) => match Action::parse(&name) {
                    Some(action) => Request::Run(action),
                    None => Request::Invalid(format!("unknown media key action \"{name}\"")),
                },
                None => Request::Invalid("--media-key needs an action".to_owned()),
            };
        }
    }
    Request::None
}

/// The signed change to the brightness value for one press, at least 1 so a
/// device with a tiny range still moves.
pub fn brightness_delta(device: &BrightnessDevice, up: bool) -> i32 {
    let range = device.maximum.saturating_sub(device.minimum);
    let step = (range * BRIGHTNESS_STEP_PERCENT / 100).max(1) as i32;
    if up {
        step
    } else {
        -step
    }
}

/// The signed volume change for an action, or `None` for the others.
pub fn volume_delta(action: Action) -> Option<i16> {
    match action {
        Action::VolumeUp => Some(VOLUME_STEP),
        Action::VolumeDown => Some(-VOLUME_STEP),
        _ => None,
    }
}

/// An exclusive lock held for one whole key action. A held key repeats, and
/// each repeat is its own process that reads the level and then writes the
/// next one; without this two overlapping presses read the same level and one
/// step is lost. The kernel releases it when the file closes, so a crashed
/// helper never leaves it held, and waiting for it blocks instead of polling.
pub struct KeyLock(#[allow(dead_code)] File);

fn lock_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("slopos-media-key.lock"),
        // SAFETY: getuid has no preconditions.
        _ => PathBuf::from(format!("/tmp/slopos-media-key-{}.lock", unsafe {
            libc::getuid()
        })),
    }
}

/// Take the lock at `path`. With `wait` false, `Ok(None)` means another
/// helper holds it.
pub fn take_lock(path: &std::path::Path, wait: bool) -> std::io::Result<Option<KeyLock>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)?;
    let flags = if wait {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    loop {
        // SAFETY: the descriptor is valid for the life of `file`.
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return Ok(Some(KeyLock(file)));
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => return Ok(None),
            _ => return Err(error),
        }
    }
}

/// Run one key action. The error text is what the process prints before it
/// exits non-zero.
pub fn run(action: Action) -> Result<(), String> {
    // Without a lock (no writable runtime directory) the key still works; it
    // can only lose a step when presses overlap.
    let _lock = take_lock(&lock_path(), true)
        .map_err(|e| log::warn!("media key lock unavailable: {e}"))
        .ok()
        .flatten();
    run_locked(action)
}

fn run_locked(action: Action) -> Result<(), String> {
    runtime()?.block_on(perform(&System, action))
}

/// The providers one key action talks to. The real ones are [`System`]; the
/// tests use a fake that fails on demand, so every provider error path is
/// checked without a sound server or a backlight.
trait Providers {
    /// The backlight devices, or why they cannot be read.
    fn backlight_devices(&self) -> Result<Vec<BrightnessDevice>, String>;
    async fn adjust_backlight(&self, device: &str, delta: i32) -> Result<(), String>;
    async fn adjust_volume(&self, delta: i16) -> Result<(), String>;
    async fn toggle_mute(&self) -> Result<(), String>;
}

/// The real sound server and backlight, through the `slopos-services` clients.
struct System;

impl Providers for System {
    fn backlight_devices(&self) -> Result<Vec<BrightnessDevice>, String> {
        BrightnessClient::new()
            .snapshot()
            .map(|snapshot| snapshot.devices)
            .map_err(|e| e.to_string())
    }

    async fn adjust_backlight(&self, device: &str, delta: i32) -> Result<(), String> {
        BrightnessClient::new()
            .adjust(device, delta)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn adjust_volume(&self, delta: i16) -> Result<(), String> {
        let client = AudioClient::connect().await.map_err(|e| e.to_string())?;
        client
            .adjust_default_output_volume(delta)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn toggle_mute(&self) -> Result<(), String> {
        let client = AudioClient::connect().await.map_err(|e| e.to_string())?;
        client
            .toggle_default_output_mute()
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Carry out `action` on `providers`. The first provider error is returned as
/// its text, which `run`'s caller prints; nothing is retried or hidden.
async fn perform(providers: &impl Providers, action: Action) -> Result<(), String> {
    match action {
        Action::BrightnessUp | Action::BrightnessDown => {
            let devices = providers.backlight_devices()?;
            let device = devices
                .first()
                .ok_or_else(|| "no backlight device".to_owned())?;
            let delta = brightness_delta(device, action == Action::BrightnessUp);
            providers.adjust_backlight(&device.name, delta).await
        }
        Action::VolumeUp | Action::VolumeDown | Action::ToggleMute => match volume_delta(action) {
            Some(delta) => providers.adjust_volume(delta).await,
            None => providers.toggle_mute().await,
        },
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn device(minimum: u32, maximum: u32) -> BrightnessDevice {
        BrightnessDevice {
            name: "intel_backlight".into(),
            current: minimum,
            minimum,
            maximum,
        }
    }

    #[test]
    fn no_flag_starts_the_bar() {
        assert_eq!(parse_args(args(&["slopos-topbar"])), Request::None);
    }

    #[test]
    fn every_action_name_parses() {
        for (name, action) in [
            ("volume-up", Action::VolumeUp),
            ("volume-down", Action::VolumeDown),
            ("mute", Action::ToggleMute),
            ("brightness-up", Action::BrightnessUp),
            ("brightness-down", Action::BrightnessDown),
        ] {
            assert_eq!(
                parse_args(args(&["slopos-topbar", "--media-key", name])),
                Request::Run(action)
            );
        }
    }

    #[test]
    fn a_missing_or_unknown_action_is_reported_not_ignored() {
        assert!(matches!(
            parse_args(args(&["slopos-topbar", "--media-key"])),
            Request::Invalid(_)
        ));
        assert!(matches!(
            parse_args(args(&["slopos-topbar", "--media-key", "louder"])),
            Request::Invalid(_)
        ));
    }

    #[test]
    fn brightness_steps_are_a_share_of_the_range_and_never_zero() {
        assert_eq!(brightness_delta(&device(0, 1000), true), 50);
        assert_eq!(brightness_delta(&device(0, 1000), false), -50);
        assert_eq!(brightness_delta(&device(10, 110), true), 5);
        assert_eq!(brightness_delta(&device(0, 7), true), 1);
        assert_eq!(brightness_delta(&device(0, 0), false), -1);
    }

    #[test]
    fn every_openbox_profile_binds_the_media_keys_to_actions_that_parse() {
        let profiles = [
            include_str!("../../../../assets/config/openbox/rc.xml"),
            include_str!("../../../../assets/config/openbox/rc-classic.xml"),
            include_str!("../../../../assets/config/openbox/rc-graphite.xml"),
            include_str!("../../../../assets/config/openbox/rc-oled.xml"),
        ];
        let keys = [
            ("XF86AudioRaiseVolume", "volume-up"),
            ("XF86AudioLowerVolume", "volume-down"),
            ("XF86AudioMute", "mute"),
            ("XF86MonBrightnessUp", "brightness-up"),
            ("XF86MonBrightnessDown", "brightness-down"),
        ];
        for rc in profiles {
            for (key, action) in keys {
                let command = format!("slopos-shell --media-key {action}</command>");
                let line = rc
                    .lines()
                    .find(|line| line.contains(&format!("key=\"{key}\"")))
                    .unwrap_or_else(|| panic!("{key} is not bound"));
                assert!(line.contains(&command), "{key} runs the wrong command");
                assert!(Action::parse(action).is_some());
            }
        }
    }

    #[test]
    fn volume_keys_step_in_opposite_directions_and_mute_has_no_step() {
        assert_eq!(volume_delta(Action::VolumeUp), Some(VOLUME_STEP));
        assert_eq!(volume_delta(Action::VolumeDown), Some(-VOLUME_STEP));
        assert_eq!(volume_delta(Action::ToggleMute), None);
        assert_eq!(volume_delta(Action::BrightnessUp), None);
    }

    #[test]
    fn a_second_helper_cannot_take_the_lock_until_the_first_finishes() {
        let dir = std::env::temp_dir().join(format!("slopos-keylock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lock");
        let first = take_lock(&path, false)
            .unwrap()
            .expect("free lock is taken");
        assert!(
            take_lock(&path, false).unwrap().is_none(),
            "held lock is refused"
        );
        drop(first);
        assert!(
            take_lock(&path, false).unwrap().is_some(),
            "released lock is free"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A fake provider set that records the calls it gets and fails on demand.
    #[derive(Default)]
    struct Fake {
        devices: Option<Result<Vec<BrightnessDevice>, String>>,
        backlight_error: Option<String>,
        audio_error: Option<String>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl Fake {
        fn note(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Providers for Fake {
        fn backlight_devices(&self) -> Result<Vec<BrightnessDevice>, String> {
            self.note("devices".into());
            self.devices.clone().unwrap_or_else(|| Ok(Vec::new()))
        }
        async fn adjust_backlight(&self, device: &str, delta: i32) -> Result<(), String> {
            self.note(format!("backlight {device} {delta}"));
            self.backlight_error.clone().map_or(Ok(()), Err)
        }
        async fn adjust_volume(&self, delta: i16) -> Result<(), String> {
            self.note(format!("volume {delta}"));
            self.audio_error.clone().map_or(Ok(()), Err)
        }
        async fn toggle_mute(&self) -> Result<(), String> {
            self.note("mute".into());
            self.audio_error.clone().map_or(Ok(()), Err)
        }
    }

    fn perform_on(fake: &Fake, action: Action) -> Result<(), String> {
        runtime().unwrap().block_on(perform(fake, action))
    }

    #[test]
    fn a_backlight_that_cannot_be_read_reports_why_and_changes_nothing() {
        let fake = Fake {
            devices: Some(Err("the backlight service is not running".into())),
            ..Fake::default()
        };
        assert_eq!(
            perform_on(&fake, Action::BrightnessUp),
            Err("the backlight service is not running".to_owned())
        );
        assert_eq!(fake.calls(), ["devices"]);
    }

    #[test]
    fn no_backlight_device_is_reported_and_nothing_is_adjusted() {
        let fake = Fake::default();
        assert_eq!(
            perform_on(&fake, Action::BrightnessDown),
            Err("no backlight device".to_owned())
        );
        assert_eq!(fake.calls(), ["devices"]);
    }

    #[test]
    fn brightness_steps_the_first_device_by_its_share_of_the_range() {
        let fake = Fake {
            devices: Some(Ok(vec![device(0, 1000), {
                let mut other = device(0, 100);
                other.name = "second".into();
                other
            }])),
            ..Fake::default()
        };
        assert_eq!(perform_on(&fake, Action::BrightnessUp), Ok(()));
        assert_eq!(perform_on(&fake, Action::BrightnessDown), Ok(()));
        assert_eq!(
            fake.calls(),
            [
                "devices",
                "backlight intel_backlight 50",
                "devices",
                "backlight intel_backlight -50"
            ]
        );
    }

    #[test]
    fn a_failed_backlight_write_is_reported_as_the_providers_text() {
        let fake = Fake {
            devices: Some(Ok(vec![device(0, 1000)])),
            backlight_error: Some("permission denied".into()),
            ..Fake::default()
        };
        assert_eq!(
            perform_on(&fake, Action::BrightnessUp),
            Err("permission denied".to_owned())
        );
    }

    #[test]
    fn volume_keys_step_the_default_output_and_mute_toggles_it() {
        let fake = Fake::default();
        assert_eq!(perform_on(&fake, Action::VolumeUp), Ok(()));
        assert_eq!(perform_on(&fake, Action::VolumeDown), Ok(()));
        assert_eq!(perform_on(&fake, Action::ToggleMute), Ok(()));
        assert_eq!(fake.calls(), ["volume 5", "volume -5", "mute"]);
    }

    #[test]
    fn a_sound_server_error_is_reported_for_every_audio_key() {
        for action in [Action::VolumeUp, Action::VolumeDown, Action::ToggleMute] {
            let fake = Fake {
                audio_error: Some("no PulseAudio server".into()),
                ..Fake::default()
            };
            assert_eq!(
                perform_on(&fake, action),
                Err("no PulseAudio server".to_owned()),
                "{action:?}"
            );
            // An audio key never touches the backlight.
            assert!(!fake
                .calls()
                .iter()
                .any(|call| call.starts_with("backlight")));
        }
    }

    #[test]
    fn a_lock_in_a_missing_directory_is_an_error_not_a_hang() {
        let path = std::path::Path::new("/nonexistent-slopos-dir/lock");
        assert!(take_lock(path, true).is_err());
    }
}
