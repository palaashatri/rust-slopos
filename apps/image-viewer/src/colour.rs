//! Colour management for decoded pictures.
//!
//! A picture that carries an embedded ICC profile is converted to sRGB, the
//! space the rest of the desktop draws in, so a wide-gamut photo is not shown
//! with oversaturated colours. A picture with no profile is taken to be sRGB,
//! as before. Only 8-bit RGB and RGBA pictures are converted; any other
//! picture is shown as stored and the result says so, instead of pretending
//! it was managed.

use image::DynamicImage;
use moxcms::{ColorProfile, DataColorSpace, Layout, ParsingOptions, TransformOptions};

/// The largest embedded profile that is parsed, in bytes. A larger one is
/// ignored: profiles are untrusted input from the picture.
pub const MAX_PROFILE_BYTES: usize = 4 * 1024 * 1024;
/// Bytes converted at a time, so a conversion needs one small scratch buffer
/// rather than a second copy of the picture.
const CHUNK_BYTES: usize = 1 << 20;

/// What was done about the picture's embedded profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colour {
    /// No profile: the pixels are taken to be sRGB.
    Untagged,
    /// The profile was applied and the pixels are now sRGB.
    Converted,
    /// A profile is present but was not applied; the pixels are shown as
    /// stored. The reason is for the status line.
    NotApplied(&'static str),
}

/// Convert `image` from the colour space of `profile` to sRGB in place.
/// `cancelled` is polled between chunks; `None` means it returned true and the
/// image is partly converted and must be dropped.
pub fn to_srgb(
    image: &mut DynamicImage,
    profile: &[u8],
    cancelled: &dyn Fn() -> bool,
) -> Option<Colour> {
    if profile.len() > MAX_PROFILE_BYTES {
        return Some(Colour::NotApplied("its colour profile is too large"));
    }
    let options = ParsingOptions {
        max_profile_size: MAX_PROFILE_BYTES,
        ..ParsingOptions::default()
    };
    let Ok(source) = ColorProfile::new_from_slice_with_options(profile, options) else {
        return Some(Colour::NotApplied("its colour profile is damaged"));
    };
    if source.color_space != DataColorSpace::Rgb {
        return Some(Colour::NotApplied("its colour profile is not an RGB one"));
    }
    let (layout, channels, pixels) = match image {
        DynamicImage::ImageRgb8(rgb) => (Layout::Rgb, 3, rgb.as_mut()),
        DynamicImage::ImageRgba8(rgba) => (Layout::Rgba, 4, rgba.as_mut()),
        _ => {
            return Some(Colour::NotApplied(
                "only 8-bit RGB pictures are colour managed",
            ))
        }
    };
    let target = ColorProfile::new_srgb();
    let Ok(transform) =
        source.create_transform_8bit(layout, &target, layout, TransformOptions::default())
    else {
        return Some(Colour::NotApplied("its colour profile cannot be used"));
    };
    // Whole pixels per chunk.
    let chunk = (CHUNK_BYTES / channels).max(1) * channels;
    let mut scratch = vec![0u8; chunk.min(pixels.len())];
    for part in pixels.chunks_mut(chunk) {
        if cancelled() {
            return None;
        }
        let scratch = &mut scratch[..part.len()];
        scratch.copy_from_slice(part);
        if transform.transform(scratch, part).is_err() {
            return Some(Colour::NotApplied("its colour profile cannot be used"));
        }
    }
    Some(Colour::Converted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(width: u32, height: u32, pixel: [u8; 3]) -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_fn(width, height, |_, _| {
            image::Rgb(pixel)
        }))
    }

    /// An encoded ICC profile for Display P3-like primaries: sRGB's curve with
    /// wider primaries, so saturated sRGB-looking values map to different
    /// sRGB numbers.
    fn wide_gamut_profile() -> Vec<u8> {
        ColorProfile::new_display_p3()
            .encode()
            .expect("the profile encodes")
    }

    #[test]
    fn a_wide_gamut_picture_is_converted_to_srgb() {
        // A muted red in Display P3 is more saturated once expressed in sRGB's
        // narrower primaries: red rises and green and blue fall. (A fully
        // saturated P3 red would clip to sRGB red and prove nothing.)
        let mut image = rgb(8, 8, [180, 120, 100]);
        let result = to_srgb(&mut image, &wide_gamut_profile(), &|| false);
        assert_eq!(result, Some(Colour::Converted));
        let pixel = image.to_rgb8().get_pixel(0, 0).0;
        assert!(pixel[0] > 180, "red rises: {pixel:?}");
        assert!(
            pixel[1] < 120 && pixel[2] < 100,
            "green and blue fall: {pixel:?}"
        );
    }

    #[test]
    fn grey_stays_grey_through_a_wide_gamut_profile() {
        let mut image = rgb(4, 4, [128, 128, 128]);
        assert_eq!(
            to_srgb(&mut image, &wide_gamut_profile(), &|| false),
            Some(Colour::Converted)
        );
        let pixel = image.to_rgb8().get_pixel(1, 1).0;
        for channel in pixel {
            assert!((126..=130).contains(&channel), "{pixel:?}");
        }
    }

    #[test]
    fn rgba_alpha_is_untouched() {
        let mut image = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(4, 4, |_, _| {
            image::Rgba([255, 0, 0, 77])
        }));
        to_srgb(&mut image, &wide_gamut_profile(), &|| false);
        assert!(image.to_rgba8().pixels().all(|pixel| pixel.0[3] == 77));
    }

    #[test]
    fn a_damaged_or_oversized_profile_is_reported_not_applied() {
        let mut image = rgb(2, 2, [10, 20, 30]);
        assert!(matches!(
            to_srgb(&mut image, b"not a profile", &|| false),
            Some(Colour::NotApplied(_))
        ));
        let huge = vec![0u8; MAX_PROFILE_BYTES + 1];
        assert!(matches!(
            to_srgb(&mut image, &huge, &|| false),
            Some(Colour::NotApplied(_))
        ));
        assert_eq!(image.to_rgb8().get_pixel(0, 0).0, [10, 20, 30]);
    }

    #[test]
    fn pictures_that_are_not_8_bit_rgb_are_left_as_stored() {
        let mut grey =
            DynamicImage::ImageLuma8(image::GrayImage::from_pixel(2, 2, image::Luma([9])));
        assert!(matches!(
            to_srgb(&mut grey, &wide_gamut_profile(), &|| false),
            Some(Colour::NotApplied(_))
        ));
    }

    #[test]
    fn a_cancelled_conversion_stops() {
        let mut image = rgb(8, 8, [255, 0, 0]);
        assert_eq!(to_srgb(&mut image, &wide_gamut_profile(), &|| true), None);
    }
}
