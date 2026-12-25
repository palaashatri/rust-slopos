//! Semantic colour roles (Design Bible §5.2: components read roles, never
//! primitives). A theme is a dataset (`themes/*.theme`) parsed into a
//! [`Palette`]; Platinum is the embedded default. This module is portable: it
//! has no X11, GTK or D-Bus types (AGENTS.md toolkit rule 1).
//!
//! Dataset format, one entry per line:
//!
//! ```text
//! # comment
//! name = "Platinum"
//! style = "classic"      # optional: "classic" (default) or "modern"
//! surface = #dddddd      # #rrggbb, opaque
//! scrim = #00000055      # #rrggbbaa
//! ```
//!
//! Every role in [`ROLE_NAMES`] is required exactly once. Unknown roles,
//! duplicates, bad colours and missing roles are errors, so a typo cannot
//! silently fall back to another colour.

use crate::foundation::color::Color;
use crate::style::{ThemeStyle, CLASSIC, MODERN};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

/// Declares [`Palette`] and its role table from one list so the struct, the
/// parser and the required-role check cannot drift apart.
macro_rules! palette_roles {
    ($($field:ident),* $(,)?) => {
        /// The semantic roles controls paint with.
        ///
        /// Original roles: `surface` (window background), `content` (field,
        /// list and menu background), `ink` / `ink_disabled` /
        /// `ink_secondary` (text), `border` and `border_disabled`, `bevel_light` / `bevel_shadow`,
        /// `selection` / `selection_ink` / `selection_inactive`, `focus`,
        /// `menu_highlight` / `menu_highlight_ink`, `danger`, `track` /
        /// `thumb` (scroll bar) and `scrim` (modal dimming).
        ///
        /// Roles for the Modern style: `card`, `popover`, `primary`,
        /// `secondary`, `muted`, `accent` (each with an `_ink` text colour),
        /// `input`, `ring`, `titlebar`, `sidebar`, `success`, `warning` and
        /// the `code_*` highlight colours.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct Palette {
            $(pub $field: Color,)*
        }

        /// Every role a theme dataset must define, in declaration order.
        pub const ROLE_NAMES: &[&str] = &[$(stringify!($field)),*];

        #[derive(Default)]
        struct PaletteBuilder {
            $($field: Option<Color>,)*
        }

        impl PaletteBuilder {
            /// Returns false when the role was already set.
            fn set(&mut self, role: &str, color: Color) -> Option<bool> {
                match role {
                    $(stringify!($field) => {
                        let first = self.$field.is_none();
                        self.$field = Some(color);
                        Some(first)
                    })*
                    _ => None,
                }
            }

            fn missing(&self) -> Vec<&'static str> {
                let mut missing = Vec::new();
                $(if self.$field.is_none() {
                    missing.push(stringify!($field));
                })*
                missing
            }

            fn build(self) -> Option<Palette> {
                Some(Palette {
                    $($field: self.$field?,)*
                })
            }
        }
    };
}

palette_roles!(
    surface,
    content,
    ink,
    ink_disabled,
    ink_secondary,
    border,
    border_disabled,
    bevel_light,
    bevel_shadow,
    selection,
    selection_ink,
    selection_inactive,
    focus,
    menu_highlight,
    menu_highlight_ink,
    danger,
    track,
    thumb,
    scrim,
    card,
    popover,
    primary,
    primary_ink,
    secondary,
    secondary_ink,
    muted,
    muted_ink,
    accent,
    accent_ink,
    input,
    ring,
    titlebar,
    titlebar_ink,
    sidebar,
    sidebar_ink,
    success,
    warning,
    code_keyword,
    code_string,
    code_number,
    code_comment,
);

/// A named palette and the geometry style it is drawn with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    pub palette: Palette,
    pub style: &'static ThemeStyle,
}

/// Why a theme dataset was rejected. Line numbers start at 1.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ThemeError {
    #[error("line {line}: expected `role = #rrggbb`, found `{text}`")]
    Malformed { line: usize, text: String },
    #[error("line {line}: `{value}` is not a colour (use #rrggbb or #rrggbbaa)")]
    BadColour { line: usize, value: String },
    #[error("line {line}: unknown role `{role}`")]
    UnknownRole { line: usize, role: String },
    #[error("line {line}: role `{role}` is defined twice")]
    DuplicateRole { line: usize, role: String },
    #[error("line {line}: the theme name must be a non-empty quoted string")]
    BadName { line: usize },
    #[error("line {line}: unknown style `{value}` (use \"classic\" or \"modern\")")]
    BadStyle { line: usize, value: String },
    #[error("theme has no `name = \"...\"` line")]
    MissingName,
    #[error("theme is missing roles: {}", .0.join(", "))]
    MissingRoles(Vec<&'static str>),
}

fn parse_colour(value: &str) -> Option<Color> {
    let hex = value.strip_prefix('#')?;
    // `from_str_radix` accepts a leading `+`, so require real hex digits.
    if !(hex.len() == 6 || hex.len() == 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |index: usize| u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok();
    Some(Color {
        red: byte(0)?,
        green: byte(1)?,
        blue: byte(2)?,
        alpha: if hex.len() == 8 { byte(3)? } else { 0xff },
    })
}

/// Parses a theme dataset. See the module documentation for the format.
pub fn parse_theme(text: &str) -> Result<Theme, ThemeError> {
    let mut builder = PaletteBuilder::default();
    let mut name: Option<String> = None;
    let mut style: Option<&'static ThemeStyle> = None;
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            return Err(ThemeError::Malformed {
                line,
                text: trimmed.to_string(),
            });
        };
        let key = key.trim();
        // A trailing `# comment` after a colour is allowed; a name may
        // contain `#`, so it is handled before comment stripping.
        if key == "name" {
            let value = value.trim();
            let inner = value
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .filter(|inner| !inner.trim().is_empty() && !inner.contains('"'));
            let Some(inner) = inner else {
                return Err(ThemeError::BadName { line });
            };
            name = Some(inner.to_string());
            continue;
        }
        if key == "style" {
            let value = value.trim();
            // A trailing `# comment` is allowed, as after a colour: the value
            // is the first word and the rest must be empty or a comment.
            let (word, rest) = match value.split_once(char::is_whitespace) {
                Some((word, rest)) => (word, rest.trim()),
                None => (value, ""),
            };
            if !rest.is_empty() && !rest.starts_with('#') {
                return Err(ThemeError::BadStyle {
                    line,
                    value: value.to_string(),
                });
            }
            let named = word
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or(word);
            let chosen = match named {
                "classic" => &CLASSIC,
                "modern" => &MODERN,
                _ => {
                    return Err(ThemeError::BadStyle {
                        line,
                        value: value.to_string(),
                    })
                }
            };
            if style.replace(chosen).is_some() {
                return Err(ThemeError::DuplicateRole {
                    line,
                    role: "style".to_string(),
                });
            }
            continue;
        }
        // The colour is the first word; anything after whitespace is a comment.
        let value = value.trim();
        let (colour_text, rest) = match value.split_once(char::is_whitespace) {
            Some((colour, rest)) => (colour.to_string(), rest.trim()),
            None => (value.to_string(), ""),
        };
        if !rest.is_empty() && !rest.starts_with('#') {
            return Err(ThemeError::BadColour {
                line,
                value: value.to_string(),
            });
        }
        let colour = parse_colour(&colour_text).ok_or_else(|| ThemeError::BadColour {
            line,
            value: colour_text.clone(),
        })?;
        match builder.set(key, colour) {
            None => {
                return Err(ThemeError::UnknownRole {
                    line,
                    role: key.to_string(),
                })
            }
            Some(false) => {
                return Err(ThemeError::DuplicateRole {
                    line,
                    role: key.to_string(),
                })
            }
            Some(true) => {}
        }
    }
    let name = name.ok_or(ThemeError::MissingName)?;
    let missing = builder.missing();
    if !missing.is_empty() {
        return Err(ThemeError::MissingRoles(missing));
    }
    let palette = builder
        .build()
        .expect("a palette with no missing roles builds");
    Ok(Theme {
        name,
        palette,
        style: style.unwrap_or(&CLASSIC),
    })
}

const PLATINUM_DATASET: &str = include_str!("../themes/platinum.theme");
const CLASSIC_LIGHT_DATASET: &str = include_str!("../themes/classic-light.theme");
const CLASSIC_DARK_DATASET: &str = include_str!("../themes/classic-dark.theme");
const CLASSIC_HIGH_CONTRAST_DATASET: &str = include_str!("../themes/classic-high-contrast.theme");
const MODERN_LIGHT_DATASET: &str = include_str!("../themes/modern-light.theme");
const MODERN_DARK_DATASET: &str = include_str!("../themes/modern-dark.theme");
const MODERN_MONOKAI_DATASET: &str = include_str!("../themes/modern-monokai.theme");
const MODERN_HACKER_DATASET: &str = include_str!("../themes/modern-hacker.theme");
const MODERN_HIGH_CONTRAST_DATASET: &str = include_str!("../themes/modern-high-contrast.theme");

/// Every dataset compiled in, in the order `builtin_themes` lists them.
const BUILTIN_DATASETS: &[&str] = &[
    PLATINUM_DATASET,
    CLASSIC_LIGHT_DATASET,
    CLASSIC_DARK_DATASET,
    CLASSIC_HIGH_CONTRAST_DATASET,
    MODERN_LIGHT_DATASET,
    MODERN_DARK_DATASET,
    MODERN_MONOKAI_DATASET,
    MODERN_HACKER_DATASET,
    MODERN_HIGH_CONTRAST_DATASET,
];

fn builtin_list() -> &'static [Theme] {
    static THEMES: OnceLock<Vec<Theme>> = OnceLock::new();
    THEMES.get_or_init(|| {
        BUILTIN_DATASETS
            .iter()
            .map(|text| parse_theme(text).expect("a built-in theme dataset is valid"))
            .collect()
    })
}

/// Look a built-in theme up by its exact name, for example `"Classic Dark"`.
pub fn theme_by_name(name: &str) -> Option<&'static Theme> {
    builtin_list().iter().find(|theme| theme.name == name)
}

/// The embedded Platinum theme, parsed once. The dataset is part of the
/// binary, so a parse failure is a build defect caught by the tests.
pub fn platinum() -> &'static Theme {
    &builtin_list()[0]
}

/// Every theme dataset compiled into the toolkit. The contrast tests walk this
/// list, so a theme registered here is checked automatically.
pub fn builtin_themes() -> Vec<&'static Theme> {
    builtin_list().iter().collect()
}

/// An optional hook for the host: the name of the built-in theme a process
/// starts with, for example `SLOPOS_UI_THEME="Modern Dark"`. Unset, empty or
/// unknown means Platinum. A host that wants a theme change to reach running
/// code calls [`activate`] instead.
pub const THEME_ENV: &str = "SLOPOS_UI_THEME";

/// Marks the selection as not yet read from the environment.
const UNSET: usize = usize::MAX;

/// The index of the active theme in the built-in list. A plain atomic, so a
/// theme change from any thread is seen by the next `palette()` or `style()`
/// call; nothing polls it.
static ACTIVE: AtomicUsize = AtomicUsize::new(UNSET);

fn index_of(name: &str) -> Option<usize> {
    builtin_list().iter().position(|theme| theme.name == name)
}

/// The theme a process starts with, given the value of [`THEME_ENV`].
fn initial_index(env_value: Option<&str>) -> usize {
    env_value.map(str::trim).and_then(index_of).unwrap_or(0)
}

fn active_index() -> usize {
    let current = ACTIVE.load(Ordering::Relaxed);
    if current != UNSET {
        return current;
    }
    let initial = initial_index(std::env::var(THEME_ENV).ok().as_deref());
    // A concurrent `activate` wins over the environment.
    match ACTIVE.compare_exchange(UNSET, initial, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => initial,
        Err(chosen) => chosen,
    }
}

/// The theme the process is using now.
pub fn active_theme() -> &'static Theme {
    &builtin_list()[active_index()]
}

/// Make the built-in theme called `name` the active one. Returns `false`, and
/// changes nothing, for an unknown name. Controls read [`palette`] and
/// [`crate::style::style`] each time they paint, so the next repaint uses it;
/// this does not itself ask any window to repaint.
pub fn activate(name: &str) -> bool {
    match index_of(name) {
        Some(index) => {
            ACTIVE.store(index, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

/// Appearance id to built-in theme name, as `slopos_core::appearance` maps
/// them. The toolkit cannot depend on that crate, so a Control Panels test
/// checks that the two tables agree. Graphite and OLED both select Classic
/// Dark, and the Modern choices select their own themes.
pub const APPEARANCE_THEMES: &[(&str, &str)] = &[
    ("platinum", "Platinum"),
    ("classic", "Classic Light"),
    ("graphite", "Classic Dark"),
    ("oled", "Classic Dark"),
    ("classic-high-contrast", "Classic High Contrast"),
    ("modern-light", "Modern Light"),
    ("modern-dark", "Modern Dark"),
    ("modern-monokai", "Modern Monokai"),
    ("modern-hacker", "Modern Hacker"),
    ("modern-high-contrast", "Modern High Contrast"),
];

/// The theme name for a saved appearance id, compared without case and
/// surrounding space. `None` for an unknown id.
pub fn theme_for_appearance(id: &str) -> Option<&'static str> {
    let id = id.trim();
    APPEARANCE_THEMES
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(id))
        .map(|(_, theme)| *theme)
}

/// The theme a saved appearance file selects. A missing, unreadable or unknown
/// value is Platinum, as it is for the session and for `slopos_core`.
pub fn theme_for_saved(text: Option<&str>) -> &'static str {
    text.and_then(theme_for_appearance).unwrap_or("Platinum")
}

/// The theme to switch to when the appearance file now holds `text`, given
/// the name of the theme in use. `None` when the file selects that theme
/// already, so nothing needs to change.
pub fn pending_appearance_theme(active: &str, text: Option<&str>) -> Option<&'static str> {
    let wanted = theme_for_saved(text);
    (wanted != active).then_some(wanted)
}

/// Apply the appearance file's current contents to the process. Returns `true`
/// when the active theme changed; the caller repaints its windows then.
pub fn reload_appearance(text: Option<&str>) -> bool {
    match pending_appearance_theme(&active_theme().name, text) {
        Some(name) => activate(name),
        None => false,
    }
}

/// The palette for the current process: Platinum unless [`THEME_ENV`] named
/// another theme or [`activate`] chose one.
pub fn palette() -> &'static Palette {
    &active_theme().palette
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rgb(red: u8, green: u8, blue: u8) -> Color {
        Color {
            red,
            green,
            blue,
            alpha: 0xff,
        }
    }

    /// The colours Platinum had when it was a literal, except the disabled ink
    /// and scroll thumb, darkened on 2026-12-15 to meet the contrast bars. Every
    /// control and golden depends on them, so loading must not move one.
    #[test]
    fn platinum_dataset_matches_the_original_literal_palette() {
        let p = palette();
        assert_eq!(p.surface, rgb(0xdd, 0xdd, 0xdd));
        assert_eq!(p.content, rgb(0xff, 0xff, 0xff));
        assert_eq!(p.ink, rgb(0x00, 0x00, 0x00));
        assert_eq!(p.ink_disabled, rgb(0x76, 0x76, 0x76));
        assert_eq!(p.ink_secondary, rgb(0x55, 0x55, 0x55));
        assert_eq!(p.border, rgb(0x00, 0x00, 0x00));
        assert_eq!(p.bevel_light, rgb(0xff, 0xff, 0xff));
        assert_eq!(p.bevel_shadow, rgb(0x88, 0x88, 0x88));
        assert_eq!(p.selection, rgb(0xcc, 0xcc, 0xff));
        assert_eq!(p.selection_ink, rgb(0x00, 0x00, 0x00));
        assert_eq!(p.selection_inactive, rgb(0xdd, 0xdd, 0xdd));
        assert_eq!(p.focus, rgb(0x00, 0x00, 0x00));
        assert_eq!(p.menu_highlight, rgb(0x33, 0x33, 0x99));
        assert_eq!(p.menu_highlight_ink, rgb(0xff, 0xff, 0xff));
        assert_eq!(p.danger, rgb(0xbb, 0x00, 0x00));
        assert_eq!(p.track, rgb(0xee, 0xee, 0xee));
        assert_eq!(p.thumb, rgb(0x77, 0x77, 0xaa));
        assert_eq!(
            p.scrim,
            Color {
                red: 0,
                green: 0,
                blue: 0,
                alpha: 0x55
            }
        );
        assert_eq!(platinum().name, "Platinum");
    }

    fn full_dataset() -> String {
        let mut text = String::from("name = \"Test\"\n");
        for role in ROLE_NAMES {
            text.push_str(&format!("{role} = #102030\n"));
        }
        text
    }

    #[test]
    fn a_complete_dataset_parses_and_comments_are_allowed() {
        let text = format!("# header\n\n{}surface = #aabbcc\n", full_dataset());
        // `surface` is now defined twice: that must be rejected.
        assert!(matches!(
            parse_theme(&text),
            Err(ThemeError::DuplicateRole { .. })
        ));
        let theme = parse_theme(&full_dataset()).unwrap();
        assert_eq!(theme.name, "Test");
        assert_eq!(theme.palette.surface, rgb(0x10, 0x20, 0x30));
    }

    #[test]
    fn trailing_comments_after_a_colour_are_ignored() {
        let text = full_dataset().replacen("surface = #102030", "surface = #aabbcc  # note", 1);
        assert_eq!(
            parse_theme(&text).unwrap().palette.surface,
            rgb(0xaa, 0xbb, 0xcc)
        );
    }

    #[test]
    fn alpha_is_read_from_eight_digit_colours() {
        let text = full_dataset().replacen("scrim = #102030", "scrim = #00000055", 1);
        assert_eq!(parse_theme(&text).unwrap().palette.scrim.alpha, 0x55);
    }

    #[test]
    fn missing_roles_are_listed() {
        let text: String = full_dataset()
            .lines()
            .filter(|line| !line.starts_with("ink = "))
            .map(|line| format!("{line}\n"))
            .collect();
        match parse_theme(&text) {
            Err(ThemeError::MissingRoles(missing)) => assert!(missing.contains(&"ink")),
            other => panic!("expected MissingRoles, got {other:?}"),
        }
    }

    #[test]
    fn unknown_roles_and_bad_colours_are_rejected_with_the_line() {
        let text = format!("{}sparkle = #000000\n", full_dataset());
        assert!(matches!(
            parse_theme(&text),
            Err(ThemeError::UnknownRole { role, .. }) if role == "sparkle"
        ));
        for bad in [
            "#12345",
            "123456",
            "#gggggg",
            "#1234567",
            "#12345é",
            "",
            "#+1+2+3",
            "#102030 garbage",
            "#102030 = #ffffff",
        ] {
            let text = full_dataset().replacen("surface = #102030", &format!("surface = {bad}"), 1);
            assert!(
                matches!(
                    parse_theme(&text),
                    Err(ThemeError::BadColour { line: 2, .. })
                ),
                "{bad:?} must be rejected"
            );
        }
        assert!(matches!(
            parse_theme("surface #102030\n"),
            Err(ThemeError::Malformed { line: 1, .. })
        ));
    }

    #[test]
    fn the_name_is_required_and_must_be_a_quoted_string() {
        let without = full_dataset().replacen("name = \"Test\"\n", "", 1);
        assert_eq!(parse_theme(&without), Err(ThemeError::MissingName));
        for bad in ["name = Test", "name = \"\"", "name = \"  \""] {
            let text = full_dataset().replacen("name = \"Test\"", bad, 1);
            assert!(
                matches!(parse_theme(&text), Err(ThemeError::BadName { line: 1 })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_classic_themes_are_registered_with_distinct_names_and_palettes() {
        let names: Vec<&str> = builtin_themes()
            .iter()
            .map(|theme| theme.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "Platinum",
                "Classic Light",
                "Classic Dark",
                "Classic High Contrast",
                "Modern Light",
                "Modern Dark",
                "Modern Monokai",
                "Modern Hacker",
                "Modern High Contrast"
            ]
        );
        let light = theme_by_name("Classic Light").unwrap().palette;
        let dark = theme_by_name("Classic Dark").unwrap().palette;
        let contrast = theme_by_name("Classic High Contrast").unwrap().palette;
        assert_ne!(light, dark);
        assert_ne!(dark, contrast);
        assert_ne!(light, platinum().palette);
        assert!(theme_by_name("Nonexistent").is_none());
        // Dark themes have a lighter ink than surface.
        assert!(dark.ink.red > dark.surface.red);
        assert!(contrast.ink.red > contrast.surface.red);
        assert!(light.ink.red < light.surface.red);
    }

    #[test]
    fn the_starting_theme_comes_from_the_environment_value_or_defaults_to_platinum() {
        assert_eq!(initial_index(None), 0);
        assert_eq!(initial_index(Some("")), 0);
        assert_eq!(initial_index(Some("Nonexistent")), 0);
        assert_eq!(initial_index(Some("platinum")), 0, "names are exact");
        let dark = builtin_themes()
            .iter()
            .position(|theme| theme.name == "Modern Dark")
            .unwrap();
        assert_eq!(initial_index(Some("Modern Dark")), dark);
        assert_eq!(initial_index(Some("  Modern Dark \n")), dark);
    }

    #[test]
    fn every_appearance_id_selects_a_builtin_theme() {
        for (id, theme) in APPEARANCE_THEMES {
            assert!(theme_by_name(theme).is_some(), "{id} -> {theme}");
            assert_eq!(theme_for_appearance(id), Some(*theme), "{id}");
        }
        assert_eq!(theme_for_appearance(" Graphite\n"), Some("Classic Dark"));
        assert_eq!(theme_for_appearance("oled"), Some("Classic Dark"));
        assert_eq!(theme_for_appearance("modern-dark"), Some("Modern Dark"));
        assert_eq!(theme_for_appearance("custom"), None);
        assert_eq!(theme_for_appearance(""), None);
    }

    #[test]
    fn a_missing_or_unknown_saved_appearance_is_platinum() {
        assert_eq!(theme_for_saved(None), "Platinum");
        assert_eq!(theme_for_saved(Some("../../etc\n")), "Platinum");
        assert_eq!(theme_for_saved(Some("modern-hacker\n")), "Modern Hacker");
    }

    #[test]
    fn a_saved_change_names_the_theme_to_switch_to_only_when_it_differs() {
        assert_eq!(
            pending_appearance_theme("Platinum", Some("graphite\n")),
            Some("Classic Dark")
        );
        assert_eq!(pending_appearance_theme("Classic Dark", Some("oled")), None);
        assert_eq!(
            pending_appearance_theme("Modern Dark", None),
            Some("Platinum")
        );
        assert_eq!(pending_appearance_theme("Platinum", Some("garbage")), None);
    }

    #[test]
    fn activating_an_unknown_theme_changes_nothing_and_a_known_one_is_reported() {
        let before = active_theme().name.clone();
        assert!(!activate("Nonexistent"));
        assert_eq!(active_theme().name, before);
        // Platinum is the default, so this does not disturb other tests that
        // read the process-wide palette.
        assert!(activate("Platinum"));
        assert_eq!(active_theme().name, "Platinum");
        assert_eq!(palette(), &platinum().palette);
    }

    #[test]
    fn a_theme_declares_its_style_and_defaults_to_classic() {
        for name in [
            "Platinum",
            "Classic Light",
            "Classic Dark",
            "Classic High Contrast",
        ] {
            assert_eq!(theme_by_name(name).unwrap().style, &CLASSIC, "{name}");
        }
        for name in [
            "Modern Light",
            "Modern Dark",
            "Modern Monokai",
            "Modern Hacker",
            "Modern High Contrast",
        ] {
            assert_eq!(theme_by_name(name).unwrap().style, &MODERN, "{name}");
        }
        let with = |line: &str| format!("{}{line}\n", full_dataset());
        assert_eq!(
            parse_theme(&with("style = \"modern\"")).unwrap().style,
            &MODERN
        );
        assert_eq!(
            parse_theme(&with("style = classic")).unwrap().style,
            &CLASSIC
        );
        assert!(matches!(
            parse_theme(&with("style = \"glass\"")),
            Err(ThemeError::BadStyle { .. })
        ));
        // The documented trailing comment is accepted; other trailing text is not.
        assert_eq!(
            parse_theme(&with("style = \"modern\"   # rounded corners"))
                .unwrap()
                .style,
            &MODERN
        );
        assert!(matches!(
            parse_theme(&with("style = modern garbage")),
            Err(ThemeError::BadStyle { .. })
        ));
        assert!(matches!(
            parse_theme(&with("style = modern = classic")),
            Err(ThemeError::BadStyle { .. })
        ));
        let twice = format!("{}style = modern\nstyle = classic\n", full_dataset());
        assert!(matches!(
            parse_theme(&twice),
            Err(ThemeError::DuplicateRole { role, .. }) if role == "style"
        ));
    }

    #[test]
    fn the_modern_themes_are_distinct_and_use_their_declared_character() {
        let all: Vec<Palette> = [
            "Modern Light",
            "Modern Dark",
            "Modern Monokai",
            "Modern Hacker",
            "Modern High Contrast",
        ]
        .iter()
        .map(|name| theme_by_name(name).unwrap().palette)
        .collect();
        for (index, palette) in all.iter().enumerate() {
            for other in &all[index + 1..] {
                assert_ne!(palette, other);
            }
        }
        // Light is light, the rest are dark.
        assert!(all[0].surface.red > 0xe0);
        assert!(all[1..].iter().all(|palette| palette.surface.red < 0x40));
        // Monokai is the conventional #272822 on #f8f8f2.
        assert_eq!(all[2].surface, rgb(0x27, 0x28, 0x22));
        assert_eq!(all[2].ink, rgb(0xf8, 0xf8, 0xf2));
        // Hacker's ink is green: green dominates red and blue.
        assert!(all[3].ink.green > all[3].ink.red && all[3].ink.green > all[3].ink.blue);
    }

    #[test]
    fn classic_light_uses_the_extracted_kit_colours_it_claims_to() {
        let p = theme_by_name("Classic Light").unwrap().palette;
        assert_eq!(p.surface, rgb(0xef, 0xef, 0xef));
        assert_eq!(p.ink_disabled, rgb(0x86, 0x86, 0x86));
        assert_eq!(p.selection, rgb(0xda, 0xda, 0xff));
        assert_eq!(p.track, rgb(0xdd, 0xdd, 0xdd));
        assert_eq!(p.thumb, rgb(0x54, 0x54, 0x87));
        // Menu highlight is black on white (owner decision, 2026-12-09).
        assert_eq!(p.menu_highlight, rgb(0, 0, 0));
        assert_eq!(p.menu_highlight_ink, rgb(0xff, 0xff, 0xff));
    }

    /// Every theme paints its colour roles to the exact premultiplied pixels
    /// at both scales. Control-level goldens under each theme need the active
    /// theme to be switchable (#162); until then this pins dataset to pixel.
    #[test]
    fn each_theme_paints_its_roles_to_exact_pixels_at_1x_and_2x() {
        use crate::foundation::geometry::{Rect, Scale};
        use crate::render::RasterSurface;
        for theme in builtin_themes() {
            for factor in [1, 2] {
                let surface =
                    RasterSurface::new(8, 4, Scale::new(factor).unwrap()).expect("surface");
                let roles = [
                    theme.palette.surface,
                    theme.palette.content,
                    theme.palette.selection,
                    theme.palette.menu_highlight,
                ];
                for (index, color) in roles.iter().enumerate() {
                    let rect = Rect {
                        x: index as i32 * 2,
                        y: 0,
                        width: 2,
                        height: 4,
                    };
                    surface.fill_rect(rect, *color).unwrap();
                }
                for (index, color) in roles.iter().enumerate() {
                    let expected = 0xff00_0000
                        | u32::from(color.red) << 16
                        | u32::from(color.green) << 8
                        | u32::from(color.blue);
                    // The middle of each swatch, in device pixels.
                    let device_x = (index as u32 * 2 + 1) * factor;
                    assert_eq!(
                        surface.pixel(device_x, factor),
                        Some(expected),
                        "{} role {index} at {factor}x",
                        theme.name
                    );
                }
            }
        }
    }

    #[test]
    fn every_role_in_the_table_is_defined_by_platinum() {
        // `build` only succeeds when every role is present, so this also
        // guards a role added to the macro but not to the dataset.
        assert_eq!(ROLE_NAMES.len(), 41);
        assert!(parse_theme(PLATINUM_DATASET).is_ok());
    }
}
