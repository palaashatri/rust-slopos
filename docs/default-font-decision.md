# Default font decision

**Update 2026-12-23:** UI text now prefers **Atkinson Hyperlegible** (SIL OFL
1.1; its "Next" version where installed), then Inter and the list below. Its I,
l and 1, and its O and 0, are easier to tell apart. Packages:
`fonts-atkinson-hyperlegible` (Debian, Ubuntu) and `ttf-atkinson-hyperlegible`
(Arch). Files, Control Panels, Calculator, Media, Image Viewer, Software and
Search were reviewed with it at 1x under Xvfb. NOT_RUN: a real display, and the
licence texts in a built ISO. Monospace stays JetBrains Mono.

Status: **applied** (text engine, packaging and test pin). Real-screen review of the Calculator and Dock with Inter is NOT_RUN here: this container has Inter installed but no reviewed reference images exist yet.

## Current behaviour

`crates/slopos-ui/src/text.rs` picks the first installed family from
`Liberation Sans, DejaVu Sans, Noto Sans` for UI text and
`Liberation Mono, DejaVu Sans Mono, Noto Sans Mono` for monospace.

## Decision

- UI text: **Inter** (SIL OFL 1.1), falling back to the current list.
- Monospace: **JetBrains Mono** (SIL OFL 1.1), falling back to the current list.
- Both are open fonts that can ship in the image; record their licence
  texts with the font files in the package licence audit before shipping.

## What was applied

- `crates/slopos-ui/src/text.rs` prefers Inter and JetBrains Mono, then the
  old families; a missing font falls back, so text never breaks.
- `SLOPOS_UI_FONT_SANS` / `SLOPOS_UI_FONT_MONO` put one family first.
  `.cargo/config.toml` sets them to Liberation so cargo test runs and the
  Calculator pixel goldens do not depend on optional fonts. Installed
  sessions do not use cargo and get Inter and JetBrains Mono.
- `fonts-inter` and `fonts-jetbrains-mono` (both OFL 1.1) are added to the
  package Depends, the ISO package list and `packaging/deps/ubuntu.txt`.

- 2026-12-06: `packaging/deps/arch.txt` now lists `inter-font` and `ttf-jetbrains-mono`, matching the Debian/Ubuntu lists; before this an Arch install fell back to Liberation. Emoji and CJK families are NOT added: they cost tens of MB on a 512 MB-class target and need an owner size budget.

## Still to do

Render the Calculator, Dock, Files and Control Panels from an installed
session, review the screenshots, and check text clipping at 1x to 4x.

Release check, NOT_RUN: in a built Arch ISO, confirm the full licence texts are
readable at `/usr/share/licenses/inter-font/` and
`/usr/share/licenses/ttf-jetbrains-mono/` (and the Debian ISO's
`/usr/share/doc/fonts-inter/copyright` and
`/usr/share/doc/fonts-jetbrains-mono/copyright`). Nothing in the build script
checks these today.
