# Platform decisions (2026-12-21)

The owner delegated these choices with one goal: a desktop that can compete
with GNOME and KDE. They are decisions, not claims that any of it is built.

## Direction

**Wayland is where SLOPOS is going; X11/Openbox is what ships until Wayland passes
its gates.** GNOME and KDE have moved to Wayland, so an X11-only desktop cannot
keep up on security, mixed scaling, HDR/VRR or distribution support.

## Decisions

| # | Decision | Reason |
|---|---|---|
| 1 | **One toolkit: `slopos-ui`.** It gets a Wayland host (xdg-shell and layer-shell) beside the X11 host. `slopos-kit` and `slopos-sdk` are retired. | It is maintained, accessible and used by every shipping app. The old kit was incomplete. |
| 2 | **wgpu is an optional GPU backend inside `slopos-ui`**, on a current wgpu, after pixel, alpha, text and clipping parity tests. Software rendering stays the reference and the fallback. `slopos-render` is retired. | One rendering API, and the desktop still works without a GPU. |
| 3 | **One shell, session and app set: the ones in the repository root.** They move to Wayland through the toolkit. The old shell, session and apps in `wayland/` are deleted once their replacements run on the compositor. `slopos-compositor` stays; `slopos-bus` is only for compositor control, and system services stay on D-Bus. | Two of everything doubles the work and the bugs. |
| 4 | **Keep Rust and Smithay** for the compositor. | It builds and passes its headless protocol tests today. |
| 5 | **No fallback to another compositor** in a SLOPOS session. | A borrowed compositor would hide our own failures. |
| 6 | **Neither archived icon proposal is adopted.** A new SVG-master icon family is needed. | The vector set had already been rejected; the raster set is upscaled from a small source. |
| 7 | **Vision waits.** It is built and tested with the workspace but not wired into any app. | Daily-use reliability comes first. |

## Gates for shipping Wayland

**Experimental session entry** (selectable at login, never the default):

- renders and takes input on virtio-gpu and on at least one physical GPU;
- XWayland applications work;
- screen lock cannot be bypassed;
- a compositor crash returns to the display manager without losing files.

**Default session:**

- the root shell and apps run natively on it;
- multi-monitor hotplug and mixed scaling work;
- IME, clipboard, drag and drop, screenshot and screencast portals work with
  GTK, Qt and Electron applications;
- keyboard-only and Orca journeys pass;
- 24-hour idle and mixed-use soaks show flat memory and file descriptors.

The X11 session stays supported for one release after Wayland becomes the
default, then gets security fixes only.

## Order of work

1. Fix the defects the 2026-12-21 audit finds in code both sessions share.
2. Wayland host in `slopos-ui`.
3. Verify the compositor on real rendering (virtio-gpu, then hardware).
4. Port the Dock, top bar, desktop and lock screen to layer-shell and session-lock.
5. Portals, IME and the application compatibility matrix.
6. GPU backend.

## Out of scope

PARAMA, Raspberry Pi and FreeBSD were dropped by the owner on 2026-12-21.
