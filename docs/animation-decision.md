# Animation decision

Status: **decided 2026-12-06** (owner delegated the choice). Only the
preference reader is built so far; no shell surface animates yet.

## Decision

SLOPOS animates only to explain a change of state, briefly and never to
decorate. The first set, in order, each its own slice with tests:

1. Dock auto-hide slide and Dock preview fade (120-180 ms, ease-out).
2. Menu and popover open fade (100 ms).
3. Window-switch and workspace-switch cues only if Openbox exposes a hook;
   otherwise none (SLOPOS does not replace the window manager in P1).

## Rules every animation must meet

- **Event driven.** A surface asks for a frame only while an animation is
  running, using a poll deadline, never a standing timer. Idle CPU stays at
  zero (AGENTS.md rule 4).
- **Reduced motion.** `slopos_core::motion::reduced_for_user()` reads the
  `reduce-motion` file in the SLOPOS config directory; surfaces map it to
  `slopos_ui::animation::MotionPreference`. `animation::progress` already
  completes at once when motion is reduced.
- **Bounded.** One or two animated properties per surface; no blur or
  full-screen effects on the 512 MB Pi Zero 2 W target.
- **Tested.** Sampling is tested headless with injected elapsed time; the
  scheduler is tested to request no frame once the animation ends.

## Still to do

Everything in the list above, plus a Control Panels toggle that writes
`reduce-motion`.
