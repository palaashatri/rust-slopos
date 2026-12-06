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

/// Same as [`reduced`] for the current user's config directory.
pub fn reduced_for_user() -> bool {
    crate::wallpaper::config_dir()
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
