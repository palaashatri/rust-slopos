# P1 review screenshots

Captured on 2026-12-21 from real sessions, for reviewing the native SLOPOS
X11 desktop. They show the software running; they are **not** visual
conformance, accessibility or hardware evidence (Design Bible §5.2.7,
anti-pattern 19).

## Session captures

Taken with `scripts/capture-p1-screenshots.sh .work/p1/target/release`
(release build of this branch): Xvfb 1280×800, Openbox with the SLOPOS
Platinum theme, `slopos-desktop`, `slopos-shell` (then `slopos-topbar` and `slopos-dock`), the bundled
SLOPOS-Platinum icon theme and wallpapers, and a throwaway home folder. The
container has no NetworkManager, sound server or BlueZ, so status items and
panels honestly show those as unavailable.

| File | What it shows |
|---|---|
| `desktop.png` | The desktop: the picture painted by `slopos-session --paint-desktop`, `slopos-desktop`'s icons (Home, a Projects folder and Welcome.txt from `~/Desktop`, Trash), the top bar's desktop menus, the Dock with Files, Calculator, Media, Software and Control Panels. |
| `desktop-context-menu.png` | Right-click on the desktop: New Folder, Change Desktop Picture…, Open Desktop in Files. |
| `desktop-icons-menu.png`, `session-desktop.png` | Earlier development captures of the desktop window (a selected folder and the context menu; the full smoke session). |
| `files.png` | Files: Places sidebar, theme icons, icon toolbar; its File/Edit/View/Go menus are in the top bar, not the window. |
| `files-view-menu.png` | Files' View menu opened from the top bar (Show Hidden Files is a check item that follows Files' state). |
| `image-viewer.png` | Image Viewer on a 1600×1000 PNG, fitted, with its File/View/Go menus in the top bar. |
| `media.png` | Media playing a VP8 test pattern (generated with GStreamer's `videotestsrc`); File/Playback menus in the top bar. |
| `control-panels-desktop.png` | Control Panels, Desktop page: bundled patterns with thumbnails. |
| `control-panels-sound.png` | Control Panels, Sound page with no sound server: the reason is shown and the controls are disabled. |
| `control-panels-display.png` | Control Panels, Display page on Xvfb's single output: the real mode is shown; pop-ups with one choice are disabled. |
| `control-panels-keyboard.png` | Control Panels, Keyboard & Mouse page; Xvfb has no libinput pointer, so pointer speed says no mouse or touchpad takes speed settings. |
| `software.png` | Software on its Native (apt) tab; the SLOPOS tab beside it lists the QA catalogue signed by a key generated for this capture (not a real publisher key). |
| `calculator.png` | Calculator after typing `12*12=`. Calculator exports no menus yet, so the top bar shows window actions. |

## Live ISO captures

`iso-amd64-*.png` and `iso-arm64-*.png` come from `packaging/iso/test-live-iso.sh`:
the live ISO booted in QEMU (TCG, no KVM), autologin into SLOPOS-I, then
Super+Space, typing "files" and Return.

## 2026-12-21: Volume Mixer and top bar popover (Dock auto-hide from 2026-11-06)

Captured with `scripts/qa/volume-mixer.sh` and `scripts/qa/topbar-mixer.sh`
under Xvfb + Openbox on 2026-12-21. The sound data comes from
`scripts/qa/fake-pactl` (a PulseAudio-compatible fixture), not a real sound
server. `dock-autohide-shown.png` keeps its 2026-11-06 capture because
`scripts/qa/dock-autohide.sh` does not pass on the current headless host.

- `volume-mixer-no-sound-server.png`: the app with no `pactl` on the path. It says
  the sound service is unavailable, draws no levels, and offers Try again.
- `volume-mixer-app.png`: the standalone Volume Mixer with the fixture's output,
  microphone and one application.
- `volume-mixer-muted.png`: the output muted through the Mute box; the fader
  keeps its level, the label reads "Muted", and the Mute box has the focus ring.
- `top-bar-volume-mixer-popover.png`: the top bar's popover, opened from the sound
  item and right-aligned under it.
- `dock-autohide-shown.png`: the Dock shown with auto-hide turned off from its menu.
  The placeholder tile is the Dock's own fallback icon, because the icon theme is
  not installed in this container.
