//! Every Classic outline is drawn with the style's `border_width`, not a fixed
//! 1px stroke. Each test paints one control twice, once with the built-in
//! Classic style (1px) and once with a Classic style whose border is 2px, then
//! measures the run of outline-coloured pixels along one row. A 2px style must
//! give a 2px run. Modern and flat outlines already read the width through
//! `paint_flat_frame`, and the 1px goldens pin Classic at width 1.

use crate::controls::dialog::Dialog;
use crate::controls::file_chooser::FileChooser;
use crate::controls::list::ListView;
use crate::controls::menu::{Menu, MenuItem};
use crate::controls::open_with::{OpenWithChooser, OpenWithItem};
use crate::controls::range::{Checkbox, ProgressBar, Slider};
use crate::controls::scroll::ScrollState;
use crate::controls::table::{TableColumn, TableView};
use crate::controls::tabs::TabStrip;
use crate::controls::text_area::TextArea;
use crate::controls::text_field::TextField;
use crate::controls::tree::{TreeNode, TreeView};
use crate::foundation::color::Color;
use crate::foundation::geometry::{Rect, Scale};
use crate::render::RasterSurface;
use crate::style::{with_style_override, ThemeStyle, CLASSIC};
use crate::text::Font;
use crate::theme::palette;

/// Classic in every respect except a 2px outline.
static TWO_PX_CLASSIC: ThemeStyle = ThemeStyle {
    border_width: 2,
    ..CLASSIC
};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 200;

fn argb(colour: Color) -> u32 {
    0xff00_0000
        | u32::from(colour.red) << 16
        | u32::from(colour.green) << 8
        | u32::from(colour.blue)
}

/// Paints `paint` on a fresh surface while `style` is the active style.
fn render(style: &'static ThemeStyle, paint: &mut dyn FnMut(&RasterSurface)) -> RasterSurface {
    let surface = RasterSurface::new(WIDTH, HEIGHT, Scale::new(1).unwrap()).unwrap();
    surface.clear(palette().surface).unwrap();
    with_style_override(style, || paint(&surface));
    surface
}

fn pixel_at(surface: &RasterSurface, x: i32, y: i32) -> Option<u32> {
    surface.pixel(u32::try_from(x).ok()?, u32::try_from(y).ok()?)
}

/// Finds the first pixel of `colour` on row `y`, moving from `from_x` by
/// `step`, then counts how many consecutive pixels in that direction share it.
/// Panics if the colour does not appear on the row: the outline is missing.
fn outline_run(surface: &RasterSurface, from_x: i32, y: i32, step: i32, colour: Color) -> u32 {
    let want = Some(argb(colour));
    let mut x = from_x;
    let mut found = None;
    while (0..WIDTH as i32).contains(&x) {
        if pixel_at(surface, x, y) == want {
            found = Some(x);
            break;
        }
        x += step;
    }
    let Some(first) = found else {
        panic!("no outline pixel on row {y} from x={from_x}");
    };
    let mut run = 0;
    let mut x = first;
    while pixel_at(surface, x, y) == want {
        run += 1;
        x += step;
    }
    run
}

/// Asserts the outline is 1px in Classic and 2px when the style's border is 2.
fn assert_outline_follows_border_width(
    what: &str,
    paint: &mut dyn FnMut(&RasterSurface),
    from_x: i32,
    y: i32,
    step: i32,
    colour: Color,
) {
    let one = render(&CLASSIC, paint);
    let two = render(&TWO_PX_CLASSIC, paint);
    assert_eq!(
        outline_run(&one, from_x, y, step, colour),
        1,
        "{what}: a 1px Classic outline"
    );
    assert_eq!(
        outline_run(&two, from_x, y, step, colour),
        2,
        "{what}: a 2px outline when the style's border_width is 2"
    );
}

#[test]
fn slider_knob_outline_follows_border_width() {
    let mut slider = Slider::new(1, "Volume", 0.0, 100.0, 1.0);
    slider.bounds = Rect {
        x: 10,
        y: 10,
        width: 120,
        height: 20,
    };
    slider.set_value(40.0);
    let knob = slider.knob_rect();
    assert_outline_follows_border_width(
        "slider knob",
        &mut |s| slider.paint(s).unwrap(),
        knob.x - 2,
        knob.y + knob.height as i32 / 2,
        1,
        palette().border,
    );
}

#[test]
fn slider_track_outline_follows_border_width() {
    let mut slider = Slider::new(1, "Volume", 0.0, 100.0, 1.0);
    slider.bounds = Rect {
        x: 10,
        y: 10,
        width: 120,
        height: 20,
    };
    slider.set_value(40.0);
    // The track is 4px tall (rows 18..22) and runs to x = 123. Any row through
    // it crosses the horizontal edges of the outline, so this checks the
    // second ring at the right end instead: column 122, row 20, is inside the
    // track's right edge. The thumb fill ends well before it at 40%.
    let paint = |s: &RasterSurface| slider.paint(s).unwrap();
    let one = render(&CLASSIC, &mut |s| paint(s));
    let two = render(&TWO_PX_CLASSIC, &mut |s| paint(s));
    let outline = Some(argb(palette().bevel_shadow));
    assert_ne!(
        pixel_at(&one, 122, 20),
        outline,
        "1px: the track's second ring is not drawn"
    );
    assert_eq!(pixel_at(&two, 123, 20), outline, "2px: the outer ring");
    assert_eq!(
        pixel_at(&two, 122, 20),
        outline,
        "2px: the second ring is drawn"
    );
}

#[test]
fn checkbox_box_outline_follows_border_width() {
    let mut check = Checkbox::new(1, "Mute", false);
    check.bounds = Rect {
        x: 10,
        y: 10,
        width: 100,
        height: 20,
    };
    // The 12px box is centred vertically: rows 14..26, so row 20 crosses it.
    assert_outline_follows_border_width(
        "checkbox box",
        &mut |s| check.paint(s).unwrap(),
        8,
        20,
        1,
        palette().ink,
    );
}

#[test]
fn progress_bar_outline_follows_border_width() {
    let mut bar = ProgressBar::new(1, "Copying");
    bar.bounds = Rect {
        x: 10,
        y: 10,
        width: 120,
        height: 12,
    };
    bar.fraction = Some(0.4);
    assert_outline_follows_border_width(
        "progress bar",
        &mut |s| bar.paint(s).unwrap(),
        8,
        16,
        1,
        palette().border,
    );
}

#[test]
fn tab_outline_follows_border_width() {
    let font = Font::system(12.0);
    let mut tabs = TabStrip::new(1, &["General", "Display", "Sound"]);
    tabs.set_bounds(Rect {
        x: 10,
        y: 10,
        width: 280,
        height: 30,
    });
    // Tabs sit edge to edge, so the first tab's left edge is the only outline
    // on its row that is not shared with a neighbour.
    let first = tabs.tab_rect(0).expect("the first tab has a rectangle");
    assert_outline_follows_border_width(
        "tab",
        &mut |s| tabs.paint(s, &font).unwrap(),
        first.x - 2,
        first.y + first.height as i32 / 2,
        1,
        palette().bevel_shadow,
    );
}

#[test]
fn text_field_outline_follows_border_width() {
    let mut field = TextField::new(1, "Name");
    field.bounds = Rect {
        x: 10,
        y: 10,
        width: 100,
        height: 20,
    };
    assert_outline_follows_border_width(
        "text field",
        &mut |s| field.paint(s).unwrap(),
        8,
        20,
        1,
        palette().bevel_shadow,
    );
}

#[test]
fn text_area_outline_follows_border_width() {
    let mut area = TextArea::new(1, "Notes").with_bounds(Rect {
        x: 10,
        y: 10,
        width: 120,
        height: 60,
    });
    assert_outline_follows_border_width(
        "text area",
        &mut |s| area.paint(s, "").unwrap(),
        8,
        40,
        1,
        palette().bevel_shadow,
    );
}

#[test]
fn list_frame_outline_follows_border_width() {
    let mut list = ListView::new(1, "Files", 18);
    list.set_bounds(Rect {
        x: 10,
        y: 10,
        width: 120,
        height: 80,
    });
    assert_outline_follows_border_width(
        "list frame",
        &mut |s| list.paint(s, |_, _, _, _| Ok(())).unwrap(),
        8,
        50,
        1,
        palette().bevel_shadow,
    );
}

#[test]
fn table_header_cell_outline_follows_border_width() {
    let font = Font::system(12.0);
    let mut table = TableView::new(1, "Processes", 18);
    table.set_bounds(Rect {
        x: 10,
        y: 10,
        width: 100,
        height: 60,
    });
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
    let first = table
        .column_rect(0)
        .expect("the first column has a rectangle");
    assert_outline_follows_border_width(
        "table header cell",
        &mut |s| table.paint(s, &font).unwrap(),
        first.x - 2,
        first.y + first.height as i32 / 2,
        1,
        palette().bevel_shadow,
    );
}

#[test]
fn tree_disclosure_outline_follows_border_width() {
    let mut tree = TreeView::new(1, "Folders", 18);
    tree.set_bounds(Rect {
        x: 10,
        y: 10,
        width: 120,
        height: 60,
    });
    tree.set_roots(vec![TreeNode {
        key: 1,
        label: "Documents".into(),
        children: vec![TreeNode {
            key: 2,
            label: "Work".into(),
            children: Vec::new(),
        }],
    }]);
    // The first row is 18px tall from y = 10: its disclosure box is centred on
    // row 19. The disclosure is the first `ink_secondary` pixel on that row.
    assert_outline_follows_border_width(
        "tree disclosure",
        &mut |s| tree.paint(s, |_, _, _, _| Ok(())).unwrap(),
        0,
        19,
        1,
        palette().ink_secondary,
    );
}

#[test]
fn scroll_thumb_outline_follows_border_width() {
    let mut scroll = ScrollState::new(Rect {
        x: 10,
        y: 10,
        width: 60,
        height: 80,
    });
    scroll.set_content(400);
    let thumb = scroll
        .thumb()
        .expect("content taller than the area has a thumb");
    assert_outline_follows_border_width(
        "scroll thumb",
        &mut |s| scroll.paint(s).unwrap(),
        thumb.x - 2,
        thumb.y + thumb.height as i32 / 2,
        1,
        palette().border,
    );
}

#[test]
fn menu_frame_outline_follows_border_width() {
    let mut menu = Menu::new(1, vec![MenuItem::new("New"), MenuItem::new("Open")]);
    menu.open_at(10, 10, (240, 160));
    // The menu opens at (10, 10); its frame is the first border pixel on row 30.
    assert_outline_follows_border_width(
        "menu frame",
        &mut |s| menu.paint(s).unwrap(),
        0,
        30,
        1,
        palette().border,
    );
}

#[test]
fn dialog_frame_outline_follows_border_width() {
    let mut dialog = Dialog::new(1, "Save", "Save the changes?", &["Cancel", "Save"]);
    dialog.layout((WIDTH, HEIGHT));
    assert_outline_follows_border_width(
        "dialog frame",
        &mut |s| dialog.paint(s).unwrap(),
        0,
        HEIGHT as i32 / 2,
        1,
        palette().border,
    );
}

#[test]
fn open_with_frame_outline_follows_border_width() {
    let mut chooser = OpenWithChooser::new(
        1,
        "Open With",
        "notes.txt",
        vec![OpenWithItem {
            label: "Text Editor".into(),
            is_default: true,
        }],
    );
    chooser.layout((WIDTH, HEIGHT));
    assert_outline_follows_border_width(
        "open with frame",
        &mut |s| chooser.paint(s).unwrap(),
        0,
        HEIGHT as i32 / 2,
        1,
        palette().border,
    );
}

#[test]
fn file_chooser_frame_outline_follows_border_width() {
    let mut chooser = FileChooser::new(
        1,
        "Open File",
        std::path::Path::new("/slopos-border-width-no-such-dir"),
        None,
    );
    chooser.layout((WIDTH, HEIGHT));
    assert_outline_follows_border_width(
        "file chooser frame",
        &mut |s| chooser.paint(s).unwrap(),
        0,
        HEIGHT as i32 / 2,
        1,
        palette().border,
    );
}
