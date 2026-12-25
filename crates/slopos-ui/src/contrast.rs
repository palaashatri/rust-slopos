//! WCAG 2.x contrast maths and the role-pair checks every theme must pass.
//! Portable: no X11, GTK or D-Bus (AGENTS.md toolkit rule 1).
//!
//! The checks are headless tests over [`crate::theme::builtin_themes`], so a
//! new theme dataset is covered as soon as it is registered there. Failures
//! name the theme, the role pair and the measured ratio.

use crate::foundation::color::Color;

/// Linearised sRGB channel in `0.0..=1.0`.
fn linear(channel: u8) -> f64 {
    let value = f64::from(channel) / 255.0;
    if value <= 0.03928 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG relative luminance of an opaque colour.
pub fn relative_luminance(color: Color) -> f64 {
    0.2126 * linear(color.red) + 0.7152 * linear(color.green) + 0.0722 * linear(color.blue)
}

/// WCAG contrast ratio, from 1.0 (identical) to 21.0 (black on white). Alpha
/// is ignored: callers pass the opaque colours that are actually composited.
pub fn contrast_ratio(a: Color, b: Color) -> f64 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (lighter, darker) = if la >= lb { (la, lb) } else { (lb, la) };
    (lighter + 0.05) / (darker + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{builtin_themes, Palette};

    /// What a pair is, which sets the bar it must meet.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Kind {
        /// Text at normal size.
        Text,
        /// Large text and non-text UI components (boundaries, thumbs, focus).
        Component,
    }

    struct Pair {
        label: &'static str,
        kind: Kind,
        pick: fn(&Palette) -> (Color, Color),
    }

    const PAIRS: &[Pair] = &[
        Pair {
            label: "ink on surface",
            kind: Kind::Text,
            pick: |p| (p.ink, p.surface),
        },
        Pair {
            label: "ink on content",
            kind: Kind::Text,
            pick: |p| (p.ink, p.content),
        },
        Pair {
            label: "ink_secondary on surface",
            kind: Kind::Text,
            pick: |p| (p.ink_secondary, p.surface),
        },
        Pair {
            label: "ink_secondary on content",
            kind: Kind::Text,
            pick: |p| (p.ink_secondary, p.content),
        },
        Pair {
            label: "selection_ink on selection",
            kind: Kind::Text,
            pick: |p| (p.selection_ink, p.selection),
        },
        Pair {
            label: "ink on selection_inactive",
            kind: Kind::Text,
            pick: |p| (p.ink, p.selection_inactive),
        },
        Pair {
            label: "menu_highlight_ink on menu_highlight",
            kind: Kind::Text,
            pick: |p| (p.menu_highlight_ink, p.menu_highlight),
        },
        Pair {
            label: "ink_disabled on surface",
            kind: Kind::Component,
            pick: |p| (p.ink_disabled, p.surface),
        },
        Pair {
            label: "focus on surface",
            kind: Kind::Component,
            pick: |p| (p.focus, p.surface),
        },
        Pair {
            label: "danger on surface",
            kind: Kind::Text,
            pick: |p| (p.danger, p.surface),
        },
        Pair {
            label: "primary_ink on primary",
            kind: Kind::Text,
            pick: |p| (p.primary_ink, p.primary),
        },
        Pair {
            label: "secondary_ink on secondary",
            kind: Kind::Text,
            pick: |p| (p.secondary_ink, p.secondary),
        },
        Pair {
            label: "muted_ink on muted",
            kind: Kind::Text,
            pick: |p| (p.muted_ink, p.muted),
        },
        Pair {
            label: "accent_ink on accent",
            kind: Kind::Text,
            pick: |p| (p.accent_ink, p.accent),
        },
        Pair {
            label: "titlebar_ink on titlebar",
            kind: Kind::Text,
            pick: |p| (p.titlebar_ink, p.titlebar),
        },
        Pair {
            label: "sidebar_ink on sidebar",
            kind: Kind::Text,
            pick: |p| (p.sidebar_ink, p.sidebar),
        },
        Pair {
            label: "ink on card",
            kind: Kind::Text,
            pick: |p| (p.ink, p.card),
        },
        Pair {
            label: "ink on popover",
            kind: Kind::Text,
            pick: |p| (p.ink, p.popover),
        },
        Pair {
            label: "card on ink",
            kind: Kind::Text,
            pick: |p| (p.card, p.ink),
        },
        Pair {
            label: "success on surface",
            kind: Kind::Component,
            pick: |p| (p.success, p.surface),
        },
        Pair {
            label: "warning on surface",
            kind: Kind::Component,
            pick: |p| (p.warning, p.surface),
        },
        Pair {
            label: "ring on surface",
            kind: Kind::Component,
            pick: |p| (p.ring, p.surface),
        },
        Pair {
            label: "thumb on track",
            kind: Kind::Component,
            pick: |p| (p.thumb, p.track),
        },
    ];

    /// Pairs only the Classic (bevelled) themes are held to. A Classic control
    /// outline is the palette's `border` or the `bevel_shadow` edge; Modern
    /// outlines are soft and use `ink`, `input` and `ring` instead.
    const CLASSIC_PAIRS: &[Pair] = &[
        Pair {
            label: "border on surface",
            kind: Kind::Component,
            pick: |p| (p.border, p.surface),
        },
        Pair {
            label: "border on content",
            kind: Kind::Component,
            pick: |p| (p.border, p.content),
        },
        Pair {
            label: "bevel_shadow on content",
            kind: Kind::Component,
            pick: |p| (p.bevel_shadow, p.content),
        },
    ];

    fn bar(kind: Kind, high_contrast: bool) -> f64 {
        match (kind, high_contrast) {
            (Kind::Text, false) => 4.5,
            (Kind::Component, false) => 3.0,
            (Kind::Text, true) => 7.0,
            (Kind::Component, true) => 4.5,
        }
    }

    /// Pairs a theme does not meet. Each entry pins the measured ratio to two
    /// decimals, so the list can neither grow nor go stale unnoticed: a
    /// changed ratio, or a pair that now passes, fails the test until the
    /// entry is updated or removed. Platinum's disabled ink and scroll thumb
    /// were darkened (2026-12-15) to clear the component bar.
    const KNOWN_BELOW_BAR: &[(&str, &str, f64)] = &[
        // The bevel's dark edge doubles as the field and list outline. Raising
        // it to 3:1 would repaint every Classic Light control and flatten the
        // Classic Dark bevel, so it is left for an owner decision.
        ("Classic Light", "bevel_shadow on content", 2.46),
        ("Classic Dark", "bevel_shadow on content", 1.12),
    ];

    fn is_high_contrast(name: &str) -> bool {
        name.to_ascii_lowercase().contains("high contrast")
    }

    #[test]
    fn ratio_matches_published_wcag_values() {
        let black = Color::BLACK;
        let white = Color::WHITE;
        assert!((contrast_ratio(black, white) - 21.0).abs() < 1e-9);
        assert!((contrast_ratio(white, white) - 1.0).abs() < 1e-9);
        // #767676 on white is the well-known smallest grey that passes 4.5:1.
        let grey = Color {
            red: 0x76,
            green: 0x76,
            blue: 0x76,
            alpha: 0xff,
        };
        let ratio = contrast_ratio(grey, white);
        assert!((4.5..4.6).contains(&ratio), "{ratio}");
        // Order does not matter.
        assert_eq!(contrast_ratio(grey, white), contrast_ratio(white, grey));
    }

    #[test]
    fn every_theme_meets_its_bars_except_the_pinned_known_gaps() {
        let mut failures = Vec::new();
        for theme in builtin_themes() {
            let high = is_high_contrast(&theme.name);
            let classic = theme.style.surface == crate::style::Surface::Bevel;
            let pairs = PAIRS.iter().chain(CLASSIC_PAIRS.iter().filter(|_| classic));
            for pair in pairs {
                let (a, b) = (pair.pick)(&theme.palette);
                let ratio = contrast_ratio(a, b);
                let needed = bar(pair.kind, high);
                let known = KNOWN_BELOW_BAR
                    .iter()
                    .find(|(name, label, _)| *name == theme.name && *label == pair.label);
                match (ratio >= needed, known) {
                    (true, None) => {}
                    (true, Some(_)) => failures.push(format!(
                        "{} / {}: now {ratio:.2}:1 meets the {needed}:1 bar; remove it from KNOWN_BELOW_BAR",
                        theme.name, pair.label
                    )),
                    (false, Some((_, _, pinned))) => {
                        if (ratio - pinned).abs() >= 0.005 {
                            failures.push(format!(
                                "{} / {}: measured {ratio:.2}:1 but pinned {pinned:.2}:1; update the pin deliberately",
                                theme.name, pair.label
                            ));
                        }
                    }
                    (false, None) => failures.push(format!(
                        "{} / {}: {ratio:.2}:1 is below the {needed}:1 bar",
                        theme.name, pair.label
                    )),
                }
            }
        }
        assert!(
            failures.is_empty(),
            "contrast failures:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn known_gaps_name_real_themes_and_pairs() {
        let themes = builtin_themes();
        for (name, label, _) in KNOWN_BELOW_BAR {
            assert!(
                themes.iter().any(|theme| theme.name == *name),
                "unknown theme {name}"
            );
            assert!(
                PAIRS
                    .iter()
                    .chain(CLASSIC_PAIRS)
                    .any(|pair| pair.label == *label),
                "unknown pair {label}"
            );
        }
    }

    #[test]
    fn high_contrast_names_get_the_stricter_bars() {
        assert!(is_high_contrast("Classic High Contrast"));
        assert!(is_high_contrast("Modern high contrast"));
        assert!(!is_high_contrast("Platinum"));
        assert_eq!(bar(Kind::Text, true), 7.0);
        assert_eq!(bar(Kind::Component, true), 4.5);
        assert_eq!(bar(Kind::Text, false), 4.5);
        assert_eq!(bar(Kind::Component, false), 3.0);
    }
}
