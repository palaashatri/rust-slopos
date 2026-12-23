//! The Dock's slide between its hidden strip and its full height.
//!
//! A pure sampler: the caller supplies the elapsed time, so it is tested
//! without a clock. The Dock asks for a frame only while a slide runs (one
//! short timer per frame) and none once it ends, so an idle Dock costs
//! nothing. With reduced motion the slide completes at once.

use std::time::Duration;

use slopos_ui::animation::{lerp, progress, Easing, MotionPreference};

/// How long the Dock takes to slide in or out.
pub const DURATION: Duration = Duration::from_millis(160);

/// Time between frames while a slide runs (about 60 per second).
pub const FRAME: Duration = Duration::from_millis(16);

/// The timer id for a slide frame. It is below the preview timers
/// (`preview::TIMER_BASE`) and far above the auto-hide generations.
pub const TIMER: u64 = 1 << 39;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slide {
    from: i32,
    to: i32,
}

impl Slide {
    /// A slide of the Dock's top edge from `from` to `to` (screen pixels).
    pub fn new(from: i32, to: i32) -> Self {
        Self { from, to }
    }

    /// The top edge `elapsed` into the slide, and whether the slide is over.
    pub fn sample(&self, elapsed: Duration, motion: MotionPreference) -> (i32, bool) {
        let t = progress(elapsed, DURATION, Easing::EaseOutCubic, motion);
        let y = lerp(self.from as f32, self.to as f32, t).round() as i32;
        if t >= 1.0 {
            (self.to, true)
        } else {
            (y, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slide_starts_at_the_origin_ends_at_the_target_and_never_overshoots() {
        let slide = Slide::new(796, 740);
        assert_eq!(
            slide.sample(Duration::ZERO, MotionPreference::Full),
            (796, false)
        );
        assert_eq!(slide.sample(DURATION, MotionPreference::Full), (740, true));
        let mut last = 796;
        for ms in 0..=160 {
            let (y, _) = slide.sample(Duration::from_millis(ms), MotionPreference::Full);
            assert!((740..=796).contains(&y), "{y} at {ms} ms");
            assert!(y <= last, "moves one way only");
            last = y;
        }
    }

    #[test]
    fn reduced_motion_jumps_straight_to_the_target() {
        let slide = Slide::new(740, 796);
        assert_eq!(
            slide.sample(Duration::ZERO, MotionPreference::Reduced),
            (796, true)
        );
    }
}
