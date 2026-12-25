use crate::foundation::{
    color::Color,
    geometry::{Rect, Size},
};
use crate::render::{RasterSurface, RenderError};
use crate::style::{Surface, ThemeStyle};
use crate::theme::palette;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonPlateVariant {
    Regular,
    Default,
    Secondary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonPlateState {
    Rest,
    Pressed,
    Disabled,
}

impl ButtonPlateVariant {
    pub const fn dimensions(self) -> Size {
        match self {
            Self::Regular => Size {
                width: 80,
                height: 20,
            },
            Self::Default => Size {
                width: 88,
                height: 28,
            },
            Self::Secondary => Size {
                width: 80,
                height: 16,
            },
        }
    }
}

/// Paint a plate at its extracted Classic size.
pub fn paint_button_plate(
    surface: &RasterSurface,
    origin_x: i32,
    origin_y: i32,
    variant: ButtonPlateVariant,
    state: ButtonPlateState,
) -> Result<(), RenderError> {
    let dimensions = variant.dimensions();
    paint_button_plate_in(
        surface,
        Rect {
            x: origin_x,
            y: origin_y,
            width: dimensions.width,
            height: dimensions.height,
        },
        variant,
        state,
    )
}

/// Paint a plate stretched to `bounds`, keeping the variant's corner and
/// border construction. Used for controls such as calculator keys whose size
/// is set by their layout.
pub fn paint_button_plate_in(
    surface: &RasterSurface,
    bounds: Rect,
    variant: ButtonPlateVariant,
    state: ButtonPlateState,
) -> Result<(), RenderError> {
    let style = crate::style::style();
    if style.surface == Surface::Flat {
        return paint_flat_plate(surface, bounds, state, style);
    }
    let (origin_x, origin_y) = (bounds.x, bounds.y);
    let (width, height, corner_depth) = match variant {
        ButtonPlateVariant::Regular => (bounds.width, bounds.height, 3),
        ButtonPlateVariant::Default => (bounds.width, bounds.height, 6),
        ButtonPlateVariant::Secondary => (bounds.width, bounds.height, 3),
    };
    // The plate reads the palette: the outline is `ink` and the fill `card`,
    // which are black and white in Platinum, so Classic output is unchanged.
    // (`border` is not used: in the Modern themes it is a subtle line colour,
    // too faint to be a pressed plate's fill.)
    let colors = palette();
    let border_color = if state == ButtonPlateState::Disabled {
        colors.border_disabled
    } else {
        colors.ink
    };

    fill_stair_shape(
        surface,
        Rect {
            x: origin_x,
            y: origin_y,
            width,
            height,
        },
        corner_depth,
        border_color,
    )?;

    match variant {
        ButtonPlateVariant::Regular | ButtonPlateVariant::Secondary => {
            if state != ButtonPlateState::Pressed {
                fill_inset_shape(
                    surface,
                    Rect {
                        x: origin_x,
                        y: origin_y,
                        width,
                        height,
                    },
                    1,
                    corner_depth.saturating_sub(1),
                    colors.card,
                )?;
            }
        }
        ButtonPlateVariant::Default => {
            fill_inset_shape(
                surface,
                Rect {
                    x: origin_x,
                    y: origin_y,
                    width,
                    height,
                },
                3,
                3,
                colors.card,
            )?;
            fill_inset_shape(
                surface,
                Rect {
                    x: origin_x,
                    y: origin_y,
                    width,
                    height,
                },
                4,
                3,
                colors.ink,
            )?;
            if state != ButtonPlateState::Pressed {
                fill_inset_shape(
                    surface,
                    Rect {
                        x: origin_x,
                        y: origin_y,
                        width,
                        height,
                    },
                    5,
                    2,
                    colors.card,
                )?;
            }
        }
    }

    Ok(())
}

/// A flat plate from the style: a rounded outline of `ink` (or the disabled
/// outline), a rounded `card` fill inset by the style's border width, and the
/// style's soft shadow beneath. Pressed, the plate is all `ink`. The corner
/// radius and shadow come from [`ThemeStyle`], not from the variant, so every
/// variant of a Modern theme shares one shape.
fn paint_flat_plate(
    surface: &RasterSurface,
    bounds: Rect,
    state: ButtonPlateState,
    style: &ThemeStyle,
) -> Result<(), RenderError> {
    let colors = palette();
    let outline = if state == ButtonPlateState::Disabled {
        colors.border_disabled
    } else {
        colors.ink
    };
    if let Some(shadow) = style.shadow {
        let mut shadow_color = colors.ink;
        shadow_color.alpha = 0x40;
        surface.draw_shadow(
            bounds,
            style.corner_radius,
            shadow.blur,
            shadow.offset_x,
            shadow.offset_y,
            shadow_color,
        )?;
    }
    surface.fill_smooth_rounded_rect(bounds, style.corner_radius, outline)?;
    if state != ButtonPlateState::Pressed {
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
            colors.card,
        )?;
    }
    Ok(())
}

fn fill_inset_shape(
    surface: &RasterSurface,
    shape: Rect,
    inset: u32,
    corner_depth: u32,
    color: Color,
) -> Result<(), RenderError> {
    let inset_twice = inset.checked_mul(2).ok_or(RenderError::GeometryOverflow)?;
    let width = shape
        .width
        .checked_sub(inset_twice)
        .ok_or(RenderError::GeometryOverflow)?;
    let height = shape
        .height
        .checked_sub(inset_twice)
        .ok_or(RenderError::GeometryOverflow)?;
    let inset = i32::try_from(inset).map_err(|_| RenderError::GeometryOverflow)?;
    fill_stair_shape(
        surface,
        Rect {
            x: shape
                .x
                .checked_add(inset)
                .ok_or(RenderError::GeometryOverflow)?,
            y: shape
                .y
                .checked_add(inset)
                .ok_or(RenderError::GeometryOverflow)?,
            width,
            height,
        },
        corner_depth,
        color,
    )
}

fn fill_stair_shape(
    surface: &RasterSurface,
    shape: Rect,
    corner_depth: u32,
    color: Color,
) -> Result<(), RenderError> {
    for row in 0..shape.height {
        let bottom = shape.height - 1 - row;
        let inset = corner_depth
            .saturating_sub(row)
            .max(corner_depth.saturating_sub(bottom));
        let inset_twice = inset.checked_mul(2).ok_or(RenderError::GeometryOverflow)?;
        let row_width = shape
            .width
            .checked_sub(inset_twice)
            .ok_or(RenderError::GeometryOverflow)?;
        let inset = i32::try_from(inset).map_err(|_| RenderError::GeometryOverflow)?;
        surface.fill_rect(
            Rect {
                x: shape
                    .x
                    .checked_add(inset)
                    .ok_or(RenderError::GeometryOverflow)?,
                y: shape
                    .y
                    .checked_add(i32::try_from(row).map_err(|_| RenderError::GeometryOverflow)?)
                    .ok_or(RenderError::GeometryOverflow)?,
                width: row_width,
                height: 1,
            },
            color,
        )?;
    }
    Ok(())
}
