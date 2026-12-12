# Theme provenance and licence record

Issue #163. Records where every colour set in the toolkit's built-in themes came
from, and the fonts and icons the themes rely on. The nine datasets are
`crates/slopos-ui/themes/*.theme`. A test in `crates/slopos-session/tests/repo_invariants.rs`
(`every_theme_dataset_has_a_provenance_entry`) fails when a dataset has no row
here or a row names a file that does not exist, so a new theme cannot land
without a record.

SLOPOS first-party code and original assets are MIT. A third-party source that
is MIT does not make anything else MIT, and nothing below changes another
project's licence (see `THIRD_PARTY_LICENSES.txt`).

## Status values

- **AUTHORED**: chosen for SLOPOS in this repository; nothing copied.
- **MIT-VALUES**: colour values taken from an MIT-licensed palette (values only,
  no code or artwork), plus values chosen here. The upstream notice is recorded
  below.
- **UNVERIFIED**: the source's licence has not been checked or cannot be
  established. This is an open item, not a clearance.

Only colour *values* are used anywhere in the themes. No artwork, icon, bitmap,
pattern or font comes from any source listed here.

## Colour sets

| Dataset | Theme | Source | Status | Notes |
| --- | --- | --- | --- | --- |
| `platinum.theme` | Platinum | The provisional SLOPOS default that predates the dataset format (moved from a literal in `theme.rs`). | AUTHORED | Its origin was not re-derived from a reference in this audit. Not a copy of any named palette that was found. |
| `classic-light.theme` | Classic Light | Greys, periwinkle accents and the black menu highlight read from the owner's copies of two community Figma kits (the System 7 UI kit and the Classic Macintosh UI Kit); the remaining roles are chosen here. | UNVERIFIED | The kit's Welcome page states "All UI and icon design is copyright Apple Inc. and Susan Kare" and credits its maker (2024); the kits' own licence terms were not established. Only generic colour values (`#efefef`, `#a5a5a5`, `#868686`, `#666666`, `#dadafc`, `#545487` and black/white) are used. Revisit with the kit's licence before shipping Classic Light as a default. |
| `classic-dark.theme` | Classic Dark | SLOPOS design; no System 7 original exists. | AUTHORED | |
| `classic-high-contrast.theme` | Classic High Contrast | SLOPOS design on black and white with a yellow focus colour. | AUTHORED | |
| `modern-light.theme` | Modern Light | Zinc greys and blue, red, green, amber and violet accents from the Tailwind CSS colour scale, plus a few values chosen here to meet contrast bars. | MIT-VALUES | Tailwind CSS is MIT-licensed (Tailwind Labs). Values only. The upstream licence text must be copied from the Tailwind repository into the release notices before binaries ship; that was **not** done here. |
| `modern-dark.theme` | Modern Dark | As Modern Light (Tailwind zinc and accent scales) plus values chosen here. | MIT-VALUES | Same note as Modern Light. |
| `modern-monokai.theme` | Modern Monokai | The conventional Monokai palette as widely published for editors (background `#272822`, foreground `#f8f8f2`, pink `#f92672`, green `#a6e22e`, yellow `#e6db74`, purple `#ae81ff`, selection `#49483e`), with ink, comment and danger lightened here. | UNVERIFIED | The Monokai colour scheme has no licence that was found or verified, and its author was not confirmed here. Decide before shipping: keep with a notice, replace with an authored palette, or drop. |
| `modern-hacker.theme` | Modern Hacker | SLOPOS design (green phosphor on black); the kit that inspired Modern has no Hacker theme. | AUTHORED | |
| `modern-high-contrast.theme` | Modern High Contrast | SLOPOS design (white on black, cyan focus, yellow accent). | AUTHORED | |

**Not used.** The gpui-kit `theme-tokens.css` was fetched and read for its
structure on 2026-12-12. It is a catalogue of third-party palettes (for example
Molokai and Adventure Time) with no licence statement, so no value was copied
from it. `gpui-component` is Apache-2.0 per its project, but no code or token
from it is in this repository.

## Fonts the themes rely on

The datasets name no font. UI text uses Inter and JetBrains Mono (SIL Open Font
Licence 1.1), installed from distribution packages and not bundled in the
source tree; Liberation and DejaVu are fallbacks. See
`docs/default-font-decision.md` and the Fonts section of
`THIRD_PARTY_LICENSES.txt`. The fonts shown in the Figma kits (ChiKareGo2 and
FindersKeepers, credited to Giles Booth) are **not** used and their licences are
UNVERIFIED.

## Icons the themes rely on

The datasets name no icon. The desktop uses the SLOPOS icon theme
`themes/platinum/icon-theme` (described by its index as an original compact
SLOPOS-I icon theme; its origin was not re-audited here) and keeps the pinned
Lucide symbolic subset under `assets/icons/symbolic/lucide/` (ISC and
Feather-derived MIT, see its `LICENSE` and `NOTICE.txt`) as a reference that is
not wired into the running desktop. The Apple and Susan Kare icon artwork in the
Figma kits is not used.

## What this audit did not do

- It did not ask any upstream author for permission or confirm any licence.
- It did not check the Openbox window themes or the GTK CSS under `themes/` and
  `assets/config/gtk-3.0/`, which are not toolkit themes.
- It did not audit the SLOPOS icon theme or wallpapers for origin.
- It is not legal advice. An UNVERIFIED row needs a decision by the owner.
