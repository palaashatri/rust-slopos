# Default font decision

Status: decision recorded, **not yet applied in code**.

## Current behaviour

`crates/slopos-ui/src/text.rs` picks the first installed family from
`Liberation Sans, DejaVu Sans, Noto Sans` for UI text and
`Liberation Mono, DejaVu Sans Mono, Noto Sans Mono` for monospace.

## Decision

- UI text: **Inter** (SIL OFL 1.1), falling back to the current list.
- Monospace: **JetBrains Mono** (SIL OFL 1.1), falling back to the current list.
- Both are open fonts that can ship in the image; record their licence
  texts with the font files in the package licence audit before shipping.

## Why it is not applied yet

- The Calculator and Dock are protected regressions with pixel-checked
  layouts. Inter has different metrics from Liberation Sans, so switching
  the default changes their output and needs reference images re-reviewed.
- Inter is not part of the live image package set today; the font package
  and its licence record must land first.

## Steps to apply

1. Add the font packages and licence files to the image and licence audit.
2. Put Inter and JetBrains Mono at the front of the lists in `text.rs`;
   keep the existing families as fallbacks so a missing font never breaks text.
3. Re-render Calculator, Dock, Files and Control Panels, review the real
   screenshots, update the reference pixels, and re-check text clipping at
   scales 1x to 4x.
