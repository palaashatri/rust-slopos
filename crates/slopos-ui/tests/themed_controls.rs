//! Controls paint with the active theme. This is its own test binary, so
//! activating themes here cannot disturb the library's tests, which assume the
//! default Platinum palette.

use std::sync::Mutex;

use slopos_ui::controls::button::Button;
use slopos_ui::controls::list::ListView;
use slopos_ui::foundation::color::Color;
use slopos_ui::foundation::geometry::{Rect, Scale};
use slopos_ui::primitives::button_plate::{
    paint_button_plate, ButtonPlateState, ButtonPlateVariant,
};
use slopos_ui::render::RasterSurface;
use slopos_ui::style::style;
use slopos_ui::text::Font;
use slopos_ui::theme::{activate, active_theme, builtin_themes, palette};

/// The active theme is process-wide, so these tests take turns.
static THEME_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    THEME_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn opaque(color: Color) -> u32 {
    0xff00_0000 | u32::from(color.red) << 16 | u32::from(color.green) << 8 | u32::from(color.blue)
}

/// Every theme, at 1x and 2x: a button plate is `ink` outline on `card` fill,
/// pressed it is filled with `ink`, and disabled it has the soft outline.
#[test]
fn button_plates_follow_the_active_theme() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        for factor in [1, 2] {
            let surface = RasterSurface::new(100, 40, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let at = |x: u32, y: u32| surface.pixel(x * factor, y * factor);
            for (state, outline, inside) in [
                (ButtonPlateState::Rest, colors.ink, colors.card),
                (ButtonPlateState::Pressed, colors.ink, colors.ink),
                (
                    ButtonPlateState::Disabled,
                    colors.border_disabled,
                    colors.card,
                ),
            ] {
                surface.clear(colors.surface).unwrap();
                paint_button_plate(&surface, 10, 10, ButtonPlateVariant::Regular, state).unwrap();
                // The middle of the left edge, and the middle of the plate.
                assert_eq!(
                    at(10, 20),
                    Some(opaque(outline)),
                    "{} {state:?} outline at {factor}x",
                    theme.name
                );
                assert_eq!(
                    at(30, 20),
                    Some(opaque(inside)),
                    "{} {state:?} fill at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

/// The label is `ink` at rest and `card` when pressed (the plate is `ink`),
/// so the text can be read in every theme.
#[test]
fn button_labels_and_lists_and_focus_use_the_theme() {
    let _turn = lock();
    let font = Font::system(12.0);
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        let surface = RasterSurface::new(200, 80, Scale::new(1).unwrap()).unwrap();
        surface.clear(colors.surface).unwrap();
        let mut button = Button::new(1, "Apply", ButtonPlateVariant::Regular).at(10, 10);
        button.focused = true;
        button.paint(&surface, &font).unwrap();
        // The label's pixels differ from the plate fill, so it is drawn in a
        // colour that shows on it.
        let plate = opaque(colors.card);
        let label_pixels = (14..70)
            .flat_map(|x| (13..27).map(move |y| (x, y)))
            .filter(|&(x, y)| surface.pixel(x, y) != Some(plate))
            .count();
        assert!(label_pixels > 10, "{}: the label is invisible", theme.name);
        // The focus ring is the `focus` role.
        assert_eq!(
            surface.pixel(8, 8),
            Some(opaque(colors.focus)),
            "{} focus ring",
            theme.name
        );

        // A focused list paints its selection in `selection` on `content`.
        let mut list = ListView::new(2, "L", 20);
        list.set_len(3);
        list.set_bounds(Rect {
            x: 100,
            y: 10,
            width: 90,
            height: 60,
        });
        list.select_only(1);
        list.focused = true;
        list.paint(&surface, |_, _, _, _| Ok(())).unwrap();
        assert_eq!(
            surface.pixel(105, 15),
            Some(opaque(colors.content)),
            "{} list background",
            theme.name
        );
        assert_eq!(
            surface.pixel(105, 32),
            Some(opaque(colors.selection)),
            "{} selected row",
            theme.name
        );
    }
    assert!(activate("Platinum"));
}

/// The active theme also selects the geometry style.
#[test]
fn the_active_theme_selects_the_geometry_style() {
    let _turn = lock();
    assert!(activate("Modern Dark"));
    assert_eq!(active_theme().name, "Modern Dark");
    assert!(style().corner_radius > 0);
    assert!(activate("Classic Dark"));
    assert_eq!(style().corner_radius, 0);
    assert!(activate("Platinum"));
}
