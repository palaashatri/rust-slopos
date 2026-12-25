//! The Modern frame shared by every control: a soft shadow, a rounded outline
//! and an inset rounded fill, all read from [`ThemeStyle`]. Classic controls
//! keep their bevels and never call this, so Classic output does not change.
//! Portable: no X11, GTK or D-Bus (AGENTS.md toolkit rule 1).

use crate::foundation::{color::Color, geometry::Rect};
use crate::render::{RasterSurface, RenderError};
use crate::style::ThemeStyle;

/// Paint a flat frame inside `bounds`: the style's shadow (tinted from
/// `outline`), a rounded `outline` of the style's corner radius, and, when
/// `fill` is given, a rounded fill inset by the style's border width.
pub fn paint_flat_frame(
    surface: &RasterSurface,
    bounds: Rect,
    style: &ThemeStyle,
    outline: Color,
    fill: Option<Color>,
) -> Result<(), RenderError> {
    if let Some(shadow) = style.shadow {
        let mut tint = outline;
        tint.alpha = 0x40;
        surface.draw_shadow(
            bounds,
            style.corner_radius,
            shadow.blur,
            shadow.offset_x,
            shadow.offset_y,
            tint,
        )?;
    }
    surface.fill_smooth_rounded_rect(bounds, style.corner_radius, outline)?;
    if let Some(fill) = fill {
        let border = style.border_width;
        let inner = Rect {
            x: bounds.x + border as i32,
            y: bounds.y + border as i32,
            width: bounds.width.saturating_sub(border.saturating_mul(2)),
            height: bounds.height.saturating_sub(border.saturating_mul(2)),
        };
        surface.fill_smooth_rounded_rect(
            inner,
            style.corner_radius.saturating_sub(border),
            fill,
        )?;
    }
    Ok(())
}

/// Strokes the outline of `rect` in `colour`, `width` pixels thick, drawn
/// inwards from the rectangle's edge. A width of 1 is exactly
/// [`RasterSurface::stroke_rect`], which keeps Classic output unchanged; a
/// width of 0 draws nothing. Rings past the middle of a small rectangle are
/// dropped rather than drawn inside out.
pub fn stroke_outline(
    surface: &RasterSurface,
    rect: Rect,
    colour: Color,
    width: u32,
) -> Result<(), RenderError> {
    let smallest = rect.width.min(rect.height);
    for ring in 0..width.min(smallest.div_ceil(2)) {
        let inset = ring as i32;
        let twice = ring * 2;
        surface.stroke_rect(
            Rect {
                x: rect.x + inset,
                y: rect.y + inset,
                width: rect.width - twice,
                height: rect.height - twice,
            },
            colour,
        )?;
    }
    Ok(())
}

/// The frame of an editable field (text field, text area): the content fill,
/// the outline (disabled or enabled), and the focus treatment. Classic draws
/// the square bevel and the inner focus border; a flat style draws the shared
/// rounded frame, with the focus colour as its outline.
pub fn paint_field_frame(
    surface: &RasterSurface,
    bounds: Rect,
    enabled: bool,
    focused: bool,
    fill: Color,
) -> Result<(), RenderError> {
    let colors = crate::theme::palette();
    let style = crate::style::style();
    let outline = if enabled {
        colors.bevel_shadow
    } else {
        colors.ink_disabled
    };
    let focused = focused && enabled;
    if style.surface == crate::style::Surface::Flat {
        let outline = if focused { colors.focus } else { outline };
        return paint_flat_frame(surface, bounds, style, outline, Some(fill));
    }
    surface.fill_rect(bounds, fill)?;
    stroke_outline(surface, bounds, outline, style.border_width)?;
    if focused {
        // Classic keyboard focus: a second, darker inner border.
        surface.stroke_rect(
            Rect {
                x: bounds.x + 1,
                y: bounds.y + 1,
                width: bounds.width.saturating_sub(2),
                height: bounds.height.saturating_sub(2),
            },
            colors.focus,
        )?;
    }
    Ok(())
}
