//! Adapter from the renderer-neutral command stream to the existing
//! pixel-exact SLOPOS software renderer.

use crate::foundation::geometry::{FractionalScale, Rect};
use crate::render::{RasterSurface, RenderError};
use crate::scene::{Command, Renderer, Scene};

pub struct RasterRenderer<'a> {
    surface: &'a RasterSurface,
}

impl<'a> RasterRenderer<'a> {
    pub fn new(surface: &'a RasterSurface) -> Self {
        Self { surface }
    }
}

impl Renderer for RasterRenderer<'_> {
    type Error = RenderError;

    fn draw(&mut self, command: Command) -> Result<(), Self::Error> {
        match command {
            Command::Clear(color) => self.surface.clear(color),
            Command::FillRect { rect, color } => self.surface.fill_rect(rect, color),
            Command::StrokeRect { rect, color } => self.surface.stroke_rect(rect, color),
        }
    }
}

pub fn replay_to_raster(scene: &Scene, surface: &RasterSurface) -> Result<(), RenderError> {
    scene.replay(&mut RasterRenderer::new(surface))
}

/// Replays a scene at a fractional device scale (1.25, 1.5, ...).
///
/// The target is a scale-1 [`RasterSurface`] sized in device pixels, for
/// example from [`FractionalScale::device_size`]. Every rectangle edge is
/// rounded on its own, so neighbouring rectangles meet without a gap or an
/// overlap, and an integer fractional scale gives the same pixels as the
/// integer renderer. A 1-logical-pixel outline is [`FractionalScale::stroke_width`]
/// device pixels thick. The integer [`RasterRenderer`] is unchanged.
pub struct FractionalRasterRenderer<'a> {
    surface: &'a RasterSurface,
    scale: FractionalScale,
}

impl<'a> FractionalRasterRenderer<'a> {
    /// `surface` must be a scale-1 device-pixel surface.
    pub fn new(surface: &'a RasterSurface, scale: FractionalScale) -> Self {
        Self { surface, scale }
    }

    fn device(&self, rect: Rect) -> Result<Rect, RenderError> {
        self.scale
            .device_rect(rect)
            .ok_or(RenderError::GeometryOverflow)
    }
}

impl Renderer for FractionalRasterRenderer<'_> {
    type Error = RenderError;

    fn draw(&mut self, command: Command) -> Result<(), Self::Error> {
        match command {
            Command::Clear(color) => self.surface.clear(color),
            Command::FillRect { rect, color } => {
                let device = self.device(rect)?;
                self.surface.fill_rect(device, color)
            }
            Command::StrokeRect { rect, color } => {
                let device = self.device(rect)?;
                let thickness = self
                    .scale
                    .stroke_width()
                    .min(device.width / 2 + device.width % 2)
                    .min(device.height / 2 + device.height % 2);
                if thickness == 0 {
                    return Ok(());
                }
                let (x, y) = (i64::from(device.x), i64::from(device.y));
                let (w, h, t) = (
                    i64::from(device.width),
                    i64::from(device.height),
                    i64::from(thickness),
                );
                let edge = |left: i64, top: i64, width: i64, height: i64| {
                    Some(Rect {
                        x: i32::try_from(left).ok()?,
                        y: i32::try_from(top).ok()?,
                        width: u32::try_from(width).ok()?,
                        height: u32::try_from(height).ok()?,
                    })
                };
                // The four edges cover disjoint pixels, so a translucent
                // outline composites once everywhere, even on tiny rects.
                let bottom = (h - t).clamp(0, t);
                let right = (w - t).clamp(0, t);
                let inner = (h - t - bottom).max(0);
                for edge in [
                    edge(x, y, w, t),
                    edge(x, y + h - bottom, w, bottom),
                    edge(x, y + t, t, inner),
                    edge(x + w - right, y + t, right, inner),
                ] {
                    let edge = edge.ok_or(RenderError::GeometryOverflow)?;
                    if edge.width == 0 || edge.height == 0 {
                        continue;
                    }
                    self.surface.fill_rect(edge, color)?;
                }
                Ok(())
            }
        }
    }
}

/// Replay `scene` onto the scale-1 device surface `surface` at `scale`.
pub fn replay_to_raster_fractional(
    scene: &Scene,
    surface: &RasterSurface,
    scale: FractionalScale,
) -> Result<(), RenderError> {
    scene.replay(&mut FractionalRasterRenderer::new(surface, scale))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::foundation::{
        color::Color,
        geometry::{Rect, Scale},
    };

    #[test]
    fn scene_matches_reference_pixels_at_integer_scales() {
        for factor in [1u32, 2] {
            let surface = RasterSurface::new(6, 5, Scale::new(factor).unwrap()).unwrap();
            let mut scene = Scene::new(3);
            scene.push(Command::Clear(Color::WHITE)).unwrap();
            scene
                .push(Command::FillRect {
                    rect: Rect {
                        x: 1,
                        y: 1,
                        width: 3,
                        height: 2,
                    },
                    color: Color::BLACK,
                })
                .unwrap();
            replay_to_raster(&scene, &surface).unwrap();
            assert_eq!(surface.pixel(factor, factor), Some(0xff000000));
            assert_eq!(surface.pixel(4 * factor, factor), Some(0xffffffff));
            assert_eq!(surface.pixel(factor, 3 * factor), Some(0xffffffff));
        }
    }

    #[test]
    fn replay_reports_invalid_geometry_without_panicking() {
        let surface = RasterSurface::new(2, 2, Scale::new(2).unwrap()).unwrap();
        let mut scene = Scene::new(1);
        scene
            .push(Command::FillRect {
                rect: Rect {
                    x: i32::MAX,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                color: Color::BLACK,
            })
            .unwrap();
        assert!(matches!(
            replay_to_raster(&scene, &surface),
            Err(RenderError::GeometryOverflow)
        ));
    }
    fn frac(n: u32, d: u32) -> FractionalScale {
        FractionalScale::new(n, d).unwrap()
    }

    fn device_surface(scale: FractionalScale, width: u32, height: u32) -> RasterSurface {
        let (w, h) = scale.device_size(width, height).unwrap();
        RasterSurface::new(w, h, Scale::new(1).unwrap()).unwrap()
    }

    fn sample_scene() -> Scene {
        let mut scene = Scene::new(4);
        scene.push(Command::Clear(Color::WHITE)).unwrap();
        scene
            .push(Command::FillRect {
                rect: Rect {
                    x: 1,
                    y: 1,
                    width: 3,
                    height: 2,
                },
                color: Color::BLACK,
            })
            .unwrap();
        scene
    }

    #[test]
    fn integer_fractional_scales_match_the_integer_renderer() {
        for factor in [1u32, 2] {
            let reference = RasterSurface::new(6, 5, Scale::new(factor).unwrap()).unwrap();
            replay_to_raster(&sample_scene(), &reference).unwrap();
            let scale = frac(factor, 1);
            let surface = device_surface(scale, 6, 5);
            replay_to_raster_fractional(&sample_scene(), &surface, scale).unwrap();
            for y in 0..5 * factor {
                for x in 0..6 * factor {
                    assert_eq!(
                        surface.pixel(x, y),
                        reference.pixel(x, y),
                        "{factor}x ({x},{y})"
                    );
                }
            }
        }
    }

    #[test]
    fn five_quarters_matches_reference_pixels_with_no_gap_between_neighbours() {
        let scale = frac(5, 4);
        let surface = device_surface(scale, 8, 4);
        assert_eq!(scale.device_size(8, 4), Some((10, 5)));
        let mut scene = Scene::new(3);
        scene.push(Command::Clear(Color::WHITE)).unwrap();
        // Logical 0..3 -> device 0..4 (3.75 rounds to 4); 3..6 -> 4..8 (7.5 rounds to 8).
        for (x, color) in [
            (0, Color::BLACK),
            (
                3,
                Color {
                    red: 255,
                    green: 0,
                    blue: 0,
                    alpha: 255,
                },
            ),
        ] {
            scene
                .push(Command::FillRect {
                    rect: Rect {
                        x,
                        y: 0,
                        width: 3,
                        height: 4,
                    },
                    color,
                })
                .unwrap();
        }
        replay_to_raster_fractional(&scene, &surface, scale).unwrap();
        let black = 0xff000000;
        let red = 0xffff0000;
        for y in 0..5 {
            for x in 0..4 {
                assert_eq!(surface.pixel(x, y), Some(black), "black ({x},{y})");
            }
            for x in 4..8 {
                assert_eq!(surface.pixel(x, y), Some(red), "red ({x},{y})");
            }
            for x in 8..10 {
                assert_eq!(surface.pixel(x, y), Some(0xffffffff), "white ({x},{y})");
            }
        }
    }

    #[test]
    fn three_halves_strokes_are_two_device_pixels_thick() {
        let scale = frac(3, 2);
        assert_eq!(scale.stroke_width(), 2);
        let surface = device_surface(scale, 6, 6);
        let mut scene = Scene::new(2);
        scene.push(Command::Clear(Color::WHITE)).unwrap();
        scene
            .push(Command::StrokeRect {
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: 6,
                    height: 6,
                },
                color: Color::BLACK,
            })
            .unwrap();
        replay_to_raster_fractional(&scene, &surface, scale).unwrap();
        let black = Some(0xff000000);
        let white = Some(0xffffffff);
        // 9x9 device pixels: a 2-pixel ring around a white middle.
        for k in 0..9 {
            for edge in [0, 1, 7, 8] {
                assert_eq!(surface.pixel(k, edge), black, "row {edge} col {k}");
                assert_eq!(surface.pixel(edge, k), black, "col {edge} row {k}");
            }
        }
        assert_eq!(surface.pixel(4, 4), white);
        assert_eq!(surface.pixel(2, 2), white);
        assert_eq!(surface.pixel(6, 6), white);
    }

    #[test]
    fn tiny_strokes_never_exceed_the_rectangle() {
        let scale = frac(3, 2);
        let surface = device_surface(scale, 4, 4);
        let mut scene = Scene::new(2);
        scene.push(Command::Clear(Color::WHITE)).unwrap();
        scene
            .push(Command::StrokeRect {
                rect: Rect {
                    x: 1,
                    y: 1,
                    width: 1,
                    height: 1,
                },
                color: Color::BLACK,
            })
            .unwrap();
        replay_to_raster_fractional(&scene, &surface, scale).unwrap();
        // Logical 1..2 -> device 2..3 (1.5 -> 2, 3 -> 3): one black pixel, nothing around it.
        assert_eq!(surface.pixel(2, 2), Some(0xff000000));
        assert_eq!(surface.pixel(1, 1), Some(0xffffffff));
        assert_eq!(surface.pixel(3, 3), Some(0xffffffff));
    }

    #[test]
    fn a_translucent_outline_covers_each_pixel_once_even_on_tiny_rects() {
        let scale = frac(1, 1);
        let half = Color {
            red: 0,
            green: 0,
            blue: 0,
            alpha: 128,
        };
        for (width, height) in [(1u32, 1u32), (2, 3), (3, 2), (1, 4), (5, 1)] {
            let surface = device_surface(scale, 8, 8);
            let mut scene = Scene::new(2);
            scene.push(Command::Clear(Color::WHITE)).unwrap();
            scene
                .push(Command::StrokeRect {
                    rect: Rect {
                        x: 1,
                        y: 1,
                        width,
                        height,
                    },
                    color: half,
                })
                .unwrap();
            replay_to_raster_fractional(&scene, &surface, scale).unwrap();
            // One composite of 50% black over white, never a second.
            let once = surface.pixel(1, 1).unwrap();
            for y in 1..1 + height as i32 {
                for x in 1..1 + width as i32 {
                    assert_eq!(
                        surface.pixel(x as u32, y as u32),
                        Some(once),
                        "{width}x{height} at {x},{y}"
                    );
                }
            }
            assert_ne!(once, 0xff000000, "{width}x{height} drawn twice");
        }
    }

    #[test]
    fn fractional_replay_reports_malformed_geometry_without_panicking() {
        let scale = frac(5, 4);
        let surface = device_surface(scale, 4, 4);
        for (x, width) in [(i32::MAX, 1u32), (0, u32::MAX), (i32::MIN, 0)] {
            let mut scene = Scene::new(1);
            scene
                .push(Command::StrokeRect {
                    rect: Rect {
                        x,
                        y: 0,
                        width,
                        height: 1,
                    },
                    color: Color::BLACK,
                })
                .unwrap();
            let result = replay_to_raster_fractional(&scene, &surface, scale);
            if width == 0 {
                assert!(result.is_ok(), "an empty rectangle draws nothing");
            } else {
                assert!(matches!(result, Err(RenderError::GeometryOverflow)));
            }
        }
        assert_eq!(scale.device_size(0, 4), None);
        assert_eq!(scale.device_size(u32::MAX, 4), None);
        assert!(FractionalScale::new(0, 1).is_none());
    }
}
