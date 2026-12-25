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
        // The focus ring is the `focus` role. Classic's ring is square at its
        // corner; a flat style's corner follows its radius, so its straight
        // top edge carries the colour instead.
        if theme.style.surface == slopos_ui::style::Surface::Flat {
            assert_ne!(
                surface.pixel(8, 8),
                Some(opaque(colors.focus)),
                "{} focus ring corner is rounded",
                theme.name
            );
            let top_edge = (8..190)
                .filter(|&x| surface.pixel(x, 8) == Some(opaque(colors.focus)))
                .count();
            assert!(top_edge > 20, "{} focus ring top edge", theme.name);
        } else {
            assert_eq!(
                surface.pixel(8, 8),
                Some(opaque(colors.focus)),
                "{} focus ring",
                theme.name
            );
        }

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

/// FNV-1a over every device pixel, row by row. Stable across runs, so a
/// golden hash pins the whole surface without storing it.
fn fnv1a(surface: &RasterSurface, width: u32, height: u32) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for y in 0..height {
        for x in 0..width {
            for byte in surface.pixel(x, y).unwrap().to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    hash
}

/// Golden hashes of the Classic plates, one array per Classic theme, in the
/// order: for each scale (1x, 2x), each variant (Regular, Default, Secondary),
/// each state (Rest, Pressed, Disabled). Recorded from the code before the
/// style work (commit "Record Classic plate golden hashes"), so Classic output
/// must not change.
/// Recorded for "Platinum".
const PLATINUM_PLATES: [u64; 18] = [
    0xcc73cb5b44c51885,
    0x83df112094611985,
    0xc551e2078336385,
    0xebbe13aae2e5de45,
    0xbe9f66c55e232cc5,
    0x6b1d3aa86a6ce6c5,
    0xcbb28b92f7ce9f65,
    0xea5abedc62127a85,
    0xd21b103779565be5,
    0x5fad8558499811a5,
    0x91f24d5ce21a4a5,
    0x5bb96589e485b5a5,
    0x67a78724adca725,
    0xd341c64b3e771825,
    0xb761ead9ee07b325,
    0xabc3702bffef3e25,
    0x867d59d422df8a5,
    0xb47007429b9a7825,
];

/// Recorded for "Classic Light".
const CLASSIC_LIGHT_PLATES: [u64; 18] = [
    0xfb3ea8bff21b06c5,
    0x5ac52185ba80e305,
    0x6fbddd1ea077f445,
    0xbce050577bc3ae85,
    0x1fbef32d8fbd8f65,
    0xd7f23b8733361a05,
    0x4d291e9cda5b3fa5,
    0x3f635d818b3bfe05,
    0xa8fcdd245ef88f25,
    0x43e149f464f931a5,
    0xeeb5fc73b48e78a5,
    0x7cb5bbb2936f4da5,
    0x3f1b004b181f7ca5,
    0x43662beb3dd18525,
    0x3532959f4157e0a5,
    0xd823c3d714cae25,
    0xeca1580eeb6bf4a5,
    0x7dda0a87c95f5225,
];

/// Recorded for "Classic Dark".
const CLASSIC_DARK_PLATES: [u64; 18] = [
    0x2a9bb942a13b06e5,
    0x7f6dca336403f565,
    0x7206f7e7b5a8a4c5,
    0x77d2cd2fe8263f65,
    0x9f80c981efc2bde5,
    0xb0ac1175e016adc5,
    0xf3ae613533e4c325,
    0xae820cc3d0fc8765,
    0x60354dcb68f9a925,
    0x53e107dd97562c25,
    0xd8f17b6e9ae06225,
    0x16dc03a0c937afa5,
    0xefdde7bec6908f25,
    0x760b0097f4285725,
    0x39250565e28396a5,
    0x813c0cc86f891525,
    0xe3123056f084ca25,
    0xa003a7faf263b425,
];

/// Recorded for "Classic High Contrast".
const CLASSIC_HIGH_CONTRAST_PLATES: [u64; 18] = [
    0x5fca492850409345,
    0x7ae612c4f05ef245,
    0x729ba66b6293e105,
    0xd00e40b2c4b7f2c5,
    0x322d6e83a3b49fc5,
    0xc17a27577c6080c5,
    0x8155ac61ce35ea25,
    0x8e8781f7d21d9745,
    0x3614ef222def4f25,
    0xdb7deacce1314aa5,
    0x85f2e0db6e997a5,
    0x87ae08805de56ca5,
    0x62deff165f6eb225,
    0xdf488975e71bed25,
    0xd81f32331ce4ff25,
    0x8c7c25fee42e6e25,
    0xc23f79994fdd1ba5,
    0x89c9f6d7c41e5125,
];
#[test]
fn classic_button_plates_are_pixel_identical_to_the_recorded_output() {
    let _turn = lock();
    let variants = [
        ButtonPlateVariant::Regular,
        ButtonPlateVariant::Default,
        ButtonPlateVariant::Secondary,
    ];
    let states = [
        ButtonPlateState::Rest,
        ButtonPlateState::Pressed,
        ButtonPlateState::Disabled,
    ];
    let golden = [
        ("Platinum", PLATINUM_PLATES),
        ("Classic Light", CLASSIC_LIGHT_PLATES),
        ("Classic Dark", CLASSIC_DARK_PLATES),
        ("Classic High Contrast", CLASSIC_HIGH_CONTRAST_PLATES),
    ];
    for (name, expected) in golden {
        assert!(activate(name), "{name} is a built-in theme");
        let colors = palette();
        let mut actual = Vec::new();
        for factor in [1, 2] {
            for variant in variants {
                for state in states {
                    let surface = RasterSurface::new(100, 40, Scale::new(factor).unwrap()).unwrap();
                    surface.clear(colors.surface).unwrap();
                    paint_button_plate(&surface, 10, 10, variant, state).unwrap();
                    actual.push(fnv1a(&surface, 100 * factor, 40 * factor));
                }
            }
        }
        assert_eq!(actual, expected, "{name} plates changed");
    }
    assert!(activate("Platinum"));
}

/// The style decides the surface: Classic plates cast no shadow, Modern plates
/// cast the style's soft shadow below them, at 1x and 2x, in every theme.
#[test]
fn plates_draw_the_style_shadow_of_their_theme() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        let modern = theme.style.shadow.is_some();
        for factor in [1, 2] {
            let surface = RasterSurface::new(100, 40, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            paint_button_plate(
                &surface,
                10,
                10,
                ButtonPlateVariant::Regular,
                ButtonPlateState::Rest,
            )
            .unwrap();
            // Just below the plate's bottom edge, centred.
            let plate = ButtonPlateVariant::Regular.dimensions();
            let below_y = 10 + plate.height + 1;
            let below = surface.pixel(50 * factor, below_y * factor).unwrap();
            let surface_argb = opaque(colors.surface);
            if modern {
                assert_ne!(
                    below, surface_argb,
                    "{} casts a shadow at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    below, surface_argb,
                    "{} has no shadow at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

/// A button's accessibility semantics do not depend on the style: role and
/// name are the same in every theme, and the plate still paints at 2x with
/// its label and focus ring.
#[test]
fn button_accessibility_and_2x_paint_are_the_same_across_styles() {
    let _turn = lock();
    let font = Font::system(12.0);
    let mut reference = None;
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let mut button = Button::new(1, "OK", ButtonPlateVariant::Default).at(4, 4);
        button.focused = true;
        let node = button.accessibility_node();
        let semantics = (node.role(), node.label().map(str::to_owned));
        match &reference {
            None => reference = Some(semantics),
            Some(expected) => assert_eq!(&semantics, expected, "{}", theme.name),
        }
        let surface = RasterSurface::new(240, 120, Scale::new(2).unwrap()).unwrap();
        surface.clear(palette().surface).unwrap();
        let blank = fnv1a(&surface, 240, 120);
        button.paint(&surface, &font).unwrap();
        assert_ne!(
            fnv1a(&surface, 240, 120),
            blank,
            "{} paints at 2x",
            theme.name
        );
    }
    assert!(activate("Platinum"));
}

/// The Classic themes whose output is pinned by golden hashes.
const GOLDEN_THEMES: [&str; 4] = [
    "Platinum",
    "Classic Light",
    "Classic Dark",
    "Classic High Contrast",
];

/// Hashes of one control's paint in every golden theme at 1x and 2x, in the
/// order theme, then scale. `paint` gets the surface and its scale factor and
/// draws the control at the same logical place each time.
fn golden_hashes(width: u32, height: u32, mut paint: impl FnMut(&RasterSurface, u32)) -> Vec<u64> {
    let mut hashes = Vec::new();
    for name in GOLDEN_THEMES {
        assert!(activate(name), "{name} is a built-in theme");
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(width, height, Scale::new(factor).unwrap()).unwrap();
            surface.clear(palette().surface).unwrap();
            paint(&surface, factor);
            hashes.push(fnv1a(&surface, width * factor, height * factor));
        }
    }
    assert!(activate("Platinum"));
    hashes
}

/// A control in a flat (Modern) style draws its outline rounded with a soft
/// shadow below; a Classic control draws its square bevel and no shadow. Checks
/// the top-left corner pixel and the pixel below the bottom edge, at 1x and 2x,
/// in every theme. `outline` picks the control's outline colour from a palette.
fn assert_frame_follows_style(
    width: u32,
    height: u32,
    bounds: (i32, i32, u32, u32),
    mut paint: impl FnMut(&RasterSurface, u32),
    outline: fn(&slopos_ui::theme::Palette) -> Color,
) {
    let (x0, y0, w, h) = bounds;
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(width, height, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            paint(&surface, factor);
            let f = factor as i32;
            let corner = surface.pixel((x0 * f) as u32, (y0 * f) as u32).unwrap();
            let below = surface
                .pixel(
                    ((x0 + w as i32 / 2) * f) as u32,
                    ((y0 + h as i32 + 1) * f) as u32,
                )
                .unwrap();
            let outline = opaque(outline(colors));
            // A theme whose outline is the surface colour (Modern Hacker's
            // black on black) shows no frame, so there is nothing to check.
            if outline == opaque(colors.surface) {
                continue;
            }
            if flat {
                assert_ne!(
                    corner, outline,
                    "{} corner is rounded at {factor}x",
                    theme.name
                );
                assert_ne!(
                    below,
                    opaque(colors.surface),
                    "{} casts a shadow at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner, outline,
                    "{} corner is the square bevel at {factor}x",
                    theme.name
                );
                assert_eq!(
                    below,
                    opaque(colors.surface),
                    "{} casts no shadow at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

#[test]
fn text_field_classic_output_is_unchanged() {
    use slopos_ui::controls::text_field::TextField;
    let _turn = lock();
    let hashes = golden_hashes(120, 40, |surface, _| {
        let mut field = TextField::new(1, "Name").with_bounds(Rect {
            x: 10,
            y: 10,
            width: 100,
            height: 20,
        });
        field.set_text("Hello");
        field.focused = true;
        field.paint(surface).unwrap();
    });
    assert_eq!(
        hashes, TEXT_FIELD_GOLDEN,
        "Classic text field output changed"
    );
}
const TEXT_FIELD_GOLDEN: &[u64] = &[
    15166605859669459909,
    12271561282827889757,
    11455838187758082093,
    2956652712743388045,
    7699617517895527480,
    12430691176559332150,
    10548169228676817253,
    10273152221592363069,
];

#[test]
fn text_field_frame_follows_the_style() {
    use slopos_ui::controls::text_field::TextField;
    assert_frame_follows_style(
        120,
        40,
        (10, 10, 100, 20),
        |surface, _| {
            let mut field = TextField::new(1, "Name").with_bounds(Rect {
                x: 10,
                y: 10,
                width: 100,
                height: 20,
            });
            field.paint(surface).unwrap();
        },
        |colors| colors.bevel_shadow,
    );
}

#[test]
fn text_area_classic_output_is_unchanged() {
    use slopos_ui::controls::text_area::TextArea;
    let _turn = lock();
    let hashes = golden_hashes(120, 60, |surface, _| {
        let mut area = TextArea::new(1, "Notes").with_bounds(Rect {
            x: 10,
            y: 10,
            width: 100,
            height: 40,
        });
        area.focused = true;
        area.paint(surface, "Hello\nWorld").unwrap();
    });
    assert_eq!(hashes, TEXT_AREA_GOLDEN, "Classic text area output changed");
}
const TEXT_AREA_GOLDEN: &[u64] = &[
    4494208933748094207,
    10294207896598590685,
    1701180464516880639,
    12264336653491089245,
    15197438727830187896,
    11385975940981909196,
    1651400654556457611,
    17976314736388259389,
];

#[test]
fn text_area_frame_follows_the_style() {
    use slopos_ui::controls::text_area::TextArea;
    assert_frame_follows_style(
        120,
        60,
        (10, 10, 100, 40),
        |surface, _| {
            let mut area = TextArea::new(1, "Notes").with_bounds(Rect {
                x: 10,
                y: 10,
                width: 100,
                height: 40,
            });
            area.paint(surface, "Hello").unwrap();
        },
        |colors| colors.bevel_shadow,
    );
}

#[test]
fn list_classic_output_is_unchanged() {
    use slopos_ui::controls::list::ListView;
    let _turn = lock();
    let hashes = golden_hashes(120, 80, |surface, _| {
        let mut list = ListView::new(1, "Folder contents", 18);
        list.set_bounds(Rect {
            x: 10,
            y: 10,
            width: 100,
            height: 60,
        });
        list.set_len(6);
        list.set_selection(&[1]);
        list.focused = true;
        list.paint(surface, |_, _, _, _| Ok(())).unwrap();
    });
    assert_eq!(hashes, LIST_GOLDEN, "Classic list output changed");
}
const LIST_GOLDEN: &[u64] = &[
    6163012123131907485,
    13457534517166205285,
    13082565229927006785,
    14255523160206694309,
    17148200880188464493,
    11656385018274460613,
    7026850241259874781,
    4796230931088904837,
];

#[test]
fn list_frame_follows_the_style() {
    use slopos_ui::controls::list::ListView;
    // The list's frame is its scroll area grown by the 1px border.
    assert_frame_follows_style(
        120,
        80,
        (9, 9, 102, 62),
        |surface, _| {
            let mut list = ListView::new(1, "Folder contents", 18);
            list.set_bounds(Rect {
                x: 10,
                y: 10,
                width: 100,
                height: 60,
            });
            list.set_len(6);
            list.paint(surface, |_, _, _, _| Ok(())).unwrap();
        },
        |colors| colors.bevel_shadow,
    );
}

fn sample_table(bounds: Rect) -> slopos_ui::controls::table::TableView {
    use slopos_ui::controls::table::{TableColumn, TableView};
    let mut table = TableView::new(1, "Processes", 18);
    table.set_bounds(bounds);
    table.set_columns(vec![
        TableColumn {
            title: "Name".into(),
            width: 60,
        },
        TableColumn {
            title: "Size".into(),
            width: 40,
        },
    ]);
    table.set_rows(vec![
        vec!["alpha".into(), "12".into()],
        vec!["beta".into(), "7".into()],
    ]);
    table
}

#[test]
fn table_classic_output_is_unchanged() {
    let _turn = lock();
    let font = Font::system(12.0);
    let hashes = golden_hashes(120, 80, |surface, _| {
        let table = sample_table(Rect {
            x: 10,
            y: 10,
            width: 100,
            height: 60,
        });
        table.paint(surface, &font).unwrap();
    });
    assert_eq!(hashes, TABLE_GOLDEN, "Classic table output changed");
}
const TABLE_GOLDEN: &[u64] = &[
    10912440223788871264,
    11446786924342614175,
    13142421192331057870,
    12020732038189607881,
    2444538109408595426,
    11569076662543248060,
    16240266398056288950,
    17128256823207856503,
];

#[test]
fn table_frame_follows_the_style() {
    // The header is the frame: with no body, nothing is painted below it.
    let font = Font::system(12.0);
    assert_frame_follows_style(
        120,
        80,
        (10, 10, 100, 20),
        |surface, _| {
            let table = sample_table(Rect {
                x: 10,
                y: 10,
                width: 100,
                height: 20,
            });
            table.paint(surface, &font).unwrap();
        },
        |colors| colors.bevel_shadow,
    );
}

fn sample_tree(bounds: Rect) -> slopos_ui::controls::tree::TreeView {
    use slopos_ui::controls::tree::{TreeNode, TreeView};
    let mut tree = TreeView::new(1, "Folders", 18);
    tree.set_bounds(bounds);
    tree.set_roots(vec![
        TreeNode {
            key: 1,
            label: "Documents".into(),
            children: vec![TreeNode {
                key: 2,
                label: "Work".into(),
                children: Vec::new(),
            }],
        },
        TreeNode {
            key: 3,
            label: "Music".into(),
            children: Vec::new(),
        },
    ]);
    tree.expand(1);
    tree
}

#[test]
fn tree_classic_output_is_unchanged() {
    let _turn = lock();
    let hashes = golden_hashes(120, 80, |surface, _| {
        let tree = sample_tree(Rect {
            x: 10,
            y: 10,
            width: 100,
            height: 60,
        });
        tree.paint(surface, |_, _, _, _| Ok(())).unwrap();
    });
    assert_eq!(hashes, TREE_GOLDEN, "Classic tree output changed");
}
const TREE_GOLDEN: &[u64] = &[
    8893950556059106055,
    5979912400066418597,
    9196270480568365406,
    3614399046903703941,
    179035033569572835,
    16723252093617064373,
    4010705708832436277,
    5103146942725270053,
];

/// The disclosure box of the first row (a node with children) starts at
/// (x + 3, y + 4) for an 18px row and 9px box: a square outline in Classic,
/// a rounded one in a flat style.
#[test]
fn tree_disclosure_follows_the_style() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        let ink = colors.ink_secondary;
        if ink == colors.surface {
            continue;
        }
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(120, 80, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let tree = sample_tree(Rect {
                x: 10,
                y: 10,
                width: 100,
                height: 60,
            });
            tree.paint(&surface, |_, _, _, _| Ok(())).unwrap();
            let corner = surface.pixel(13 * factor, 14 * factor).unwrap();
            let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
            if flat {
                assert_ne!(
                    corner,
                    opaque(ink),
                    "{} disclosure corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner,
                    opaque(ink),
                    "{} disclosure corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

#[test]
fn tabs_classic_output_is_unchanged() {
    use slopos_ui::controls::tabs::TabStrip;
    let _turn = lock();
    let font = Font::system(12.0);
    let hashes = golden_hashes(240, 40, |surface, _| {
        let mut strip = TabStrip::new(1, &["General", "Display", "Sound"]);
        strip.set_bounds(Rect {
            x: 10,
            y: 10,
            width: 220,
            height: 22,
        });
        strip.focused = true;
        strip.paint(surface, &font).unwrap();
    });
    assert_eq!(hashes, TABS_GOLDEN, "Classic tab output changed");
}
const TABS_GOLDEN: &[u64] = &[
    13837279183291682549,
    6790935290004320760,
    7285170345722466911,
    15489443320015762605,
    38597852497811206,
    427767002587266823,
    13860716370756026683,
    14572901407943954449,
];

#[test]
fn tabs_frame_follows_the_style() {
    use slopos_ui::controls::tabs::TabStrip;
    let font = Font::system(12.0);
    assert_frame_follows_style(
        240,
        40,
        (10, 10, 220, 22),
        |surface, _| {
            let mut strip = TabStrip::new(1, &["General", "Display", "Sound"]);
            strip.set_bounds(Rect {
                x: 10,
                y: 10,
                width: 220,
                height: 22,
            });
            strip.paint(surface, &font).unwrap();
        },
        |colors| colors.bevel_shadow,
    );
}

fn sample_tab_bar(font: &Font) -> slopos_ui::controls::tab_bar::Tabs {
    use slopos_ui::controls::tab_bar::Tabs;
    let mut bar = Tabs::new(1, "Sections", &["General", "Display", "Sound"], 0);
    bar.layout(10, 10, 240, font);
    bar
}

#[test]
fn tab_bar_classic_output_is_unchanged() {
    let _turn = lock();
    let font = Font::system(12.0);
    let hashes = golden_hashes(280, 40, |surface, _| {
        let mut bar = sample_tab_bar(&font);
        bar.focused = true;
        bar.paint(surface, &font).unwrap();
    });
    assert_eq!(hashes, TAB_BAR_GOLDEN, "Classic tab bar output changed");
}
const TAB_BAR_GOLDEN: &[u64] = &[
    6985151399455597023,
    4186194798645454105,
    14267711891932981535,
    11710116930285090425,
    14896743371981693945,
    11691915565621195660,
    4071056240906263539,
    13254888238211803777,
];

/// Tabs are button plates, so an unselected tab's outline is square in
/// Classic and rounded in a flat style. The shadow is checked separately
/// (`tab_bar_tab_shadow_is_not_clipped_to_the_tab`), so only the outline is
/// checked here: the top edge, 4px in from the tab's left side.
#[test]
fn tab_bar_tabs_follow_the_style() {
    let _turn = lock();
    let font = Font::system(12.0);
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(280, 40, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let bar = sample_tab_bar(&font);
            let tab = bar.tab_bounds(1).unwrap();
            bar.paint(&surface, &font).unwrap();
            let edge = surface
                .pixel(
                    ((tab.x + 4) * factor as i32) as u32,
                    (tab.y * factor as i32) as u32,
                )
                .unwrap();
            if flat {
                assert_ne!(
                    edge,
                    opaque(colors.ink),
                    "{} tab corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    edge,
                    opaque(colors.ink),
                    "{} tab corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

/// A flat style's focus ring follows the style's corner radius: its corner
/// pixel is background, while its straight edges stay solid. Checked at 1x
/// and 2x in every flat theme.
#[test]
fn flat_focus_ring_corners_follow_the_style_radius() {
    use slopos_ui::controls::button::paint_focus_ring;
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if theme.style.surface != slopos_ui::style::Surface::Flat || colors.focus == colors.surface
        {
            continue;
        }
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(60, 40, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            paint_focus_ring(
                &surface,
                Rect {
                    x: 10,
                    y: 10,
                    width: 30,
                    height: 20,
                },
            )
            .unwrap();
            let f = factor;
            let corner = surface.pixel(10 * f, 10 * f).unwrap();
            let straight = surface.pixel(25 * f, 10 * f).unwrap();
            assert_ne!(
                corner,
                opaque(colors.focus),
                "{} focus ring corner is square at {factor}x",
                theme.name
            );
            assert_eq!(
                straight,
                opaque(colors.focus),
                "{} focus ring top edge is solid at {factor}x",
                theme.name
            );
        }
    }
    assert!(activate("Platinum"));
}

/// The tab bar's shadow is not cut off at the tab's rectangle: a flat style's
/// selected tab casts its soft shadow just below its bottom edge, at 1x and 2x.
#[test]
fn tab_bar_tab_shadow_is_not_clipped_to_the_tab() {
    let _turn = lock();
    let font = Font::system(12.0);
    for theme in builtin_themes() {
        if theme.style.shadow.is_none() {
            continue;
        }
        assert!(activate(&theme.name));
        let colors = palette();
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(280, 60, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let bar = sample_tab_bar(&font);
            let tab = bar.tab_bounds(0).unwrap();
            bar.paint(&surface, &font).unwrap();
            let x = (tab.x + tab.width as i32 / 2) * factor as i32;
            let y = (tab.y + tab.height as i32 + 1) * factor as i32;
            let below = surface.pixel(x as u32, y as u32).unwrap();
            assert_ne!(
                below,
                opaque(colors.surface),
                "{} tab casts no shadow below its edge at {factor}x",
                theme.name
            );
        }
    }
    assert!(activate("Platinum"));
}

fn sample_menu() -> slopos_ui::controls::menu::Menu {
    use slopos_ui::controls::menu::{Menu, MenuItem};
    let mut menu = Menu::new(
        1,
        vec![
            MenuItem::new("New"),
            MenuItem::new("Open"),
            MenuItem::new("Close"),
        ],
    );
    menu.open_at(10, 10, (240, 160));
    menu
}

#[test]
fn menu_classic_output_is_unchanged() {
    let _turn = lock();
    let hashes = golden_hashes(240, 160, |surface, _| {
        let mut menu = sample_menu();
        menu.highlight(Some(1));
        menu.paint(surface).unwrap();
    });
    assert_eq!(hashes, MENU_GOLDEN, "Classic menu output changed");
}
const MENU_GOLDEN: &[u64] = &[
    17378906935469066835,
    9728131999934438224,
    4019333156237195665,
    13433408475856633780,
    13191726685617072130,
    2655211992512613061,
    13454393854107460697,
    5584487651025935412,
];

/// A drop-down menu's Classic frame is a square border with a hard offset
/// shadow; a flat style draws the rounded frame and its soft shadow instead.
/// Checks the top-left corner of the menu body.
#[test]
fn menu_frame_follows_the_style() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if colors.border == colors.surface {
            continue;
        }
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(240, 160, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let menu = sample_menu();
            let bounds = menu.bounds();
            menu.paint(&surface).unwrap();
            let corner = surface
                .pixel((bounds.x as u32) * factor, (bounds.y as u32) * factor)
                .unwrap();
            if flat {
                assert_ne!(
                    corner,
                    opaque(colors.border),
                    "{} menu corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner,
                    opaque(colors.border),
                    "{} menu corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

fn sample_popup(bounds: Rect) -> slopos_ui::controls::popup::PopUpButton {
    use slopos_ui::controls::popup::PopUpButton;
    let mut popup = PopUpButton::new(1, "Sort");
    popup.set_items(vec!["Name".into(), "Size".into()], Some(0));
    popup.bounds = bounds;
    popup
}

#[test]
fn popup_classic_output_is_unchanged() {
    let _turn = lock();
    let font = Font::system(12.0);
    let hashes = golden_hashes(160, 40, |surface, _| {
        let mut popup = sample_popup(Rect {
            x: 10,
            y: 10,
            width: 120,
            height: 20,
        });
        popup.focused = true;
        popup.paint(surface, &font).unwrap();
    });
    assert_eq!(hashes, POPUP_GOLDEN, "Classic pop-up output changed");
}
const POPUP_GOLDEN: &[u64] = &[
    10002170711806399536,
    3744463537986472831,
    8057826174703350726,
    5568881854453663967,
    8184102490574017742,
    5129481625400999540,
    7231863862829976677,
    14038476413709986799,
];

/// The pop-up button is a button plate, so its outline follows the plate:
/// square in Classic, rounded in a flat style (checked 4px in on the top edge).
#[test]
fn popup_frame_follows_the_style() {
    let _turn = lock();
    let font = Font::system(12.0);
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(160, 40, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            sample_popup(Rect {
                x: 10,
                y: 10,
                width: 120,
                height: 20,
            })
            .paint(&surface, &font)
            .unwrap();
            let edge = surface.pixel(14 * factor, 10 * factor).unwrap();
            if flat {
                assert_ne!(
                    edge,
                    opaque(colors.ink),
                    "{} pop-up corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    edge,
                    opaque(colors.ink),
                    "{} pop-up corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

fn sample_dialog() -> slopos_ui::controls::dialog::Dialog {
    use slopos_ui::controls::dialog::Dialog;
    let mut dialog = Dialog::new(1, "Save", "Save the changes?", &["Cancel", "Save"]);
    dialog.layout((320, 200));
    dialog
}

#[test]
fn dialog_classic_output_is_unchanged() {
    let _turn = lock();
    let hashes = golden_hashes(320, 200, |surface, _| {
        let mut dialog = sample_dialog();
        dialog.paint(surface).unwrap();
    });
    assert_eq!(hashes, DIALOG_GOLDEN, "Classic dialog output changed");
}
const DIALOG_GOLDEN: &[u64] = &[
    5771090690871038975,
    18152051424673661754,
    17533655502415080674,
    7843918366768054677,
    4083154784315618420,
    12245995616756975481,
    2422733699526175433,
    582954208138983239,
];

/// A dialog's Classic frame is a square border with a hard 3px shadow and an
/// inner bevel ring; a flat style draws one rounded frame with a soft shadow.
/// Checks the top-left corner of the dialog body.
#[test]
fn dialog_frame_follows_the_style() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if colors.border == colors.surface {
            continue;
        }
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(320, 200, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let mut dialog = sample_dialog();
            let bounds = dialog.bounds();
            dialog.paint(&surface).unwrap();
            let corner = surface
                .pixel((bounds.x as u32) * factor, (bounds.y as u32) * factor)
                .unwrap();
            if flat {
                assert_ne!(
                    corner,
                    opaque(colors.border),
                    "{} dialog corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner,
                    opaque(colors.border),
                    "{} dialog corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

fn sample_scroll(area: Rect) -> slopos_ui::controls::scroll::ScrollState {
    use slopos_ui::controls::scroll::ScrollState;
    let mut scroll = ScrollState::new(area);
    scroll.set_content(400);
    scroll
}

#[test]
fn scroll_classic_output_is_unchanged() {
    let _turn = lock();
    let hashes = golden_hashes(120, 80, |surface, _| {
        let scroll = sample_scroll(Rect {
            x: 10,
            y: 10,
            width: 60,
            height: 60,
        });
        scroll.paint(surface).unwrap();
    });
    assert_eq!(hashes, SCROLL_GOLDEN, "Classic scroll bar output changed");
}
const SCROLL_GOLDEN: &[u64] = &[
    566210165653552681,
    11225989752155800549,
    8184255362114967901,
    14023240039156236285,
    16557508891125056611,
    5612898047030612085,
    16168689510272948773,
    4634320159026925029,
];

/// The scroll thumb is a box with an outline: square in Classic, rounded in a
/// flat style. Checks the thumb's top-left corner pixel.
#[test]
fn scroll_thumb_follows_the_style() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if colors.border == colors.thumb {
            continue;
        }
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(120, 80, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let scroll = sample_scroll(Rect {
                x: 10,
                y: 10,
                width: 60,
                height: 60,
            });
            let thumb = scroll.thumb().unwrap();
            scroll.paint(&surface).unwrap();
            let corner = surface
                .pixel((thumb.x as u32) * factor, (thumb.y as u32) * factor)
                .unwrap();
            if flat {
                assert_ne!(
                    corner,
                    opaque(colors.border),
                    "{} thumb corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner,
                    opaque(colors.border),
                    "{} thumb corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

fn sample_slider(bounds: Rect) -> slopos_ui::controls::range::Slider {
    use slopos_ui::controls::range::Slider;
    let mut slider = Slider::new(1, "Volume", 0.0, 100.0, 1.0);
    slider.bounds = bounds;
    slider.set_value(40.0);
    slider
}

#[test]
fn slider_classic_output_is_unchanged() {
    let _turn = lock();
    let hashes = golden_hashes(160, 40, |surface, _| {
        let mut slider = sample_slider(Rect {
            x: 10,
            y: 10,
            width: 120,
            height: 20,
        });
        slider.focused = true;
        slider.paint(surface).unwrap();
    });
    assert_eq!(hashes, SLIDER_GOLDEN, "Classic slider output changed");
}
const SLIDER_GOLDEN: &[u64] = &[
    9608297656627735106,
    14380900258945283893,
    15773827682308988492,
    2952612132896714741,
    9498718940842681472,
    17620372940311480133,
    1555444984037592039,
    5357245121265150149,
];

/// The knob is a square outline in Classic and a rounded one in a flat style.
/// Checks the knob's top-left corner pixel.
#[test]
fn slider_knob_follows_the_style() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if colors.border == colors.surface {
            continue;
        }
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(160, 40, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let slider = sample_slider(Rect {
                x: 10,
                y: 10,
                width: 120,
                height: 20,
            });
            let knob = slider.knob_rect();
            slider.paint(&surface).unwrap();
            let corner = surface
                .pixel((knob.x as u32) * factor, (knob.y as u32) * factor)
                .unwrap();
            if flat {
                assert_ne!(
                    corner,
                    opaque(colors.border),
                    "{} knob corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner,
                    opaque(colors.border),
                    "{} knob corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

#[test]
fn checkbox_classic_output_is_unchanged() {
    use slopos_ui::controls::range::Checkbox;
    let _turn = lock();
    let font = Font::system(12.0);
    let hashes = golden_hashes(120, 40, |surface, _| {
        let mut check = Checkbox::new(1, "Mute", true).at(10, 10);
        check.font = font.clone();
        check.focused = true;
        check.paint(surface).unwrap();
    });
    assert_eq!(hashes, CHECKBOX_GOLDEN, "Classic checkbox output changed");
}
const CHECKBOX_GOLDEN: &[u64] = &[
    13773318437610577756,
    14482467299464528476,
    18345845363030019401,
    7664478945322261161,
    16551014748868790414,
    8028960230162728480,
    13088134703399923506,
    8137620837787862929,
];

/// The check box is an outline of its size (12px, at y + 4 in a 20px row):
/// square in Classic, rounded in a flat style. Checks its top-left corner.
#[test]
fn checkbox_box_follows_the_style() {
    use slopos_ui::controls::range::Checkbox;
    let _turn = lock();
    let font = Font::system(12.0);
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if colors.ink == colors.surface {
            continue;
        }
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(120, 40, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let mut check = Checkbox::new(1, "Mute", true).at(10, 10);
            check.font = font.clone();
            check.paint(&surface).unwrap();
            let corner = surface.pixel(10 * factor, 14 * factor).unwrap();
            if flat {
                assert_ne!(
                    corner,
                    opaque(colors.ink),
                    "{} box corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner,
                    opaque(colors.ink),
                    "{} box corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

#[test]
fn progress_bar_classic_output_is_unchanged() {
    use slopos_ui::controls::range::ProgressBar;
    let _turn = lock();
    let hashes = golden_hashes(160, 40, |surface, _| {
        let mut bar = ProgressBar::new(1, "Copying");
        bar.bounds = Rect {
            x: 10,
            y: 10,
            width: 120,
            height: 12,
        };
        bar.fraction = Some(0.4);
        bar.paint(surface).unwrap();
    });
    assert_eq!(
        hashes, PROGRESS_GOLDEN,
        "Classic progress bar output changed"
    );
}
const PROGRESS_GOLDEN: &[u64] = &[
    8122620495389041737,
    7388949680896555461,
    9843310738452907397,
    7520933556232106757,
    17711488057897466917,
    12950493137901508901,
    18412284716284583269,
    4823463396828806853,
];

/// The progress bar's track is its whole rectangle, outlined in `border`:
/// square in Classic, a rounded outline in a flat style. Checks the top-left
/// corner.
#[test]
fn progress_bar_track_follows_the_style() {
    use slopos_ui::controls::range::ProgressBar;
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if colors.border == colors.surface {
            continue;
        }
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(160, 40, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let mut bar = ProgressBar::new(1, "Copying");
            bar.bounds = Rect {
                x: 10,
                y: 10,
                width: 120,
                height: 12,
            };
            bar.fraction = Some(0.4);
            bar.paint(&surface).unwrap();
            let corner = surface.pixel(10 * factor, 10 * factor).unwrap();
            if flat {
                assert_ne!(
                    corner,
                    opaque(colors.border),
                    "{} track corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner,
                    opaque(colors.border),
                    "{} track corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

/// The focus ring is a dotted outline in Classic and a solid outline in a
/// flat style. The ring's top edge, 15px in, is a background pixel between two
/// dots in Classic (the dots sit on even offsets) and a solid `focus` pixel in
/// a flat style.
#[test]
fn focus_ring_follows_the_style() {
    use slopos_ui::controls::button::paint_focus_ring;
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if colors.focus == colors.surface {
            continue;
        }
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(60, 40, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            paint_focus_ring(
                &surface,
                Rect {
                    x: 10,
                    y: 10,
                    width: 30,
                    height: 20,
                },
            )
            .unwrap();
            let edge = surface.pixel(25 * factor, 10 * factor).unwrap();
            if flat {
                assert_eq!(
                    edge,
                    opaque(colors.focus),
                    "{} ring is solid at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    edge,
                    opaque(colors.surface),
                    "{} ring is dotted at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

#[test]
fn focus_ring_classic_output_is_unchanged() {
    use slopos_ui::controls::button::paint_focus_ring;
    let _turn = lock();
    let hashes = golden_hashes(60, 40, |surface, _| {
        paint_focus_ring(
            surface,
            Rect {
                x: 10,
                y: 10,
                width: 30,
                height: 20,
            },
        )
        .unwrap();
    });
    assert_eq!(
        hashes, FOCUS_RING_GOLDEN,
        "Classic focus ring output changed"
    );
}
const FOCUS_RING_GOLDEN: &[u64] = &[
    8628214738125574626,
    4854851060795851477,
    8627912420623903692,
    5775705920764942453,
    2908490975375983200,
    1301181586984788357,
    15500591246120013375,
    16646879282901459301,
];

fn sample_open_with() -> slopos_ui::controls::open_with::OpenWithChooser {
    use slopos_ui::controls::open_with::{OpenWithChooser, OpenWithItem};
    let mut chooser = OpenWithChooser::new(
        1,
        "Open With",
        "notes.txt",
        vec![
            OpenWithItem {
                label: "Text Editor".into(),
                is_default: true,
            },
            OpenWithItem {
                label: "Files".into(),
                is_default: false,
            },
        ],
    );
    chooser.layout((320, 200));
    chooser
}

#[test]
fn open_with_classic_output_is_unchanged() {
    let _turn = lock();
    let hashes = golden_hashes(320, 200, |surface, _| {
        let mut chooser = sample_open_with();
        chooser.paint(surface).unwrap();
    });
    assert_eq!(hashes, OPEN_WITH_GOLDEN, "Classic open-with output changed");
}
const OPEN_WITH_GOLDEN: &[u64] = &[
    5521006347096059197,
    3201069388241365504,
    323690486230239876,
    14106982003386986310,
    5654746889015742650,
    12295188824111505430,
    14060174911494067051,
    1299864520295770476,
];

/// The Open With sheet has the dialog's frame: square with a hard shadow in
/// Classic, one rounded frame with the soft shadow in a flat style.
#[test]
fn open_with_frame_follows_the_style() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if colors.border == colors.surface {
            continue;
        }
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(320, 200, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let mut chooser = sample_open_with();
            let bounds = chooser.bounds();
            chooser.paint(&surface).unwrap();
            let corner = surface
                .pixel((bounds.x as u32) * factor, (bounds.y as u32) * factor)
                .unwrap();
            if flat {
                assert_ne!(
                    corner,
                    opaque(colors.border),
                    "{} sheet corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner,
                    opaque(colors.border),
                    "{} sheet corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

fn sample_file_chooser() -> slopos_ui::controls::file_chooser::FileChooser {
    use slopos_ui::controls::file_chooser::FileChooser;
    // A directory that does not exist lists nothing, so the output is fixed.
    let mut chooser = FileChooser::new(
        1,
        "Open File",
        std::path::Path::new("/slopos-theme-test-no-such-dir"),
        None,
    );
    chooser.layout((320, 200));
    chooser
}

#[test]
fn file_chooser_classic_output_is_unchanged() {
    let _turn = lock();
    let hashes = golden_hashes(320, 200, |surface, _| {
        let mut chooser = sample_file_chooser();
        chooser.paint(surface).unwrap();
    });
    assert_eq!(
        hashes, FILE_CHOOSER_GOLDEN,
        "Classic file chooser output changed"
    );
}
const FILE_CHOOSER_GOLDEN: &[u64] = &[
    3320094906334886953,
    1456239118996161047,
    18147908434165417005,
    14690219625964177268,
    500449903943141779,
    11955838460499766992,
    2336755929071969702,
    11411376930841994192,
];

/// The file chooser sheet has the dialog frame: square with a hard shadow in
/// Classic, one rounded frame with the soft shadow in a flat style.
#[test]
fn file_chooser_frame_follows_the_style() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let colors = palette();
        if colors.border == colors.surface {
            continue;
        }
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(320, 200, Scale::new(factor).unwrap()).unwrap();
            surface.clear(colors.surface).unwrap();
            let mut chooser = sample_file_chooser();
            let bounds = chooser.bounds();
            chooser.paint(&surface).unwrap();
            let corner = surface
                .pixel((bounds.x as u32) * factor, (bounds.y as u32) * factor)
                .unwrap();
            if flat {
                assert_ne!(
                    corner,
                    opaque(colors.border),
                    "{} sheet corner is rounded at {factor}x",
                    theme.name
                );
            } else {
                assert_eq!(
                    corner,
                    opaque(colors.border),
                    "{} sheet corner is square at {factor}x",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

/// Plate sizes come from the style: Classic keeps the extracted sizes, and a
/// flat style makes every plate larger than its Classic size.
#[test]
fn plate_sizes_follow_the_style() {
    let _turn = lock();
    let classic = [
        (ButtonPlateVariant::Regular, (80, 20)),
        (ButtonPlateVariant::Default, (88, 28)),
        (ButtonPlateVariant::Secondary, (80, 16)),
    ];
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let flat = theme.style.surface == slopos_ui::style::Surface::Flat;
        for (variant, (width, height)) in classic {
            let size = variant.dimensions();
            if flat {
                assert!(
                    size.width > width && size.height > height,
                    "{} {variant:?} is larger than Classic: {}x{}",
                    theme.name,
                    size.width,
                    size.height
                );
            } else {
                assert_eq!(
                    (size.width, size.height),
                    (width, height),
                    "{} {variant:?} keeps its Classic size",
                    theme.name
                );
            }
        }
    }
    assert!(activate("Platinum"));
}

/// The menu bar height an app lays its window out with must follow the active
/// style: a Modern theme draws a taller bar, and an app that kept the Classic
/// height would leave the bar and its document overlapping or gapped (#158,
/// no per-app overrides).
#[test]
fn menu_bar_height_follows_the_active_style() {
    let _turn = lock();
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        assert_eq!(
            slopos_ui::controls::menu::menu_bar_height(),
            theme.style.menu_bar_height,
            "{} menu bar height",
            theme.name
        );
    }
    assert!(activate("Modern Dark"));
    assert_eq!(slopos_ui::controls::menu::menu_bar_height(), 28);
    assert!(activate("Platinum"));
    assert_eq!(slopos_ui::controls::menu::menu_bar_height(), 20);
}

/// The parts of an accessibility tree that a style must not change: each
/// node's id, role, name, value and states. Bounds are left out because the
/// geometry differs between styles by design.
fn describe_tree(nodes: &[(u64, accesskit::Node)]) -> Vec<String> {
    nodes
        .iter()
        .map(|(id, node)| {
            format!(
                "{id} role={:?} label={:?} value={:?} disabled={} numeric={:?} toggled={:?}",
                node.role(),
                node.label(),
                node.value(),
                node.is_disabled(),
                node.numeric_value(),
                node.toggled(),
            )
        })
        .collect()
}

/// Builds the tree under every built-in theme and checks it matches the first
/// theme's (Platinum, Classic) tree, so Classic and Modern agree.
fn assert_tree_same_across_styles(what: &str, tree: impl Fn() -> Vec<(u64, accesskit::Node)>) {
    let _turn = lock();
    let mut reference: Option<Vec<String>> = None;
    for theme in builtin_themes() {
        assert!(activate(&theme.name));
        let described = describe_tree(&tree());
        assert!(!described.is_empty(), "{what} has a node");
        match &reference {
            None => reference = Some(described),
            Some(expected) => assert_eq!(&described, expected, "{what} under {}", theme.name),
        }
    }
    assert!(activate("Platinum"));
}

#[test]
fn slider_accessibility_is_the_same_across_styles() {
    use slopos_ui::controls::range::Slider;
    let bounds = Rect {
        x: 10,
        y: 10,
        width: 120,
        height: 20,
    };
    assert_tree_same_across_styles("slider", || {
        let slider: Slider = sample_slider(bounds);
        vec![(1, slider.accessibility_node())]
    });
}

#[test]
fn checkbox_accessibility_is_the_same_across_styles() {
    use slopos_ui::controls::range::Checkbox;
    assert_tree_same_across_styles("checkbox", || {
        let check = Checkbox::new(1, "Mute", true).at(10, 10);
        vec![(1, check.accessibility_node())]
    });
}

#[test]
fn progress_bar_accessibility_is_the_same_across_styles() {
    use slopos_ui::controls::range::ProgressBar;
    assert_tree_same_across_styles("progress bar", || {
        let mut bar = ProgressBar::new(1, "Copying");
        bar.fraction = Some(0.4);
        vec![(1, bar.accessibility_node())]
    });
}

#[test]
fn text_field_accessibility_is_the_same_across_styles() {
    use slopos_ui::controls::text_field::TextField;
    assert_tree_same_across_styles("text field", || {
        let mut field = TextField::new(1, "Name").with_bounds(Rect {
            x: 10,
            y: 10,
            width: 100,
            height: 20,
        });
        field.set_text("Hello");
        vec![(1, field.accessibility_node())]
    });
}

#[test]
fn text_area_accessibility_is_the_same_across_styles() {
    use slopos_ui::controls::text_area::TextArea;
    assert_tree_same_across_styles("text area", || {
        let area = TextArea::new(1, "Notes").with_bounds(Rect {
            x: 10,
            y: 10,
            width: 120,
            height: 60,
        });
        area.accessibility_nodes("first line\nsecond line")
    });
}

#[test]
fn list_accessibility_is_the_same_across_styles() {
    use slopos_ui::controls::list::ListView;
    assert_tree_same_across_styles("list", || {
        let mut list = ListView::new(1, "Files", 18);
        list.set_bounds(Rect {
            x: 10,
            y: 10,
            width: 120,
            height: 80,
        });
        list.set_len(3);
        list.accessibility_nodes(&|index| format!("File {index}"))
    });
}

#[test]
fn table_accessibility_is_the_same_across_styles() {
    assert_tree_same_across_styles("table", || {
        let table = sample_table(Rect {
            x: 10,
            y: 10,
            width: 100,
            height: 60,
        });
        table.accessibility_nodes()
    });
}

#[test]
fn tree_accessibility_is_the_same_across_styles() {
    assert_tree_same_across_styles("tree", || {
        let tree = sample_tree(Rect {
            x: 10,
            y: 10,
            width: 120,
            height: 60,
        });
        tree.accessibility_nodes()
    });
}

#[test]
fn tab_strip_accessibility_is_the_same_across_styles() {
    use slopos_ui::controls::tabs::TabStrip;
    assert_tree_same_across_styles("tab strip", || {
        let mut strip = TabStrip::new(1, &["General", "Display", "Sound"]);
        strip.set_bounds(Rect {
            x: 10,
            y: 10,
            width: 240,
            height: 30,
        });
        strip.accessibility_nodes()
    });
}

#[test]
fn tab_bar_accessibility_is_the_same_across_styles() {
    assert_tree_same_across_styles("tab bar", || {
        let font = Font::system(12.0);
        sample_tab_bar(&font).accessibility_nodes()
    });
}

#[test]
fn menu_accessibility_is_the_same_across_styles() {
    assert_tree_same_across_styles("menu", || sample_menu().accessibility_nodes());
}

#[test]
fn popup_accessibility_is_the_same_across_styles() {
    use slopos_ui::controls::popup::PopUpButton;
    assert_tree_same_across_styles("pop-up button", || {
        let mut popup = PopUpButton::new(1, "Output");
        popup.bounds = Rect {
            x: 10,
            y: 10,
            width: 120,
            height: 24,
        };
        popup.accessibility_nodes()
    });
}

#[test]
fn dialog_accessibility_is_the_same_across_styles() {
    assert_tree_same_across_styles("dialog", || sample_dialog().accessibility_nodes());
}

#[test]
fn open_with_accessibility_is_the_same_across_styles() {
    assert_tree_same_across_styles("open with", || sample_open_with().accessibility_nodes());
}

#[test]
fn file_chooser_accessibility_is_the_same_across_styles() {
    assert_tree_same_across_styles("file chooser", || {
        sample_file_chooser().accessibility_nodes()
    });
}

#[test]
fn scroll_accessibility_is_the_same_across_styles() {
    assert_tree_same_across_styles("scroll bar", || {
        let scroll = sample_scroll(Rect {
            x: 10,
            y: 10,
            width: 60,
            height: 80,
        });
        vec![(1, scroll.accessibility_node())]
    });
}
