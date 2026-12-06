# Animation decision

Status: **decided 2026-12-06** (owner delegated the choice). Built so far:
the preference reader and writer, the Dock slide, and the Control Panels
"Reduce motion" checkbox. Popup fades are not built (see below).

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

## Built (2026-12-06)

- **Dock auto-hide slide**: `crates/slopos-dock/src/slide.rs` (160 ms
  ease-out, one 16 ms timer per frame only while sliding; none when idle or
  when motion is reduced). The window keeps its full height while it moves
  and shrinks to the reveal strip after it has slid out of view. Tests step
  frames with injected elapsed time and assert no frame is requested after
  the slide ends.
- **Reduce motion** checkbox in Control Panels, Appearance, writing
  `reduce-motion` (`slopos_core::motion::save_for_user`). The Dock re-reads
  it before each slide, so the change applies at once.

## Not built, and why

- **Dock preview and menu/popover fades.** These are X popups drawn on an
  uncomposited X11 session, so a window opacity request has no effect, and a
  software cross-fade needs the pixels beneath the popup, which the toolkit
  does not have. A fade stays off the list until the toolkit grows a popup
  content fade (draw the popup's own content at rising alpha over its body
  colour) with its own tests; until then popups appear at once. This is a
  known gap, not a silent skip.
- **Window and workspace switch cues.** Openbox exposes no hook; none.
