#[cfg(test)]
mod border_width_tests;
pub mod button;
pub mod dialog;
pub mod drag;
pub mod file_chooser;
pub mod focus;
pub mod list;
pub mod menu;
pub mod open_with;
pub mod popup;
pub mod range;
pub mod scroll;
pub mod tab_bar;
pub mod table;
pub mod tabs;
pub mod text_area;
pub mod text_field;
pub mod tree;

use crate::foundation::geometry::Rect;

/// AccessKit bounds for a logical rectangle.
pub(crate) fn bounds_of(rect: Rect) -> accesskit::Rect {
    accesskit::Rect {
        x0: f64::from(rect.x),
        y0: f64::from(rect.y),
        x1: f64::from(rect.x) + f64::from(rect.width),
        y1: f64::from(rect.y) + f64::from(rect.height),
    }
}
