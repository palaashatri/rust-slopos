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
//! surface = #dddddd      # #rrggbb, opaque
//! scrim = #00000055      # #rrggbbaa
//! ```
//!
//! Every role in [`ROLE_NAMES`] is required exactly once. Unknown roles,
//! duplicates, bad colours and missing roles are errors, so a typo cannot
//! silently fall back to another colour.

use crate::foundation::color::Color;
use std::sync::OnceLock;

/// Declares [`Palette`] and its role table from one list so the struct, the
/// parser and the required-role check cannot drift apart.
macro_rules! palette_roles {
    ($($field:ident),* $(,)?) => {
        /// The semantic roles controls paint with.
        ///
        /// Original roles: `surface` (window background), `content` (field,
        /// list and menu background), `ink` / `ink_disabled` /
        /// `ink_secondary` (text), `border`, `bevel_light` / `bevel_shadow`,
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

/// A named palette loaded from a dataset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    pub name: String,
    pub palette: Palette,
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
    Ok(Theme { name, palette })
}

const PLATINUM_DATASET: &str = include_str!("../themes/platinum.theme");

/// The embedded Platinum theme, parsed once. The dataset is part of the
/// binary, so a parse failure is a build defect caught by the tests.
pub fn platinum() -> &'static Theme {
    static PLATINUM: OnceLock<Theme> = OnceLock::new();
    PLATINUM.get_or_init(|| {
        parse_theme(PLATINUM_DATASET).expect("themes/platinum.theme is a valid theme dataset")
    })
}

/// Every theme dataset compiled into the toolkit. The contrast tests walk this
/// list, so a theme registered here is checked automatically.
pub fn builtin_themes() -> Vec<&'static Theme> {
    vec![platinum()]
}

/// The palette for the current process. Only Platinum exists until the
/// appearance setting lands.
pub fn palette() -> &'static Palette {
    &platinum().palette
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

    /// The colours Platinum had when it was a literal. Every control and
    /// golden depends on them, so loading from the dataset must not move one.
    #[test]
    fn platinum_dataset_matches_the_original_literal_palette() {
        let p = palette();
        assert_eq!(p.surface, rgb(0xdd, 0xdd, 0xdd));
        assert_eq!(p.content, rgb(0xff, 0xff, 0xff));
        assert_eq!(p.ink, rgb(0x00, 0x00, 0x00));
        assert_eq!(p.ink_disabled, rgb(0x80, 0x80, 0x80));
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
        assert_eq!(p.thumb, rgb(0xbb, 0xbb, 0xdd));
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
    fn every_role_in_the_table_is_defined_by_platinum() {
        // `build` only succeeds when every role is present, so this also
        // guards a role added to the macro but not to the dataset.
        assert_eq!(ROLE_NAMES.len(), 40);
        assert!(parse_theme(PLATINUM_DATASET).is_ok());
    }
}
