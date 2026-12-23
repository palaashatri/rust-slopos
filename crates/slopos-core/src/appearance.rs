//! The appearance table: every choice the Appearance panel offers, the
//! toolkit theme it selects and the Openbox, GTK and root-colour set it uses.
//!
//! One table serves the session, the Control Panels picker and `launch`, so
//! they cannot disagree. `scripts/slopos-appearance` accepts the same ids, and
//! a repository test keeps the two lists equal.
//!
//! A new choice is saved to `$XDG_CONFIG_HOME/slopos-i/appearance`. Programs
//! started afterwards through [`crate::process::spawn_detached`] get the
//! matching toolkit theme in [`THEME_ENV`]; a program that is already running
//! keeps the theme it started with until it is restarted.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// The environment variable the toolkit reads at start-up to choose its theme.
/// Equal to `slopos_ui::theme::THEME_ENV`, which a test in the Control Panels
/// checks, because this crate does not depend on the toolkit.
pub const THEME_ENV: &str = "SLOPOS_UI_THEME";

/// One choice in the Appearance panel.
#[derive(Debug, PartialEq, Eq)]
pub struct Appearance {
    /// What `slopos-appearance` accepts and the appearance file holds.
    pub id: &'static str,
    /// What the panel shows.
    pub label: &'static str,
    /// The toolkit theme this choice selects, by exact name.
    pub theme: &'static str,
    /// The id whose Openbox configuration, GTK theme and root colour apply.
    /// They are for window borders and third-party GTK programs, which have
    /// fewer variants than the toolkit; each choice uses the closest one.
    pub base: &'static str,
}

/// Every choice, in the order the panel lists them. Graphite and OLED both
/// select Classic Dark and differ only in their window and root colours (OLED
/// is pure black). The three Classic and five Modern toolkit themes are all
/// reachable.
pub const APPEARANCES: &[Appearance] = &[
    Appearance {
        id: "day",
        label: "Day",
        theme: "Day",
        base: "platinum",
    },
    Appearance {
        id: "night",
        label: "Night",
        theme: "Night",
        base: "graphite",
    },
    Appearance {
        id: "platinum",
        label: "Platinum",
        theme: "Platinum",
        base: "platinum",
    },
    Appearance {
        id: "classic",
        label: "Classic Light",
        theme: "Classic Light",
        base: "classic",
    },
    Appearance {
        id: "graphite",
        label: "Classic Dark (Graphite)",
        theme: "Classic Dark",
        base: "graphite",
    },
    Appearance {
        id: "oled",
        label: "Classic Dark (OLED black)",
        theme: "Classic Dark",
        base: "oled",
    },
    Appearance {
        id: "classic-high-contrast",
        label: "High Contrast",
        theme: "Classic High Contrast",
        base: "oled",
    },
    Appearance {
        id: "modern-light",
        label: "Modern Light",
        theme: "Modern Light",
        base: "platinum",
    },
    Appearance {
        id: "modern-dark",
        label: "Modern Dark",
        theme: "Modern Dark",
        base: "graphite",
    },
    Appearance {
        id: "modern-monokai",
        label: "Modern Monokai",
        theme: "Modern Monokai",
        base: "graphite",
    },
    Appearance {
        id: "modern-hacker",
        label: "Modern Hacker",
        theme: "Modern Hacker",
        base: "oled",
    },
    Appearance {
        id: "modern-high-contrast",
        label: "Modern High Contrast",
        theme: "Modern High Contrast",
        base: "oled",
    },
];

/// The appearance of a session where nothing is saved.
pub const DEFAULT_ID: &str = "day";

/// The ids a person is offered. The others stay in [`APPEARANCES`] so that a
/// choice saved before Day and Night existed keeps working.
pub const OFFERED_IDS: [&str; 3] = ["day", "night", "classic-high-contrast"];

/// The appearance used when nothing is saved.
pub fn default_appearance() -> &'static Appearance {
    find(DEFAULT_ID).unwrap_or(&APPEARANCES[0])
}

/// What an appearance picker lists: the offered choices and, when it is not
/// one of them, the choice in use, so the list always shows the current state.
pub fn offered(current: Option<&str>) -> Vec<&'static Appearance> {
    let mut list: Vec<_> = OFFERED_IDS.iter().filter_map(|id| find(id)).collect();
    if let Some(current) = current.and_then(find) {
        if !list.iter().any(|choice| choice.id == current.id) {
            list.push(current);
        }
    }
    list
}

/// The choice with this id, compared case-insensitively and ignoring
/// surrounding space. `None` for an unknown id.
pub fn find(id: &str) -> Option<&'static Appearance> {
    let id = id.trim();
    APPEARANCES
        .iter()
        .find(|appearance| appearance.id.eq_ignore_ascii_case(id))
}

/// `$XDG_CONFIG_HOME` when it is absolute, otherwise `$HOME/.config`.
pub fn config_home() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
}

/// The choice saved under `config_home`, if the file exists and names a known
/// id. A missing, unreadable or unknown value is `None`.
pub fn saved_in(config_home: &Path) -> Option<&'static Appearance> {
    fs::read_to_string(config_home.join("slopos-i/appearance"))
        .ok()
        .and_then(|text| find(&text))
}

/// The saved choice for the current user.
pub fn saved() -> Option<&'static Appearance> {
    config_home().and_then(|home| saved_in(&home))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_labels_and_themes_are_unique_and_bases_are_known() {
        let mut ids: Vec<&str> = APPEARANCES.iter().map(|a| a.id).collect();
        let mut labels: Vec<&str> = APPEARANCES.iter().map(|a| a.label).collect();
        ids.sort_unstable();
        labels.sort_unstable();
        ids.dedup();
        labels.dedup();
        assert_eq!(ids.len(), APPEARANCES.len());
        assert_eq!(labels.len(), APPEARANCES.len());
        let bases = ["platinum", "classic", "graphite", "oled"];
        for appearance in APPEARANCES {
            assert!(bases.contains(&appearance.base), "{}", appearance.id);
            // The four bases are themselves choices, mapped to themselves.
            if bases.contains(&appearance.id) {
                assert_eq!(appearance.base, appearance.id);
            }
            assert!(!appearance.theme.is_empty());
        }
    }

    #[test]
    fn pickers_offer_three_choices_and_an_older_saved_one_stays_visible() {
        let ids = |current| offered(current).iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(ids(None), ["day", "night", "classic-high-contrast"]);
        assert_eq!(ids(Some("night")), ids(None), "listed once");
        assert_eq!(ids(Some("oled")).last(), Some(&"oled"));
        assert_eq!(ids(Some("nonsense")), ids(None));
        assert_eq!(default_appearance().id, DEFAULT_ID);
    }

    #[test]
    fn lookup_ignores_case_and_space_and_rejects_unknown_ids() {
        assert_eq!(find(" Modern-Dark\n").unwrap().theme, "Modern Dark");
        assert_eq!(find("oled").unwrap().base, "oled");
        assert!(find("").is_none());
        assert!(find("custom").is_none());
        assert!(find("../../etc").is_none());
    }

    #[test]
    fn the_saved_choice_is_read_and_validated() {
        let dir = env::temp_dir().join(format!("slopos-appearance-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(saved_in(&dir).is_none());
        fs::create_dir_all(dir.join("slopos-i")).unwrap();
        let file = dir.join("slopos-i/appearance");
        fs::write(&file, "modern-hacker\n").unwrap();
        assert_eq!(saved_in(&dir).unwrap().theme, "Modern Hacker");
        fs::write(&file, "../../etc").unwrap();
        assert!(saved_in(&dir).is_none());
        fs::write(&file, "custom\n").unwrap();
        assert!(saved_in(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
