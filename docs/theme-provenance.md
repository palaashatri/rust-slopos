# Theme provenance and licence record

Issue #163. Records where every colour set in the toolkit's built-in themes came
from, and the fonts and icons the themes rely on. The eleven datasets are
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
  no code or artwork), plus values chosen here. The upstream licence text is in
  `THIRD_PARTY_LICENSES.txt`.
- **REFERENCE-VALUES**: colour values measured from a visual reference or taken
  from a palette that is widely redistributed, plus values chosen here. Nothing
  but the hex values is used (no code, artwork, icon, pattern or font). This is
  a recorded decision about risk, **not** a licence clearance: the source has no
  licence that was verified.
- **UNVERIFIED**: the source's licence has not been checked or cannot be
  established, and no decision has been taken. No theme has this status now.

## Decisions

Taken on 2026-12-12 under the owner's instruction to choose what is best for the
product:

- **Tailwind CSS values (Modern Light, Modern Dark): keep.** MIT; the upstream
  licence text is now in `THIRD_PARTY_LICENSES.txt`.
- **Modern Monokai: keep, as REFERENCE-VALUES.** The product wants a Monokai
  theme. Only hex values are used, the palette is redistributed in many editors,
  and the name is used descriptively with attribution. If the scheme's owner ever
  objects, replace the values with an authored warm-dark palette under a new name;
  nothing else depends on them.
- **Classic Light: keep, as REFERENCE-VALUES.** The kits' notice covers UI and
  icon design. A handful of generic neutral greys and one periwinkle are measured
  from them, and the conformance goldens (#164) are rendered by SLOPOS code, never
  taken from kit images. Revisit if the kit's author states terms.

Only colour *values* are used anywhere in the themes. No artwork, icon, bitmap,
pattern or font comes from any source listed here.

## Colour sets

| Dataset | Theme | Source | Status | Notes |
| --- | --- | --- | --- | --- |
| `platinum.theme` | Platinum | The provisional SLOPOS default that predates the dataset format (moved from a literal in `theme.rs`). | AUTHORED | Its origin was not re-derived from a reference in this audit. Not a copy of any named palette that was found. |
| `classic-light.theme` | Classic Light | Greys, periwinkle accents and the black menu highlight read from the owner's copies of two community Figma kits (the System 7 UI kit and the Classic Macintosh UI Kit); the remaining roles are chosen here. | REFERENCE-VALUES | The kit's Welcome page states "All UI and icon design is copyright Apple Inc. and Susan Kare" and credits its maker (2024); the kits' own licence terms were not established. Only generic colour values (`#efefef`, `#a5a5a5`, `#868686`, `#666666`, `#dadaff`, `#545487` and black/white) are used. Decision recorded above. |
| `classic-dark.theme` | Classic Dark | SLOPOS design; no System 7 original exists. | AUTHORED | |
| `classic-high-contrast.theme` | Classic High Contrast | SLOPOS design on black and white with a yellow focus colour. | AUTHORED | |
| `modern-light.theme` | Modern Light | Zinc greys and blue, red, green, amber and violet accents from the Tailwind CSS colour scale, plus a few values chosen here to meet contrast bars. | MIT-VALUES | Tailwind CSS is MIT-licensed (Tailwind Labs). Values only. The upstream licence text is copied into `THIRD_PARTY_LICENSES.txt`. |
| `modern-dark.theme` | Modern Dark | As Modern Light (Tailwind zinc and accent scales) plus values chosen here. | MIT-VALUES | Same note as Modern Light. |
| `modern-monokai.theme` | Modern Monokai | The conventional Monokai palette as widely published for editors (background `#272822`, foreground `#f8f8f2`, pink `#f92672`, green `#a6e22e`, yellow `#e6db74`, purple `#ae81ff`, selection `#49483e`), with ink, comment and danger lightened here. | REFERENCE-VALUES | The Monokai colour scheme has no licence that was found or verified, and its author (attributed to Wimer Hazenberg) was not confirmed here. Decision recorded above: keep, with attribution in the notices. |
| `modern-hacker.theme` | Modern Hacker | SLOPOS design (green phosphor on black); the kit that inspired Modern has no Hacker theme. | AUTHORED | |
| `modern-high-contrast.theme` | Modern High Contrast | SLOPOS design (white on black, cyan focus, yellow accent). | AUTHORED | |
| `day.theme` | Day | SLOPOS design (2026-12-23): grey chrome and one indigo accent. | AUTHORED | The default appearance. |
| `night.theme` | Night | SLOPOS design (2026-12-23): Day's roles in dark values. | AUTHORED | |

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
`themes/platinum/icon-theme`. Every icon in it was redrawn for SLOPOS on
2026-12-23 as hand-written SVG (AUTHORED); the Bluetooth icons draw that
technology's rune, a trademark of the Bluetooth SIG, to name the technology.
The desktop keeps the pinned
Lucide symbolic subset under `assets/icons/symbolic/lucide/` (ISC and
Feather-derived MIT, see its `LICENSE` and `NOTICE.txt`) as a reference that is
not wired into the running desktop. The Apple and Susan Kare icon artwork in the
Figma kits is not used.

## What this audit did not do

- It did not ask any upstream author for permission or confirm any licence; REFERENCE-VALUES rows are decisions about risk, not clearances.
- It did not check the Openbox window themes or the GTK CSS under `themes/` and
  `assets/config/gtk-3.0/`, which are not toolkit themes.
- It did not audit the SLOPOS icon theme or wallpapers for origin.
- It is not legal advice. A REFERENCE-VALUES row records a decision and can be revisited.
