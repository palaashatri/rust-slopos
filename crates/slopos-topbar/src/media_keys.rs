//! One-shot handling of the volume and brightness keys.
//!
//! Openbox runs `slopos-topbar --media-key <action>` for each key. The process
//! changes the level through the same `slopos-services` providers the bar uses,
//! then exits. It draws nothing: the running bar sees the change through its
//! own sound-server and backlight watches and shows the OSD, so the overlay
//! always reports the level the providers read back. Nothing here polls or
//! keeps a timer. Argument parsing and step sizes are plain logic, tested
//! without X or a sound server.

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

/// Run one key action. The error text is what the process prints before it
/// exits non-zero.
pub fn run(action: Action) -> Result<(), String> {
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
                match action {
                    Action::VolumeUp => client.adjust_default_output_volume(VOLUME_STEP).await,
                    Action::VolumeDown => client.adjust_default_output_volume(-VOLUME_STEP).await,
                    _ => client.toggle_default_output_mute().await,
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
}
