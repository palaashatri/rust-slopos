//! Geometry and surface style, the companion to the colour roles in
//! [`crate::theme`]. Colours alone cannot tell Classic (hard 1px bevels, flat
//! fills) from Modern (rounded corners, soft shadows, more padding), so every
//! control reads its metrics from the active [`ThemeStyle`] instead of a
//! private constant. Portable: no X11, GTK or D-Bus (AGENTS.md toolkit rule 1).
//!
//! [`CLASSIC`] and [`MODERN`] are the two shapes. Its values are exactly the constants the controls
//! used before this module, which `classic_matches_the_original_constants`
//! pins, so adopting the style moved no pixel (the Calculator and Dock are
//! protected regressions).

use crate::foundation::geometry::Size;

/// How a raised control draws its edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// Hard 1px light and shadow edges (System 7).
    Bevel,
    /// A flat fill, optionally rounded and shadowed (Modern).
    Flat,
}

/// A soft drop shadow. `blur == 0` is a hard offset shadow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shadow {
    pub offset_x: i32,
    pub offset_y: i32,
    pub blur: u32,
}

/// The metrics and surface treatment controls paint with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeStyle {
    // Surface treatment. Read by the Modern renderer (#159); Classic ignores
    // the radius and shadow because it draws bevels.
    pub surface: Surface,
    /// Corner radius in logical pixels; 0 is square.
    pub corner_radius: u32,
    /// Control outline width in logical pixels.
    pub border_width: u32,
    /// Shadow under raised surfaces, if any.
    pub shadow: Option<Shadow>,

    // Text entry.
    /// Inner padding of text fields and text areas.
    pub text_padding: i32,

    // Lists and tables.
    /// Row height of the file chooser and Open With lists.
    pub row_height: u32,
    pub file_chooser_filter_width: u32,
    pub table_header_height: u32,
    pub table_padding: i32,
    pub tree_indent: u32,
    pub tree_disclosure: u32,

    // Scrolling and ranges.
    pub scrollbar_width: u32,
    pub min_thumb: u32,
    pub knob_width: u32,

    // Menus.
    pub menu_bar_height: u32,
    pub menu_separator_height: u32,
    pub menu_padding_x: i32,
    pub menu_shadow: u32,

    // Tabs.
    pub tab_height: u32,
    pub tab_min_width: u32,
    pub tab_padding: u32,
    pub tab_gap: i32,
    pub tab_arrow_width: u32,

    // Dialogs.
    pub dialog_width: u32,
    pub dialog_margin: i32,

    // Button plates: Regular, Default and Secondary outer sizes.
    pub plate_regular: Size,
    pub plate_default: Size,
    pub plate_secondary: Size,
}

/// System 7 style: square, 1px bevels, no soft shadow.
pub const CLASSIC: ThemeStyle = ThemeStyle {
    surface: Surface::Bevel,
    corner_radius: 0,
    border_width: 1,
    shadow: None,
    text_padding: 4,
    row_height: 18,
    file_chooser_filter_width: 120,
    table_header_height: 20,
    table_padding: 4,
    tree_indent: 14,
    tree_disclosure: 9,
    scrollbar_width: 15,
    min_thumb: 16,
    knob_width: 11,
    menu_bar_height: 20,
    menu_separator_height: 9,
    menu_padding_x: 18,
    menu_shadow: 2,
    tab_height: 22,
    tab_min_width: 70,
    tab_padding: 28,
    tab_gap: 6,
    tab_arrow_width: 22,
    dialog_width: 360,
    dialog_margin: 16,
    plate_regular: Size {
        width: 80,
        height: 20,
    },
    plate_default: Size {
        width: 88,
        height: 28,
    },
    plate_secondary: Size {
        width: 80,
        height: 16,
    },
};

/// Modern style: rounded corners, a soft shadow and roomier controls. These
/// metrics are authored for SLOPOS, not extracted from the gpui-component
/// sources (the issue's note to read the radii there is still open, #161), so
/// treat them as a first design to be tuned on a display.
pub const MODERN: ThemeStyle = ThemeStyle {
    surface: Surface::Flat,
    corner_radius: 8,
    border_width: 1,
    shadow: Some(Shadow {
        offset_x: 0,
        offset_y: 2,
        blur: 12,
    }),
    text_padding: 8,
    row_height: 28,
    file_chooser_filter_width: 160,
    table_header_height: 32,
    table_padding: 8,
    tree_indent: 18,
    tree_disclosure: 12,
    scrollbar_width: 12,
    min_thumb: 24,
    knob_width: 16,
    menu_bar_height: 28,
    menu_separator_height: 13,
    menu_padding_x: 24,
    menu_shadow: 4,
    tab_height: 32,
    tab_min_width: 80,
    tab_padding: 32,
    tab_gap: 4,
    tab_arrow_width: 28,
    dialog_width: 420,
    dialog_margin: 24,
    plate_regular: Size {
        width: 96,
        height: 28,
    },
    plate_default: Size {
        width: 104,
        height: 36,
    },
    plate_secondary: Size {
        width: 96,
        height: 24,
    },
};

#[cfg(test)]
thread_local! {
    /// A test-only style for the current thread. The built-in themes only
    /// carry Classic and Modern, so a test that needs another width (for
    /// example a 2px outline) sets one here for the duration of its paint.
    static OVERRIDE: std::cell::Cell<Option<&'static ThemeStyle>> =
        const { std::cell::Cell::new(None) };
}

/// The style of the active theme ([`crate::theme::active_theme`]): Classic
/// unless a Modern theme is active.
pub fn style() -> &'static ThemeStyle {
    #[cfg(test)]
    if let Some(overridden) = OVERRIDE.with(std::cell::Cell::get) {
        return overridden;
    }
    crate::theme::active_theme().style
}

/// Runs `paint` with `style` in place of the active theme's style, on this
/// thread only. The previous override is restored even if `paint` panics.
#[cfg(test)]
pub fn with_style_override<R>(style: &'static ThemeStyle, paint: impl FnOnce() -> R) -> R {
    struct Restore(Option<&'static ThemeStyle>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(OVERRIDE.with(|cell| cell.replace(Some(style))));
    paint()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The constants each control declared before they moved here. Every
    /// golden and the Calculator and Dock output depend on them.
    #[test]
    fn classic_matches_the_original_constants() {
        let s = style();
        assert_eq!(s.text_padding, 4);
        assert_eq!((s.row_height, s.file_chooser_filter_width), (18, 120));
        assert_eq!((s.table_header_height, s.table_padding), (20, 4));
        assert_eq!((s.tree_indent, s.tree_disclosure), (14, 9));
        assert_eq!((s.scrollbar_width, s.min_thumb, s.knob_width), (15, 16, 11));
        assert_eq!(
            (
                s.menu_bar_height,
                s.menu_separator_height,
                s.menu_padding_x,
                s.menu_shadow
            ),
            (20, 9, 18, 2)
        );
        assert_eq!(
            (
                s.tab_height,
                s.tab_min_width,
                s.tab_padding,
                s.tab_gap,
                s.tab_arrow_width
            ),
            (22, 70, 28, 6, 22)
        );
        assert_eq!((s.dialog_width, s.dialog_margin), (360, 16));
        assert_eq!(
            (s.plate_regular, s.plate_default, s.plate_secondary),
            (
                Size {
                    width: 80,
                    height: 20
                },
                Size {
                    width: 88,
                    height: 28
                },
                Size {
                    width: 80,
                    height: 16
                }
            )
        );
    }

    #[test]
    fn modern_is_rounded_flat_shadowed_and_roomier_than_classic() {
        assert_eq!(MODERN.surface, Surface::Flat);
        const {
            assert!(MODERN.corner_radius > CLASSIC.corner_radius);
        }
        const {
            assert!(MODERN.shadow.is_some());
        }
        // Every metric is at least Classic's, and none is zero.
        const {
            assert!(MODERN.text_padding >= CLASSIC.text_padding);
        }
        const {
            assert!(MODERN.row_height > CLASSIC.row_height);
        }
        const {
            assert!(MODERN.tab_height > CLASSIC.tab_height);
        }
        const {
            assert!(MODERN.dialog_width > CLASSIC.dialog_width);
        }
        const {
            assert!(MODERN.scrollbar_width > 0 && MODERN.min_thumb > 0 && MODERN.knob_width > 0);
        }
        // The shadow stays inside what the renderer will blur.
        let shadow = MODERN.shadow.unwrap();
        assert!(shadow.blur <= crate::render::MAX_SHADOW_BLUR);
    }

    #[test]
    fn classic_is_square_bevelled_and_unshadowed() {
        let s = style();
        assert_eq!(s.surface, Surface::Bevel);
        assert_eq!(s.corner_radius, 0);
        assert_eq!(s.border_width, 1);
        assert_eq!(s.shadow, None);
    }
}
