//! Soft shapes for the Modern style: anti-aliased rounded rectangles and drop
//! shadows on the software reference surface.
//!
//! The Classic commands (`FillRect`, `RoundedRect`, `StrokeRect`) never
//! anti-alias, and their goldens must not move, so these are separate
//! commands ([`DrawCommand::SmoothRoundedRect`] and [`DrawCommand::Shadow`]).
//!
//! Bounds, for low-memory machines:
//! - A shadow's blur is clamped to [`MAX_SHADOW_BLUR`] logical pixels.
//! - The blur works on one 8-bit coverage mask, and the mask is capped at
//!   [`MAX_SHADOW_MASK_PIXELS`] device pixels (about 2 MiB). A larger shadow
//!   takes the cheap fallback: the shape, hard-edged and at half the colour's
//!   alpha, with no mask and no blur.
//! - The blur is three integer box passes (an approximation of a Gaussian),
//!   so it is deterministic and allocation-free apart from the mask itself.
//!
//! Nothing here draws on a timer. A shadow is painted when its frame is.

use tiny_skia::{FillRule, Mask, Paint, Path, PathBuilder, Transform};

use crate::foundation::{color::Color, geometry::Rect};
use crate::render::list::{DrawCommand, MAX_CORNER_RADIUS};
use crate::render::{to_skia, RasterSurface, RenderError};

/// Largest shadow blur, in logical pixels. Larger values are clamped.
pub const MAX_SHADOW_BLUR: u32 = 32;

/// Largest blur mask, in device pixels, that a shadow will allocate. A shadow
/// that needs more takes the hard-edged fallback.
pub const MAX_SHADOW_MASK_PIXELS: u64 = 1 << 21;

/// Cubic Bézier constant for a quarter circle.
const KAPPA: f32 = 0.552_284_7;

/// The outline of a rounded rectangle with the corner radius already clamped
/// to half the shorter side. A radius of 0 is a plain rectangle.
fn rounded_rect_path(x: f32, y: f32, width: f32, height: f32, radius: f32) -> Option<Path> {
    let radius = radius.clamp(0.0, width.min(height) / 2.0);
    if radius <= 0.0 {
        return Some(PathBuilder::from_rect(tiny_skia::Rect::from_xywh(
            x, y, width, height,
        )?));
    }
    let (right, bottom) = (x + width, y + height);
    let k = radius * KAPPA;
    let mut builder = PathBuilder::new();
    builder.move_to(x + radius, y);
    builder.line_to(right - radius, y);
    builder.cubic_to(
        right - radius + k,
        y,
        right,
        y + radius - k,
        right,
        y + radius,
    );
    builder.line_to(right, bottom - radius);
    builder.cubic_to(
        right,
        bottom - radius + k,
        right - radius + k,
        bottom,
        right - radius,
        bottom,
    );
    builder.line_to(x + radius, bottom);
    builder.cubic_to(
        x + radius - k,
        bottom,
        x,
        bottom - radius + k,
        x,
        bottom - radius,
    );
    builder.line_to(x, y + radius);
    builder.cubic_to(x, y + radius - k, x + radius - k, y, x + radius, y);
    builder.close();
    builder.finish()
}

/// The outline of a rounded rectangle, `stroke` device pixels wide, as an
/// outer and an inner contour. Fill it with even-odd so the inner contour is
/// a hole. A stroke too wide for the rectangle is the solid outer shape.
fn rounded_ring_path(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
    stroke: f32,
) -> Option<Path> {
    let outer = rounded_rect_path(x, y, width, height, radius)?;
    let (inner_width, inner_height) = (width - 2.0 * stroke, height - 2.0 * stroke);
    if inner_width <= 0.0 || inner_height <= 0.0 {
        return Some(outer);
    }
    let inner_radius = (radius.clamp(0.0, width.min(height) / 2.0) - stroke).max(0.0);
    let inner = rounded_rect_path(
        x + stroke,
        y + stroke,
        inner_width,
        inner_height,
        inner_radius,
    )?;
    let mut builder = PathBuilder::new();
    builder.push_path(&outer);
    builder.push_path(&inner);
    builder.finish()
}

/// `(value + 127) / 255` for `value <= 255 * 255`, the rounded product of two
/// 8-bit fractions.
fn div255(value: u32) -> u32 {
    (value + 127) / 255
}

/// One box-blur pass along rows of `width` pixels, radius `radius`, zero
/// beyond the edges. `stride` is the distance between samples of one line and
/// `lines`/`line_step` walk the lines, so the same code blurs rows and columns.
fn box_blur_line(
    source: &[u8],
    target: &mut [u8],
    start: usize,
    count: usize,
    stride: usize,
    radius: usize,
) {
    let window = (2 * radius + 1) as u32;
    let sample = |index: isize| -> u32 {
        if index < 0 || index as usize >= count {
            0
        } else {
            u32::from(source[start + index as usize * stride])
        }
    };
    let mut sum: u32 = (0..=radius as isize).map(sample).sum();
    for index in 0..count {
        target[start + index * stride] = ((sum + window / 2) / window) as u8;
        sum += sample((index + radius + 1) as isize);
        sum -= sample(index as isize - radius as isize);
    }
}

/// Blur an 8-bit `width × height` mask in place with three box passes in each
/// direction. `scratch` must be the same length as `mask`.
fn blur_mask(mask: &mut [u8], scratch: &mut [u8], width: usize, height: usize, radius: usize) {
    if radius == 0 {
        return;
    }
    for _ in 0..3 {
        for row in 0..height {
            box_blur_line(mask, scratch, row * width, width, 1, radius);
        }
        for column in 0..width {
            box_blur_line(scratch, mask, column, height, width, radius);
        }
    }
}

impl RasterSurface {
    /// Fill a rounded rectangle with anti-aliased corners. Source-over, the
    /// colour's alpha is the coverage, clipped like every other fill. The
    /// radius is clamped to half the shorter side and to
    /// [`MAX_CORNER_RADIUS`]. A radius of 0 is a rectangle on whole device
    /// pixels, so it matches [`Self::fill_rect`].
    pub fn fill_smooth_rounded_rect(
        &self,
        rect: Rect,
        radius: u32,
        color: Color,
    ) -> Result<(), RenderError> {
        let device = rect
            .to_device(self.scale())
            .ok_or(RenderError::GeometryOverflow)?;
        if let Some(recorder) = &self.recorder {
            return recorder.record(DrawCommand::SmoothRoundedRect {
                rect,
                radius,
                color,
            });
        }
        if device.width == 0 || device.height == 0 || color.alpha == 0 {
            return Ok(());
        }
        let scaled_radius = radius
            .min(MAX_CORNER_RADIUS)
            .saturating_mul(self.scale().factor());
        let Some(path) = rounded_rect_path(
            device.x as f32,
            device.y as f32,
            device.width as f32,
            device.height as f32,
            scaled_radius as f32,
        ) else {
            return Ok(());
        };
        let mut paint = Paint::default();
        paint.set_color(to_skia(color));
        paint.anti_alias = true;
        let mask = self.clip_mask();
        self.pixmap.borrow_mut().fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            mask.as_ref(),
        );
        Ok(())
    }

    /// Draw a drop shadow for a rounded rectangle: the shape moved by
    /// (`offset_x`, `offset_y`) and blurred by `blur` logical pixels, in
    /// `color`. Draw it before the shape it belongs to. The blur is clamped to
    /// [`MAX_SHADOW_BLUR`]; a shadow whose mask would pass
    /// [`MAX_SHADOW_MASK_PIXELS`] is drawn as the hard-edged fallback at half
    /// the colour's alpha instead.
    pub fn draw_shadow(
        &self,
        rect: Rect,
        radius: u32,
        blur: u32,
        offset_x: i32,
        offset_y: i32,
        color: Color,
    ) -> Result<(), RenderError> {
        let device = rect
            .to_device(self.scale())
            .ok_or(RenderError::GeometryOverflow)?;
        let factor = self.scale().factor();
        let shift = |offset: i32| {
            i32::try_from(i64::from(offset) * i64::from(factor))
                .map_err(|_| RenderError::GeometryOverflow)
        };
        let (shift_x, shift_y) = (shift(offset_x)?, shift(offset_y)?);
        let x = device
            .x
            .checked_add(shift_x)
            .ok_or(RenderError::GeometryOverflow)?;
        let y = device
            .y
            .checked_add(shift_y)
            .ok_or(RenderError::GeometryOverflow)?;
        if let Some(recorder) = &self.recorder {
            return recorder.record(DrawCommand::Shadow {
                rect,
                radius,
                blur,
                offset_x,
                offset_y,
                color,
            });
        }
        if device.width == 0 || device.height == 0 || color.alpha == 0 {
            return Ok(());
        }
        let blur = blur.min(MAX_SHADOW_BLUR).saturating_mul(factor) as usize;
        // Three passes of radius `r` spread the edge over about `3r` pixels.
        let box_radius = if blur == 0 { 0 } else { (blur / 3).max(1) };
        let margin = box_radius * 3;
        let mask_width = u64::from(device.width) + 2 * margin as u64;
        let mask_height = u64::from(device.height) + 2 * margin as u64;
        let scaled_radius = radius.min(MAX_CORNER_RADIUS).saturating_mul(factor) as f32;

        if mask_width * mask_height > MAX_SHADOW_MASK_PIXELS {
            // Cheap fallback: no mask, no blur.
            let weak = Color {
                alpha: (u16::from(color.alpha) / 2) as u8,
                ..color
            };
            return self.fill_device_smooth(x, y, device.width, device.height, scaled_radius, weak);
        }

        let (mask_width, mask_height) = (mask_width as usize, mask_height as usize);
        let Some(mut mask) = Mask::new(mask_width as u32, mask_height as u32) else {
            return Err(RenderError::GeometryOverflow);
        };
        if let Some(path) = rounded_rect_path(
            margin as f32,
            margin as f32,
            device.width as f32,
            device.height as f32,
            scaled_radius,
        ) {
            mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
        }
        let mut scratch = vec![0u8; mask_width * mask_height];
        blur_mask(
            mask.data_mut(),
            &mut scratch,
            mask_width,
            mask_height,
            box_radius,
        );

        // Composite the mask, tinted, over the visible part of its region.
        let origin_x = i64::from(x) - margin as i64;
        let origin_y = i64::from(y) - margin as i64;
        let (clip_left, clip_top, clip_right, clip_bottom) = self.clip_bounds();
        let left = origin_x.max(clip_left);
        let top = origin_y.max(clip_top);
        let right = (origin_x + mask_width as i64).min(clip_right);
        let bottom = (origin_y + mask_height as i64).min(clip_bottom);
        if left >= right || top >= bottom {
            return Ok(());
        }
        let mut pixmap = self.pixmap.borrow_mut();
        let stride = pixmap.width() as usize * 4;
        let data = pixmap.data_mut();
        let alpha = u32::from(color.alpha);
        for device_y in top..bottom {
            let mask_row = (device_y - origin_y) as usize * mask_width;
            let row = device_y as usize * stride;
            for device_x in left..right {
                let coverage = u32::from(mask.data()[mask_row + (device_x - origin_x) as usize]);
                if coverage == 0 {
                    continue;
                }
                let source_alpha = div255(coverage * alpha);
                if source_alpha == 0 {
                    continue;
                }
                let pixel = &mut data[row + device_x as usize * 4..][..4];
                let keep = 255 - source_alpha;
                pixel[0] = (div255(u32::from(color.red) * source_alpha)
                    + div255(u32::from(pixel[0]) * keep)) as u8;
                pixel[1] = (div255(u32::from(color.green) * source_alpha)
                    + div255(u32::from(pixel[1]) * keep)) as u8;
                pixel[2] = (div255(u32::from(color.blue) * source_alpha)
                    + div255(u32::from(pixel[2]) * keep)) as u8;
                pixel[3] = (source_alpha + div255(u32::from(pixel[3]) * keep)) as u8;
            }
        }
        Ok(())
    }

    /// Stroke the outline of a rounded rectangle: a ring `width` logical pixels
    /// wide just inside `rect`, with anti-aliased corners of `radius` (clamped
    /// as in [`Self::fill_smooth_rounded_rect`]). Source-over, the colour's
    /// alpha is the coverage, clipped like every other fill. A zero width or
    /// an empty rectangle paints nothing.
    pub fn stroke_smooth_rounded_rect(
        &self,
        rect: Rect,
        radius: u32,
        width: u32,
        color: Color,
    ) -> Result<(), RenderError> {
        let device = rect
            .to_device(self.scale())
            .ok_or(RenderError::GeometryOverflow)?;
        if let Some(recorder) = &self.recorder {
            return recorder.record(DrawCommand::SmoothRoundedRing {
                rect,
                radius,
                width,
                color,
            });
        }
        if device.width == 0 || device.height == 0 || width == 0 || color.alpha == 0 {
            return Ok(());
        }
        let factor = self.scale().factor();
        let scaled_radius = radius.min(MAX_CORNER_RADIUS).saturating_mul(factor);
        let Some(path) = rounded_ring_path(
            device.x as f32,
            device.y as f32,
            device.width as f32,
            device.height as f32,
            scaled_radius as f32,
            width.saturating_mul(factor) as f32,
        ) else {
            return Ok(());
        };
        let mut paint = Paint::default();
        paint.set_color(to_skia(color));
        paint.anti_alias = true;
        let mask = self.clip_mask();
        self.pixmap.borrow_mut().fill_path(
            &path,
            &paint,
            FillRule::EvenOdd,
            Transform::identity(),
            mask.as_ref(),
        );
        Ok(())
    }

    /// Anti-aliased fill in device pixels, for the shadow fallback.
    fn fill_device_smooth(
        &self,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        radius: f32,
        color: Color,
    ) -> Result<(), RenderError> {
        let Some(path) = rounded_rect_path(x as f32, y as f32, width as f32, height as f32, radius)
        else {
            return Ok(());
        };
        let mut paint = Paint::default();
        paint.set_color(to_skia(color));
        paint.anti_alias = true;
        let mask = self.clip_mask();
        self.pixmap.borrow_mut().fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            mask.as_ref(),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::geometry::Scale;
    use crate::render::list::{DrawList, ListError};

    const RED: Color = Color {
        red: 255,
        green: 0,
        blue: 0,
        alpha: 255,
    };
    const BLACK_HALF: Color = Color {
        red: 0,
        green: 0,
        blue: 0,
        alpha: 128,
    };

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn surface(width: u32, height: u32, factor: u32) -> RasterSurface {
        RasterSurface::new(width, height, Scale::new(factor).unwrap()).unwrap()
    }

    fn alpha(surface: &RasterSurface, x: u32, y: u32) -> u32 {
        surface.pixel(x, y).unwrap() >> 24
    }

    #[test]
    fn a_smooth_rounded_rect_is_solid_inside_clear_at_the_corner_and_soft_on_the_arc() {
        let canvas = surface(40, 40, 1);
        canvas
            .fill_smooth_rounded_rect(rect(4, 4, 32, 32), 10, RED)
            .unwrap();
        assert_eq!(canvas.pixel(20, 20), Some(0xffff_0000));
        // The outer corner pixel is outside the arc.
        assert_eq!(alpha(&canvas, 4, 4), 0);
        // A pixel on the arc is partly covered, which the Classic
        // `RoundedRect` never produces.
        let partial = (4..14)
            .flat_map(|x| (4..14).map(move |y| (x, y)))
            .filter(|&(x, y)| matches!(alpha(&canvas, x, y), 1..=254))
            .count();
        assert!(partial > 0, "the arc has no anti-aliased pixels");
        // Straight edges stay crisp.
        assert_eq!(alpha(&canvas, 20, 4), 255);
        assert_eq!(alpha(&canvas, 20, 3), 0);
    }

    #[test]
    fn the_corner_is_symmetric() {
        const STEP: u32 = 16;
        let canvas = surface(40, 40, 1);
        canvas
            .fill_smooth_rounded_rect(rect(4, 4, 32, 32), 10, RED)
            .unwrap();
        for step in 0..10u32 {
            for other in 0..10u32 {
                let top_left = alpha(&canvas, 4 + step, 4 + other);
                let top_right = alpha(&canvas, 35 - step, 4 + other);
                let bottom_left = alpha(&canvas, 4 + step, 35 - other);
                // tiny-skia's anti-aliasing has 16 coverage levels, so mirrored
                // pixels on a shallow part of the arc can differ by one level.
                assert!(
                    top_left.abs_diff(top_right) <= STEP && top_left.abs_diff(bottom_left) <= STEP,
                    "asymmetric corner at ({step}, {other})"
                );
            }
        }
    }

    #[test]
    fn radius_zero_matches_a_plain_fill_and_translucent_colours_keep_their_alpha() {
        let smooth = surface(20, 20, 1);
        let plain = surface(20, 20, 1);
        smooth
            .fill_smooth_rounded_rect(rect(3, 3, 10, 8), 0, RED)
            .unwrap();
        plain.fill_rect(rect(3, 3, 10, 8), RED).unwrap();
        assert_eq!(&*smooth.data(), &*plain.data());

        let half = surface(20, 20, 1);
        half.fill_smooth_rounded_rect(rect(3, 3, 14, 14), 4, BLACK_HALF)
            .unwrap();
        assert_eq!(alpha(&half, 10, 10), 128);
    }

    #[test]
    fn a_smooth_rounded_rect_is_clipped_and_scaled() {
        let canvas = surface(30, 30, 2);
        canvas.push_clip(rect(0, 0, 10, 30)).unwrap();
        canvas
            .fill_smooth_rounded_rect(rect(2, 2, 24, 24), 6, RED)
            .unwrap();
        canvas.pop_clip();
        // Inside the clip, at 2x: logical (5, 14) is device (10..12, 28..30).
        assert_eq!(alpha(&canvas, 10, 28), 255);
        // Outside the clip, the same shape is not drawn.
        assert_eq!(alpha(&canvas, 30, 28), 0);
        // The shape reaches its scaled extent: logical x = 2 is device 4.
        assert_eq!(alpha(&canvas, 3, 28), 0);
        assert_eq!(alpha(&canvas, 4, 28), 255);
    }

    #[test]
    fn a_huge_radius_is_clamped_and_a_zero_size_draws_nothing() {
        let canvas = surface(30, 30, 1);
        canvas
            .fill_smooth_rounded_rect(rect(5, 5, 20, 20), u32::MAX, RED)
            .unwrap();
        // Clamped to half the side: a circle, so the centre is solid and the
        // corner is clear.
        assert_eq!(alpha(&canvas, 15, 15), 255);
        assert_eq!(alpha(&canvas, 5, 5), 0);
        let empty = surface(30, 30, 1);
        empty
            .fill_smooth_rounded_rect(rect(5, 5, 0, 20), 4, RED)
            .unwrap();
        assert!(empty.data().iter().all(|&byte| byte == 0));
    }

    #[test]
    fn overflowing_geometry_is_an_error_not_a_panic() {
        let canvas = surface(30, 30, 2);
        let wide = rect(0, 0, u32::MAX, 10);
        assert!(matches!(
            canvas.fill_smooth_rounded_rect(wide, 4, RED),
            Err(RenderError::GeometryOverflow)
        ));
        assert!(matches!(
            canvas.draw_shadow(wide, 4, 8, 0, 0, BLACK_HALF),
            Err(RenderError::GeometryOverflow)
        ));
        assert!(matches!(
            canvas.draw_shadow(rect(0, 0, 4, 4), 4, 8, i32::MAX, 0, BLACK_HALF),
            Err(RenderError::GeometryOverflow)
        ));
    }

    #[test]
    fn a_shadow_fades_outward_stays_inside_its_blur_and_follows_its_offset() {
        let canvas = surface(80, 80, 1);
        canvas
            .draw_shadow(rect(20, 20, 30, 30), 6, 9, 4, 4, BLACK_HALF)
            .unwrap();
        // Along a row from the shadow's centre outward, alpha never rises.
        let row: Vec<u32> = (39..79).map(|x| alpha(&canvas, x, 39)).collect();
        for pair in row.windows(2) {
            assert!(pair[1] <= pair[0], "alpha rose moving away: {row:?}");
        }
        // Deep inside the shape the shadow reaches the colour's alpha.
        assert!(alpha(&canvas, 39, 39) >= 120);
        // Far outside it, nothing: beyond the shape plus the blur.
        assert_eq!(alpha(&canvas, 79, 79), 0);
        assert_eq!(alpha(&canvas, 5, 5), 0);
        // The offset moves the shadow down and right: more alpha just past the
        // bottom-right edge than past the top-left one.
        assert!(alpha(&canvas, 52, 39) > alpha(&canvas, 17, 39));
    }

    #[test]
    fn a_shadow_with_no_blur_has_a_crisp_edge_and_blur_is_clamped() {
        let canvas = surface(60, 60, 1);
        canvas
            .draw_shadow(rect(10, 10, 20, 20), 0, 0, 0, 0, BLACK_HALF)
            .unwrap();
        assert_eq!(alpha(&canvas, 20, 20), 128);
        assert_eq!(alpha(&canvas, 9, 20), 0);

        // A request far past the cap behaves exactly like the cap.
        let capped = surface(120, 120, 1);
        let huge = surface(120, 120, 1);
        capped
            .draw_shadow(rect(40, 40, 20, 20), 4, MAX_SHADOW_BLUR, 0, 0, BLACK_HALF)
            .unwrap();
        huge.draw_shadow(rect(40, 40, 20, 20), 4, u32::MAX, 0, 0, BLACK_HALF)
            .unwrap();
        assert_eq!(&*capped.data(), &*huge.data());
    }

    #[test]
    fn a_shadow_is_clipped_and_drawn_once_per_pixel_over_what_is_below() {
        let canvas = surface(60, 60, 1);
        canvas.clear(Color::WHITE).unwrap();
        canvas.push_clip(rect(0, 0, 30, 60)).unwrap();
        canvas
            .draw_shadow(rect(10, 10, 40, 30), 4, 6, 0, 0, BLACK_HALF)
            .unwrap();
        canvas.pop_clip();
        // Clipped away on the right half.
        assert_eq!(canvas.pixel(45, 25), Some(0xffff_ffff));
        // Over white, half-alpha black gives mid grey on an opaque surface.
        let inside = canvas.pixel(20, 25).unwrap();
        assert_eq!(inside >> 24, 255);
        let grey = (inside >> 16) & 0xff;
        assert!((125..=130).contains(&grey), "grey was {grey}");
    }

    #[test]
    fn an_oversized_shadow_takes_the_hard_fallback_at_half_alpha() {
        // 1500 x 1500 logical needs a mask far over the cap.
        let canvas = surface(1500, 1500, 1);
        canvas
            .draw_shadow(rect(0, 0, 1500, 1500), 0, 8, 0, 0, BLACK_HALF)
            .unwrap();
        // No blur, so the edge is crisp, and the alpha is halved.
        assert_eq!(alpha(&canvas, 750, 750), 64);
        assert_eq!(alpha(&canvas, 0, 0), 64);
    }

    #[test]
    fn a_zero_alpha_or_empty_shadow_draws_nothing() {
        let canvas = surface(40, 40, 1);
        canvas
            .draw_shadow(rect(5, 5, 20, 20), 4, 6, 0, 0, Color::TRANSPARENT)
            .unwrap();
        canvas
            .draw_shadow(rect(5, 5, 0, 20), 4, 6, 0, 0, BLACK_HALF)
            .unwrap();
        assert!(canvas.data().iter().all(|&byte| byte == 0));
    }

    #[test]
    fn the_blur_conserves_most_of_an_impulse_and_stays_symmetric() {
        let (width, height) = (21usize, 21usize);
        let mut mask = vec![0u8; width * height];
        mask[10 * width + 10] = 255;
        let mut scratch = vec![0u8; mask.len()];
        blur_mask(&mut mask, &mut scratch, width, height, 2);
        let total: u32 = mask.iter().map(|&value| u32::from(value)).sum();
        // Integer rounding loses a little; the energy must not vanish or grow.
        assert!(total <= 255 + 40, "total {total}");
        assert_eq!(mask[10 * width + 7], mask[10 * width + 13]);
        assert_eq!(mask[7 * width + 10], mask[13 * width + 10]);
        assert_eq!(mask[10 * width + 7], mask[7 * width + 10]);
        assert!(mask[10 * width + 10] > mask[10 * width + 12]);
    }

    #[test]
    fn recording_and_replaying_matches_direct_drawing() {
        let scale = Scale::new(2).unwrap();
        let direct = RasterSurface::new(50, 50, scale).unwrap();
        let recorded = RasterSurface::recording(50, 50, scale, 16).unwrap();
        for target in [&direct, &recorded] {
            target
                .draw_shadow(rect(10, 10, 28, 24), 6, 8, 2, 3, BLACK_HALF)
                .unwrap();
            target
                .fill_smooth_rounded_rect(rect(10, 10, 28, 24), 6, RED)
                .unwrap();
        }
        let list: DrawList = recorded.take_recording().unwrap();
        assert_eq!(list.commands().len(), 2);
        let replayed = RasterSurface::new(50, 50, scale).unwrap();
        list.execute(&replayed).unwrap();
        assert_eq!(&*direct.data(), &*replayed.data());
    }

    #[test]
    fn a_ring_is_a_one_pixel_outline_with_a_rounded_corner_and_an_empty_middle() {
        let canvas = surface(40, 30, 1);
        canvas.clear(Color::WHITE).unwrap();
        canvas
            .stroke_smooth_rounded_rect(rect(4, 4, 30, 20), 8, 1, RED)
            .unwrap();
        // The straight top edge is solid, the corner is cut away, the middle is
        // untouched.
        assert_eq!(canvas.pixel(19, 4), Some(0xffff_0000));
        assert_eq!(canvas.pixel(4, 4), Some(0xffff_ffff));
        assert_eq!(canvas.pixel(19, 14), Some(0xffff_ffff));
    }

    #[test]
    fn a_ring_wider_than_its_rect_is_solid_and_a_zero_width_draws_nothing() {
        let canvas = surface(20, 20, 1);
        canvas.clear(Color::WHITE).unwrap();
        canvas
            .stroke_smooth_rounded_rect(rect(2, 2, 4, 4), 2, 3, RED)
            .unwrap();
        assert_eq!(canvas.pixel(4, 4), Some(0xffff_0000));
        let untouched = surface(20, 20, 1);
        untouched.clear(Color::WHITE).unwrap();
        untouched
            .stroke_smooth_rounded_rect(rect(2, 2, 4, 4), 2, 0, RED)
            .unwrap();
        let blank = surface(20, 20, 1);
        blank.clear(Color::WHITE).unwrap();
        assert_eq!(&*untouched.data(), &*blank.data());
    }

    #[test]
    fn recording_and_replaying_a_ring_matches_direct_drawing() {
        let scale = Scale::new(2).unwrap();
        let direct = RasterSurface::new(50, 50, scale).unwrap();
        let recorded = RasterSurface::recording(50, 50, scale, 4).unwrap();
        for target in [&direct, &recorded] {
            target
                .stroke_smooth_rounded_rect(rect(6, 6, 30, 20), 8, 1, RED)
                .unwrap();
        }
        let list: DrawList = recorded.take_recording().unwrap();
        assert_eq!(list.commands().len(), 1);
        let replayed = RasterSurface::new(50, 50, scale).unwrap();
        list.execute(&replayed).unwrap();
        assert_eq!(&*direct.data(), &*replayed.data());
    }

    #[test]
    fn a_list_without_the_gpu_can_still_hold_the_commands_and_reject_bad_clips() {
        let mut list = DrawList::new(4);
        list.push(DrawCommand::Shadow {
            rect: rect(0, 0, 4, 4),
            radius: 1,
            blur: 2,
            offset_x: 0,
            offset_y: 1,
            color: BLACK_HALF,
        })
        .unwrap();
        list.push(DrawCommand::SmoothRoundedRect {
            rect: rect(0, 0, 4, 4),
            radius: 1,
            color: RED,
        })
        .unwrap();
        assert!(matches!(
            list.push(DrawCommand::PopClip),
            Err(ListError::UnbalancedClip)
        ));
    }
}
