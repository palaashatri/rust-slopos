//! Pixel-exact software rendering for SLOPOS components.
//!
//! A [`RasterSurface`] is a premultiplied RGBA pixel buffer addressed in
//! *logical* pixels. Its integer [`Scale`] maps every logical pixel to an exact
//! `scale × scale` block of device pixels, so Classic geometry stays exact at
//! 1× and 2×. Rectangles are half-open and never anti-aliased.

use std::cell::{Ref, RefCell};

use tiny_skia::{
    FillRule, FilterQuality, IntSize, Mask, Paint, PathBuilder, Pixmap, PixmapPaint, Transform,
};

use crate::foundation::{
    color::Color,
    geometry::{Rect, Scale},
};
use crate::image::Image;
use crate::render::list::{DrawCommand, DrawList, ImageHandle};
use crate::text::{self, Font};

pub mod adapter;
#[cfg(feature = "gpu")]
pub mod gpu;
/// Backend-neutral draw lists, executed onto this surface as the CPU reference.
pub mod list;
/// Anti-aliased rounded rectangles and drop shadows for the Modern style.
mod modern;
/// The recording mode of [`RasterSurface`]: paint is captured as a [`DrawList`].
mod recording;

pub use modern::{MAX_SHADOW_BLUR, MAX_SHADOW_MASK_PIXELS};
use recording::Recorder;

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("surface dimensions must be nonzero")]
    InvalidDimensions,
    #[error("scaled geometry exceeds the raster coordinate range")]
    GeometryOverflow,
    #[error("could not encode PNG: {0}")]
    Encode(String),
    /// A recording surface could not capture a command, or it was used in a
    /// way a draw list cannot express. The message names the cause.
    #[error("draw recording failed: {0}")]
    Recording(String),
}

pub struct RasterSurface {
    /// Device pixels. A recording surface keeps a 1x1 placeholder instead.
    pixmap: RefCell<Pixmap>,
    scale: Scale,
    logical_width: u32,
    logical_height: u32,
    device_width: u32,
    device_height: u32,
    /// Stack of device-space clip boxes (left, top, right, bottom); the last
    /// entry is the effective clip, already intersected with its parents.
    clips: RefCell<Vec<(i64, i64, i64, i64)>>,
    /// Set for a recording surface: drawing calls append to a draw list.
    recorder: Option<Recorder>,
}

/// Device size of a `width × height` logical surface at `scale`.
fn device_size(width: u32, height: u32, scale: Scale) -> Result<(u32, u32), RenderError> {
    if width == 0 || height == 0 {
        return Err(RenderError::InvalidDimensions);
    }
    let device = Rect {
        x: 0,
        y: 0,
        width,
        height,
    }
    .to_device(scale)
    .ok_or(RenderError::GeometryOverflow)?;
    // Keep device sizes within i32 so every coordinate stays representable.
    if device.width > i32::MAX as u32 || device.height > i32::MAX as u32 {
        return Err(RenderError::GeometryOverflow);
    }
    Ok((device.width, device.height))
}

impl RasterSurface {
    pub fn new(width: u32, height: u32, scale: Scale) -> Result<Self, RenderError> {
        let (device_width, device_height) = device_size(width, height, scale)?;
        let pixmap =
            Pixmap::new(device_width, device_height).ok_or(RenderError::GeometryOverflow)?;
        Ok(Self {
            pixmap: RefCell::new(pixmap),
            scale,
            logical_width: width,
            logical_height: height,
            device_width,
            device_height,
            clips: RefCell::new(Vec::new()),
            recorder: None,
        })
    }

    /// A surface that records its drawing instead of rasterising it. Paint
    /// code is unchanged: the same calls succeed or fail the same way, and
    /// [`Self::take_recording`] returns the [`DrawList`] they produced, which
    /// any [`list::DrawExecutor`] can replay. `command_limit` bounds the list.
    /// A recording surface has no pixels: [`Self::pixel`] returns `None` and
    /// PNG encoding fails.
    pub fn recording(
        width: u32,
        height: u32,
        scale: Scale,
        command_limit: usize,
    ) -> Result<Self, RenderError> {
        let (device_width, device_height) = device_size(width, height, scale)?;
        let placeholder = Pixmap::new(1, 1).ok_or(RenderError::GeometryOverflow)?;
        Ok(Self {
            pixmap: RefCell::new(placeholder),
            scale,
            logical_width: width,
            logical_height: height,
            device_width,
            device_height,
            clips: RefCell::new(Vec::new()),
            recorder: Some(Recorder::new(command_limit)),
        })
    }

    /// Whether this surface records drawing rather than rasterising it.
    pub fn is_recording(&self) -> bool {
        self.recorder.is_some()
    }

    /// Take the draw list recorded since the last take. Returns the first
    /// failure instead when a command could not be recorded: the list is then
    /// incomplete and must not be presented. The surface keeps recording.
    pub fn take_recording(&self) -> Result<DrawList, RenderError> {
        match &self.recorder {
            Some(recorder) => recorder.take(),
            None => Err(RenderError::Recording(
                "the surface is not recording".into(),
            )),
        }
    }

    pub fn scale(&self) -> Scale {
        self.scale
    }

    pub fn logical_width(&self) -> u32 {
        self.logical_width
    }

    pub fn logical_height(&self) -> u32 {
        self.logical_height
    }

    pub fn device_width(&self) -> u32 {
        self.device_width
    }

    pub fn device_height(&self) -> u32 {
        self.device_height
    }

    /// Restrict drawing to `rect` (logical pixels), intersected with any
    /// clip already in force, until the matching [`Self::pop_clip`].
    pub fn push_clip(&self, rect: Rect) -> Result<(), RenderError> {
        let device = rect
            .to_device(self.scale)
            .ok_or(RenderError::GeometryOverflow)?;
        let (left, top, right, bottom) = self.clip_bounds();
        let clip = (
            i64::from(device.x).clamp(left, right),
            i64::from(device.y).clamp(top, bottom),
            (i64::from(device.x) + i64::from(device.width)).clamp(left, right),
            (i64::from(device.y) + i64::from(device.height)).clamp(top, bottom),
        );
        self.clips.borrow_mut().push(clip);
        if let Some(recorder) = &self.recorder {
            recorder.record(DrawCommand::PushClip { rect })?;
        }
        Ok(())
    }

    /// Remove the innermost clip pushed with [`Self::push_clip`].
    pub fn pop_clip(&self) {
        self.clips.borrow_mut().pop();
        if let Some(recorder) = &self.recorder {
            // A pop without a matching push is recorded as a failure, which
            // `take_recording` reports.
            let _ = recorder.record(DrawCommand::PopClip);
        }
    }

    /// Run `draw` with drawing clipped to `rect`.
    pub fn with_clip<R>(
        &self,
        rect: Rect,
        draw: impl FnOnce() -> Result<R, RenderError>,
    ) -> Result<R, RenderError> {
        self.push_clip(rect)?;
        let result = draw();
        self.pop_clip();
        result
    }

    /// The effective clip in device pixels: (left, top, right, bottom).
    fn clip_bounds(&self) -> (i64, i64, i64, i64) {
        let full = (
            0,
            0,
            i64::from(self.device_width),
            i64::from(self.device_height),
        );
        self.clips.borrow().last().copied().unwrap_or(full)
    }

    /// A tiny-skia mask for the active clip, or `None` when nothing is clipped.
    fn clip_mask(&self) -> Option<Mask> {
        if self.clips.borrow().is_empty() {
            return None;
        }
        let (left, top, right, bottom) = self.clip_bounds();
        let pixmap = self.pixmap.borrow();
        let mut mask = Mask::new(pixmap.width(), pixmap.height())?;
        if let Some(area) =
            tiny_skia::Rect::from_ltrb(left as f32, top as f32, right as f32, bottom as f32)
        {
            let path = PathBuilder::from_rect(area);
            mask.fill_path(&path, FillRule::Winding, false, Transform::identity());
        }
        Some(mask)
    }

    /// Replace every pixel, including alpha. A recording surface records this
    /// as a full-surface fill. That is the same operation only while the
    /// surface is still blank and no clip is active, or when the colour is
    /// opaque; other cases are recording failures.
    pub fn clear(&self, color: Color) -> Result<(), RenderError> {
        if let Some(recorder) = &self.recorder {
            // An opaque full-surface fill replaces the destination exactly as
            // clear does. Anything else would need the destination's pixels, and
            // a recording is replayed onto a surface that already holds some, so
            // it is latched and the frame is painted on the CPU instead.
            if !self.clips.borrow().is_empty() || color.alpha != u8::MAX {
                recorder.latch(
                    "clear() of a translucent colour or inside a clip cannot be recorded".into(),
                );
                return Ok(());
            }
            let whole = Rect {
                x: 0,
                y: 0,
                width: self.logical_width,
                height: self.logical_height,
            };
            return recorder.record(DrawCommand::FillRect { rect: whole, color });
        }
        self.pixmap.borrow_mut().fill(to_skia(color));
        Ok(())
    }

    /// Fill a logical rectangle (source-over, no anti-aliasing). Parts outside
    /// the surface are clipped.
    pub fn fill_rect(&self, rect: Rect, color: Color) -> Result<(), RenderError> {
        let device = rect
            .to_device(self.scale)
            .ok_or(RenderError::GeometryOverflow)?;
        if let Some(recorder) = &self.recorder {
            return recorder.record(DrawCommand::FillRect { rect, color });
        }
        self.fill_device_rect(device, color);
        Ok(())
    }

    fn fill_device_rect(&self, rect: Rect, color: Color) {
        if let Some(recorder) = &self.recorder {
            // Only the draw-list replay fills in device space, and it refuses
            // recording surfaces, so this is a defensive failure.
            recorder.latch("device-space fills cannot be recorded".into());
            return;
        }
        let (clip_left, clip_top, clip_right, clip_bottom) = self.clip_bounds();
        let mut pixmap = self.pixmap.borrow_mut();
        let left = i64::from(rect.x).clamp(clip_left, clip_right);
        let top = i64::from(rect.y).clamp(clip_top, clip_bottom);
        let right = (i64::from(rect.x) + i64::from(rect.width)).clamp(clip_left, clip_right);
        let bottom = (i64::from(rect.y) + i64::from(rect.height)).clamp(clip_top, clip_bottom);
        if left >= right || top >= bottom {
            return;
        }
        let Some(area) =
            tiny_skia::Rect::from_ltrb(left as f32, top as f32, right as f32, bottom as f32)
        else {
            return;
        };
        let mut paint = Paint::default();
        paint.set_color(to_skia(color));
        paint.anti_alias = false;
        pixmap.fill_rect(area, &paint, Transform::identity(), None);
    }

    /// Draw a 1-logical-pixel outline just inside `rect`.
    pub fn stroke_rect(&self, rect: Rect, color: Color) -> Result<(), RenderError> {
        if rect.width == 0 || rect.height == 0 {
            return Ok(());
        }
        let edge = |x: i32, y: i32, width: u32, height: u32| Rect {
            x,
            y,
            width,
            height,
        };
        let right = rect
            .x
            .checked_add(rect.width as i32 - 1)
            .ok_or(RenderError::GeometryOverflow)?;
        let bottom = rect
            .y
            .checked_add(rect.height as i32 - 1)
            .ok_or(RenderError::GeometryOverflow)?;
        self.fill_rect(edge(rect.x, rect.y, rect.width, 1), color)?;
        self.fill_rect(edge(rect.x, bottom, rect.width, 1), color)?;
        self.fill_rect(edge(rect.x, rect.y, 1, rect.height), color)?;
        self.fill_rect(edge(right, rect.y, 1, rect.height), color)
    }

    /// Composite another surface at a logical origin with nearest-neighbour
    /// scaling, so pixel art never blurs.
    pub fn draw_surface(
        &self,
        source: &RasterSurface,
        origin_x: i32,
        origin_y: i32,
    ) -> Result<(), RenderError> {
        if let Some(recorder) = &self.recorder {
            recorder.latch(
                "draw_surface() composites pixels that a draw list cannot hold; draw the source as an image"
                    .into(),
            );
            return Ok(());
        }
        if source.is_recording() {
            return Err(RenderError::Recording(
                "draw_surface() cannot composite a recording surface".into(),
            ));
        }
        let ratio = self.scale.factor() as f32 / source.scale.factor() as f32;
        let x = origin_x
            .checked_mul(self.scale.factor() as i32)
            .ok_or(RenderError::GeometryOverflow)?;
        let y = origin_y
            .checked_mul(self.scale.factor() as i32)
            .ok_or(RenderError::GeometryOverflow)?;
        let paint = PixmapPaint {
            quality: FilterQuality::Nearest,
            ..PixmapPaint::default()
        };
        let source = source.pixmap.borrow();
        let mask = self.clip_mask();
        self.pixmap.borrow_mut().draw_pixmap(
            0,
            0,
            source.as_ref(),
            &paint,
            Transform::from_row(ratio, 0.0, 0.0, ratio, x as f32, y as f32),
            mask.as_ref(),
        );
        Ok(())
    }

    /// Draw an image at a logical origin, one image pixel per logical pixel.
    pub fn draw_image(
        &self,
        image: &Image,
        origin_x: i32,
        origin_y: i32,
    ) -> Result<(), RenderError> {
        self.draw_image_scaled(image, origin_x, origin_y, image.width(), image.height())
    }

    /// Draw an image into a logical box. Integer scale factors use nearest
    /// neighbour (pixel art stays crisp); other sizes use bicubic filtering.
    pub fn draw_image_scaled(
        &self,
        image: &Image,
        origin_x: i32,
        origin_y: i32,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        self.draw_image_scaled_with_opacity(image, origin_x, origin_y, width, height, u8::MAX)
    }

    /// As [`Self::draw_image_scaled`], with the image's alpha multiplied by
    /// `opacity` (0 draws nothing, 255 is the image unchanged).
    pub fn draw_image_scaled_with_opacity(
        &self,
        image: &Image,
        origin_x: i32,
        origin_y: i32,
        width: u32,
        height: u32,
        opacity: u8,
    ) -> Result<(), RenderError> {
        if let Some(recorder) = &self.recorder {
            // These calls draw nothing on the reference path either.
            if image.pixmap().is_none() || width == 0 || height == 0 || opacity == 0 {
                return Ok(());
            }
            let Some(image): Option<ImageHandle> = recorder.image(image) else {
                return Ok(());
            };
            let rect = Rect {
                x: origin_x,
                y: origin_y,
                width,
                height,
            };
            return recorder.record(DrawCommand::ImageBlit {
                image,
                rect,
                opacity,
            });
        }
        let Some(source) = image.pixmap() else {
            return Ok(());
        };
        let factor = self.scale.factor() as f32;
        let sx = width as f32 * factor / image.width() as f32;
        let sy = height as f32 * factor / image.height() as f32;
        let integral = sx.fract() == 0.0 && sy.fract() == 0.0;
        let paint = PixmapPaint {
            quality: if integral {
                FilterQuality::Nearest
            } else {
                FilterQuality::Bicubic
            },
            opacity: f32::from(opacity) / f32::from(u8::MAX),
            ..PixmapPaint::default()
        };
        let x = origin_x as f32 * factor;
        let y = origin_y as f32 * factor;
        let mask = self.clip_mask();
        self.pixmap.borrow_mut().draw_pixmap(
            0,
            0,
            source.as_ref(),
            &paint,
            Transform::from_row(sx, 0.0, 0.0, sy, x, y),
            mask.as_ref(),
        );
        Ok(())
    }

    /// Draw text with its top-left corner at a logical position.
    pub fn draw_text(
        &self,
        content: &str,
        x: i32,
        y: i32,
        font: &Font,
        color: Color,
    ) -> Result<(), RenderError> {
        let factor = self.scale.factor() as i32;
        let origin_x = x.checked_mul(factor).ok_or(RenderError::GeometryOverflow)?;
        let origin_y = y.checked_mul(factor).ok_or(RenderError::GeometryOverflow)?;
        if let Some(recorder) = &self.recorder {
            return recorder.record(DrawCommand::TextRun {
                x,
                y,
                text: content.to_owned(),
                font: font.clone(),
                color,
            });
        }
        let (clip_left, clip_top, clip_right, clip_bottom) = self.clip_bounds();
        let mut pixmap = self.pixmap.borrow_mut();
        let width = pixmap.width() as i32;
        let data = pixmap.data_mut();
        text::rasterize(
            content,
            font,
            self.scale.factor() as f32,
            color,
            |px, py, coverage_color| {
                let (dx, dy) = (origin_x + px, origin_y + py);
                let (cx, cy) = (i64::from(dx), i64::from(dy));
                if cx < clip_left || cy < clip_top || cx >= clip_right || cy >= clip_bottom {
                    return;
                }
                let offset = ((dy * width + dx) * 4) as usize;
                blend_straight_over(&mut data[offset..offset + 4], coverage_color);
            },
        );
        Ok(())
    }

    /// Premultiplied pixel at device coordinates as 0xAARRGGBB. `None` for a
    /// recording surface, which has no pixels.
    pub fn pixel(&self, device_x: u32, device_y: u32) -> Option<u32> {
        if self.recorder.is_some() {
            return None;
        }
        let pixmap = self.pixmap.borrow();
        let pixel = pixmap.pixel(device_x, device_y)?;
        Some(
            (u32::from(pixel.alpha()) << 24)
                | (u32::from(pixel.red()) << 16)
                | (u32::from(pixel.green()) << 8)
                | u32::from(pixel.blue()),
        )
    }

    /// Replace every pixel with `bytes`, which must be the layout of
    /// [`Self::data`]. Used to bring the surface up to date with a frame that
    /// was painted elsewhere, such as the GPU path.
    #[cfg(feature = "gpu")]
    pub(crate) fn load_pixels(&self, bytes: &[u8]) -> Result<(), RenderError> {
        if self.recorder.is_some() {
            return Err(RenderError::Recording(
                "a recording surface has no pixels to load".into(),
            ));
        }
        let mut pixmap = self.pixmap.borrow_mut();
        let destination = pixmap.data_mut();
        if destination.len() != bytes.len() {
            return Err(RenderError::InvalidDimensions);
        }
        destination.copy_from_slice(bytes);
        Ok(())
    }

    /// Premultiplied RGBA bytes, row-major, no padding. Empty for a recording
    /// surface.
    pub fn data(&self) -> Ref<'_, [u8]> {
        let recording = self.recorder.is_some();
        Ref::map(self.pixmap.borrow(), |pixmap| {
            if recording {
                &[][..]
            } else {
                pixmap.data()
            }
        })
    }

    /// Encode the device pixels as a PNG (for snapshots and evidence).
    pub fn encode_png(&self) -> Result<Vec<u8>, RenderError> {
        if self.recorder.is_some() {
            return Err(RenderError::Encode(
                "a recording surface has no pixels".into(),
            ));
        }
        self.pixmap
            .borrow()
            .encode_png()
            .map_err(|error| RenderError::Encode(error.to_string()))
    }

    pub fn save_png(&self, path: &std::path::Path) -> Result<(), RenderError> {
        let bytes = self.encode_png()?;
        std::fs::write(path, bytes).map_err(|error| RenderError::Encode(error.to_string()))
    }
}

pub(crate) fn int_size(width: u32, height: u32) -> Option<IntSize> {
    IntSize::from_wh(width, height)
}

fn to_skia(color: Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(color.red, color.green, color.blue, color.alpha)
}

/// Blend a straight-alpha colour over a premultiplied RGBA pixel.
fn blend_straight_over(destination: &mut [u8], color: Color) {
    let alpha = u32::from(color.alpha);
    if alpha == 0 {
        return;
    }
    let inverse = 255 - alpha;
    let channel = |source: u8, dest: u8| -> u8 {
        ((u32::from(source) * alpha + u32::from(dest) * inverse + 127) / 255) as u8
    };
    destination[0] = channel(color.red, destination[0]);
    destination[1] = channel(color.green, destination[1]);
    destination[2] = channel(color.blue, destination[2]);
    destination[3] = ((alpha * 255 + u32::from(destination[3]) * inverse + 127) / 255) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn half_alpha() -> Color {
        Color {
            red: 0x20,
            green: 0x40,
            blue: 0x60,
            alpha: 0x80,
        }
    }

    #[test]
    fn a_translucent_clear_on_a_recording_is_latched_and_the_call_returns_ok() {
        let recording = RasterSurface::recording(8, 8, Scale::new(1).unwrap(), 64).unwrap();
        // The app must not unwind here: the CPU path would return Ok too.
        recording.clear(half_alpha()).unwrap();
        assert!(recording.take_recording().is_err());
    }

    #[test]
    fn a_clear_inside_a_clip_on_a_recording_is_latched_and_the_call_returns_ok() {
        let recording = RasterSurface::recording(8, 8, Scale::new(1).unwrap(), 64).unwrap();
        let area = Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        recording
            .with_clip(area, || recording.clear(Color::WHITE))
            .unwrap();
        assert!(recording.take_recording().is_err());
    }

    #[test]
    fn an_opaque_clear_on_a_recording_is_recorded_and_replays_as_a_fill() {
        let recording = RasterSurface::recording(8, 8, Scale::new(1).unwrap(), 64).unwrap();
        recording.clear(Color::WHITE).unwrap();
        recording.clear(Color::BLACK).unwrap();
        let list = recording.take_recording().unwrap();
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn draw_surface_onto_a_recording_is_latched_and_the_call_returns_ok() {
        let source = RasterSurface::new(4, 4, Scale::new(1).unwrap()).unwrap();
        let recording = RasterSurface::recording(8, 8, Scale::new(1).unwrap(), 64).unwrap();
        recording.draw_surface(&source, 0, 0).unwrap();
        assert!(recording.take_recording().is_err());
    }

    #[test]
    fn a_recording_source_cannot_be_composited_onto_a_raster_surface() {
        let source = RasterSurface::recording(4, 4, Scale::new(1).unwrap(), 64).unwrap();
        let target = RasterSurface::new(8, 8, Scale::new(1).unwrap()).unwrap();
        assert!(target.draw_surface(&source, 0, 0).is_err());
    }

    #[test]
    fn a_recording_with_an_open_clip_is_refused_and_the_list_is_kept() {
        let recording = RasterSurface::recording(8, 8, Scale::new(1).unwrap(), 64).unwrap();
        recording
            .push_clip(Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            })
            .unwrap();
        recording
            .fill_rect(
                Rect {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                Color::BLACK,
            )
            .unwrap();
        assert!(recording.take_recording().is_err());
        // Refused, not reset: the open clip is still in the list, and a second
        // take refuses it again.
        assert!(recording.take_recording().is_err());
        recording.pop_clip();
        assert_eq!(recording.take_recording().unwrap().len(), 3);
    }

    #[test]
    fn clips_nest_and_restore_at_both_scales() {
        for factor in [1u32, 2] {
            let f = factor;
            let surface = RasterSurface::new(10, 10, Scale::new(factor).unwrap()).unwrap();
            surface.clear(Color::WHITE).unwrap();
            let all = Rect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            };
            surface
                .push_clip(Rect {
                    x: 2,
                    y: 2,
                    width: 6,
                    height: 6,
                })
                .unwrap();
            // A nested clip may only shrink the outer one.
            surface
                .push_clip(Rect {
                    x: 4,
                    y: 0,
                    width: 20,
                    height: 20,
                })
                .unwrap();
            surface.fill_rect(all, Color::BLACK).unwrap();
            surface.pop_clip();
            assert_eq!(surface.pixel(3 * f, 3 * f), Some(0xffffffff));
            assert_eq!(surface.pixel(4 * f, 4 * f), Some(0xff000000));
            assert_eq!(surface.pixel(8 * f, 4 * f), Some(0xffffffff));
            assert_eq!(surface.pixel(4 * f, f), Some(0xffffffff));
            surface.fill_rect(all, Color::BLACK).unwrap();
            assert_eq!(surface.pixel(3 * f, 3 * f), Some(0xff000000));
            assert_eq!(surface.pixel(f, f), Some(0xffffffff));
            surface.pop_clip();
            surface.fill_rect(all, Color::BLACK).unwrap();
            assert_eq!(surface.pixel(0, 0), Some(0xff000000));
        }
    }

    #[test]
    fn text_and_images_respect_the_clip() {
        let surface = RasterSurface::new(60, 20, Scale::new(1).unwrap()).unwrap();
        surface.clear(Color::WHITE).unwrap();
        let clip = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 20,
        };
        surface
            .with_clip(clip, || {
                surface.draw_text("WWWWWWWW", 0, 0, &Font::system(14.0), Color::BLACK)?;
                let image = Image::from_rgba(40, 20, [0, 0, 0, 255].repeat(800)).unwrap();
                surface.draw_image(&image, 0, 0)
            })
            .unwrap();
        for x in 10..60 {
            for y in 0..20 {
                assert_eq!(surface.pixel(x, y), Some(0xffffffff), "leak at {x},{y}");
            }
        }
        assert_eq!(surface.pixel(5, 10), Some(0xff000000));
    }

    fn pixel(surface: &RasterSurface, point_x: u32, point_y: u32) -> u32 {
        surface.pixel(point_x, point_y).unwrap()
    }

    #[test]
    fn drawing_preserves_half_open_edges_at_both_scales() {
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(8, 6, Scale::new(factor).unwrap()).unwrap();
            surface.clear(Color::WHITE).unwrap();
            surface
                .fill_rect(
                    Rect {
                        x: 1,
                        y: 2,
                        width: 3,
                        height: 2,
                    },
                    Color::BLACK,
                )
                .unwrap();
            assert_eq!(pixel(&surface, factor, 2 * factor), 0xff000000);
            assert_eq!(pixel(&surface, 4 * factor - 1, 4 * factor - 1), 0xff000000);
            assert_eq!(pixel(&surface, 4 * factor, 2 * factor), 0xffffffff);
            assert_eq!(pixel(&surface, factor, 4 * factor), 0xffffffff);
            assert_eq!(pixel(&surface, factor - 1, 2 * factor), 0xffffffff);
        }
    }

    #[test]
    fn drawing_clips_without_wrapping_negative_coordinates() {
        let surface = RasterSurface::new(4, 4, Scale::new(1).unwrap()).unwrap();
        surface.clear(Color::WHITE).unwrap();
        surface
            .fill_rect(
                Rect {
                    x: -1,
                    y: -1,
                    width: 2,
                    height: 2,
                },
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(pixel(&surface, 0, 0), 0xff000000);
        assert_eq!(pixel(&surface, 1, 0), 0xffffffff);
        surface.clear(Color::TRANSPARENT).unwrap();
        assert_eq!(pixel(&surface, 0, 0), 0);
    }

    #[test]
    fn surface_composition_preserves_logical_position_and_nearest_pixels() {
        let source = RasterSurface::new(3, 2, Scale::new(2).unwrap()).unwrap();
        source.clear(Color::WHITE).unwrap();
        source
            .fill_rect(
                Rect {
                    x: 1,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                Color::BLACK,
            )
            .unwrap();

        for factor in [1u32, 2] {
            let target = RasterSurface::new(10, 5, Scale::new(factor).unwrap()).unwrap();
            target.clear(Color::TRANSPARENT).unwrap();
            target.draw_surface(&source, 2, 1).unwrap();
            assert_eq!(pixel(&target, 2 * factor, factor), 0xffffffff);
            assert_eq!(pixel(&target, 3 * factor, factor), 0xff000000);
            assert_eq!(pixel(&target, 5 * factor - 1, 3 * factor - 1), 0xffffffff);
            assert_eq!(pixel(&target, 5 * factor, factor), 0);
        }
    }

    #[test]
    fn images_keep_integer_scale_and_logical_origin() {
        let image = Image::from_rgba(1, 1, vec![255, 0, 0, 255]).unwrap();
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(4, 3, Scale::new(factor).unwrap()).unwrap();
            surface.clear(Color::TRANSPARENT).unwrap();
            surface.draw_image(&image, 1, 1).unwrap();
            assert_eq!(pixel(&surface, factor, factor), 0xffff0000);
            assert_eq!(pixel(&surface, 2 * factor - 1, 2 * factor - 1), 0xffff0000);
            assert_eq!(pixel(&surface, 2 * factor, factor), 0);
            assert_eq!(pixel(&surface, factor - 1, factor), 0);
        }
    }

    #[test]
    fn intermediate_alpha_blends_over_opaque_pixels() {
        let half_red = Color {
            red: 255,
            green: 0,
            blue: 0,
            alpha: 128,
        };
        let scale = Scale::new(1).unwrap();
        let source = RasterSurface::new(2, 1, scale).unwrap();
        source.clear(Color::TRANSPARENT).unwrap();
        source
            .fill_rect(
                Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                half_red,
            )
            .unwrap();
        let target = RasterSurface::new(2, 1, scale).unwrap();
        target.clear(Color::WHITE).unwrap();
        target.draw_surface(&source, 0, 0).unwrap();
        assert_eq!(pixel(&target, 0, 0), 0xffff7f7f);
        assert_eq!(pixel(&target, 1, 0), 0xffffffff);

        target.clear(Color::WHITE).unwrap();
        target
            .fill_rect(
                Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                half_red,
            )
            .unwrap();
        assert_eq!(pixel(&target, 0, 0), 0xffff7f7f);
    }

    #[test]
    fn invalid_dimensions_and_scaled_overflow_are_errors() {
        let scale = Scale::new(2).unwrap();
        assert!(RasterSurface::new(0, 10, scale).is_err());
        assert!(RasterSurface::new(10, 0, scale).is_err());
        assert!(RasterSurface::new(u32::MAX, 1, scale).is_err());
        assert!(RasterSurface::new(i32::MAX as u32, 1, scale).is_err());
        let surface = RasterSurface::new(4, 4, scale).unwrap();
        assert!(surface
            .fill_rect(
                Rect {
                    x: i32::MAX,
                    y: 0,
                    width: 1,
                    height: 1
                },
                Color::BLACK
            )
            .is_err());
    }

    #[test]
    fn outlines_are_one_logical_pixel_inside_the_rect() {
        let surface = RasterSurface::new(5, 4, Scale::new(2).unwrap()).unwrap();
        surface.clear(Color::WHITE).unwrap();
        surface
            .stroke_rect(
                Rect {
                    x: 0,
                    y: 0,
                    width: 5,
                    height: 4,
                },
                Color::BLACK,
            )
            .unwrap();
        assert_eq!(pixel(&surface, 0, 0), 0xff000000);
        assert_eq!(pixel(&surface, 9, 7), 0xff000000);
        assert_eq!(pixel(&surface, 2, 2), 0xffffffff);
    }

    #[test]
    fn text_is_visible_at_integer_scales() {
        for factor in [1usize, 2] {
            let surface = RasterSurface::new(48, 24, Scale::new(factor as u32).unwrap()).unwrap();
            surface.clear(Color::WHITE).unwrap();
            surface
                .draw_text("SlopOS", 2, 2, &Font::system(12.0), Color::BLACK)
                .unwrap();
            let data = surface.data();
            let dark = data
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| pixel[0] < 128)
                .count();
            assert!(dark > 10, "text left only {dark} dark pixels");
            assert!(dark < 48 * 24 * factor * factor / 2);
        }
    }

    #[test]
    fn png_snapshots_round_trip_dimensions() {
        let surface = RasterSurface::new(3, 2, Scale::new(2).unwrap()).unwrap();
        surface.clear(Color::BLACK).unwrap();
        let png = surface.encode_png().unwrap();
        let decoded = Image::from_png(&png).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (6, 4));
    }

    #[test]
    fn button_plates_render_the_extracted_shapes_at_integer_scales() {
        use crate::primitives::button_plate::{
            paint_button_plate, ButtonPlateState, ButtonPlateVariant,
        };

        let scale = Scale::new(1).unwrap();
        let surface = RasterSurface::new(88, 28, scale).unwrap();
        surface.clear(Color::TRANSPARENT).unwrap();
        paint_button_plate(
            &surface,
            0,
            0,
            ButtonPlateVariant::Regular,
            ButtonPlateState::Rest,
        )
        .unwrap();
        assert_eq!(pixel(&surface, 2, 0), 0);
        assert_eq!(pixel(&surface, 3, 0), 0xff000000);
        assert_eq!(pixel(&surface, 0, 3), 0xff000000);
        assert_eq!(pixel(&surface, 1, 3), 0xffffffff);
        assert_eq!(pixel(&surface, 40, 10), 0xffffffff);

        surface.clear(Color::TRANSPARENT).unwrap();
        paint_button_plate(
            &surface,
            0,
            0,
            ButtonPlateVariant::Regular,
            ButtonPlateState::Pressed,
        )
        .unwrap();
        assert_eq!(pixel(&surface, 40, 10), 0xff000000);

        surface.clear(Color::TRANSPARENT).unwrap();
        paint_button_plate(
            &surface,
            0,
            0,
            ButtonPlateVariant::Default,
            ButtonPlateState::Rest,
        )
        .unwrap();
        assert_eq!(pixel(&surface, 5, 0), 0);
        assert_eq!(pixel(&surface, 6, 0), 0xff000000);
        assert_eq!(pixel(&surface, 6, 4), 0xffffffff);
        assert_eq!(pixel(&surface, 7, 4), 0xff000000);
        assert_eq!(pixel(&surface, 4, 10), 0xff000000);
        assert_eq!(pixel(&surface, 3, 10), 0xffffffff);
        assert_eq!(pixel(&surface, 20, 10), 0xffffffff);

        let high_density = RasterSurface::new(176, 56, Scale::new(2).unwrap()).unwrap();
        high_density.clear(Color::TRANSPARENT).unwrap();
        paint_button_plate(
            &high_density,
            0,
            0,
            ButtonPlateVariant::Default,
            ButtonPlateState::Pressed,
        )
        .unwrap();
        assert_eq!(pixel(&high_density, 7, 20), 0xffffffff);
        assert_eq!(pixel(&high_density, 10, 20), 0xff000000);
    }
}
