# SLOPOS Wayland workspace

The compositor and the wgpu toolkit, ported from
`archive/2026-10-30-wayland-compositor-and-apps` (`6bbd168`). Work on them
resumed by the owner's decision on 2026-12-21.

It is a separate Cargo workspace. The X11/Openbox desktop in the repository
root does not depend on it, and packages and ISOs do not ship it.

| Path | What it is |
|---|---|
| `crates/slopos-compositor` | Smithay 0.7 compositor: headless, nested X11 and DRM/KMS backends |
| `crates/slopos-bus` | Session control and IPC messages |
| `crates/slopos-render`, `slopos-fonts` | wgpu renderer and font service |
| `crates/slopos-kit`, `slopos-sdk` | The earlier toolkit and app SDK on wgpu |
| `crates/slopos-shell`, `slopos-session` | Wayland shell and session |
| `crates/slopos-vision*` | On-device vision library, protocol and daemon |
| `apps/` | The earlier Finder, Preview, Settings, Terminal, TextEdit and Software apps |

## Build and test

Install the packages listed in `.github/workflows/wayland.yml`, then from this
directory:

```bash
cargo test --workspace --locked
CARGO_TARGET_DIR="$PWD/target" bash scripts/verify-compositor-headless-runtime.sh
```

One font test needs a non-root user.

## What is verified

The headless protocol smoke covers registry, popups, clipboard, primary
selection, drag and drop and text input with real clients.

**Not verified:** on-screen rendering, the nested X11 backend (it needs DRI3,
which Xvfb does not provide), DRM/KMS, XWayland, real input devices and any
hardware. Treat everything outside the headless smoke as untested.

## Known duplication

The root workspace has newer versions of several of these pieces (`slopos-ui`,
the native apps). Which toolkit the compositor desktop uses is an open decision.
Do not copy code between the two without tests.
