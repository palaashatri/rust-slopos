//! The user's reduced-motion choice, shared by every SLOPOS surface.
//!
//! Stored as the file `reduce-motion` in the SLOPOS config directory holding
//! `1`, `true`, `yes` or `on` (any case). A missing or unreadable file, or any
//! other content, means full motion. Surfaces map the result onto
//! `slopos_ui::animation::MotionPreference`; this module has no UI dependency.

use std::path::Path;

/// Whether the saved preference in `config` asks for reduced motion.
pub fn reduced(config: &Path) -> bool {
    std::fs::read_to_string(config.join("reduce-motion"))
        .map(|text| parse(&text))
        .unwrap_or(false)
}

fn parse(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `$XDG_CONFIG_HOME/slopos-i` (when absolute), else `$HOME/.config/slopos-i`.
/// Only the config inputs are needed, so a missing `HOME` with a valid
/// `XDG_CONFIG_HOME` still resolves.
fn config_dir(
    xdg_config_home: Option<std::path::PathBuf>,
    home: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    let config = xdg_config_home
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| home.join(".config")))?;
    Some(config.join("slopos-i"))
}

/// Same as [`reduced`] for the current user's config directory.
pub fn reduced_for_user() -> bool {
    config_dir(
        std::env::var_os("XDG_CONFIG_HOME").map(Into::into),
        std::env::var_os("HOME").map(Into::into),
    )
    .map(|dir| reduced(&dir))
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_yes_reduces_motion() {
        for on in ["1", "true\n", " YES ", "On"] {
            assert!(parse(on), "{on:?}");
        }
        for off in ["", "0", "false", "off", "reduce", "2"] {
            assert!(!parse(off), "{off:?}");
        }
    }

    #[test]
    fn the_config_dir_needs_only_config_inputs() {
        use std::path::PathBuf;
        let abs = Some(PathBuf::from("/xdg"));
        assert_eq!(
            config_dir(abs.clone(), None),
            Some(PathBuf::from("/xdg/slopos-i"))
        );
        assert_eq!(
            config_dir(Some("rel".into()), Some("/home/a".into())),
            Some(PathBuf::from("/home/a/.config/slopos-i"))
        );
        assert_eq!(config_dir(None, None), None);
    }

    #[test]
    fn a_missing_file_means_full_motion_and_a_saved_one_is_read() {
        let dir = std::env::temp_dir().join(format!("slopos-motion-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!reduced(&dir));
        std::fs::write(dir.join("reduce-motion"), "1\n").unwrap();
        assert!(reduced(&dir));
        assert!(!reduced(&dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
