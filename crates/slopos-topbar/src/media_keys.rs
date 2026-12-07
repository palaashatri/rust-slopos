//! One-shot handling of the volume and brightness keys.
//!
//! Openbox runs `slopos-topbar --media-key <action>` for each key. The process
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
    /// No media-key flag: start the top bar.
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
    match action {
        Action::BrightnessUp | Action::BrightnessDown => {
            let client = BrightnessClient::new();
            let snapshot = client.snapshot().map_err(|e| e.to_string())?;
            let device = snapshot
                .devices
                .first()
                .ok_or_else(|| "no backlight device".to_owned())?;
            let delta = brightness_delta(device, action == Action::BrightnessUp);
            let name = device.name.clone();
            runtime()?
                .block_on(client.adjust(&name, delta))
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        Action::VolumeUp | Action::VolumeDown | Action::ToggleMute => {
            runtime()?.block_on(async move {
                let client = AudioClient::connect().await.map_err(|e| e.to_string())?;
                match volume_delta(action) {
                    Some(delta) => client.adjust_default_output_volume(delta).await,
                    None => client.toggle_default_output_mute().await,
                }
                .map(|_| ())
                .map_err(|e| e.to_string())
            })
        }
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
            include_str!("../../../assets/config/openbox/rc.xml"),
            include_str!("../../../assets/config/openbox/rc-classic.xml"),
            include_str!("../../../assets/config/openbox/rc-graphite.xml"),
            include_str!("../../../assets/config/openbox/rc-oled.xml"),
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
                let command = format!("slopos-topbar --media-key {action}</command>");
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

    #[test]
    fn a_lock_in_a_missing_directory_is_an_error_not_a_hang() {
        let path = std::path::Path::new("/nonexistent-slopos-dir/lock");
        assert!(take_lock(path, true).is_err());
    }
}
