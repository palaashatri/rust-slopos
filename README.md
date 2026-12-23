# SLOPOS-I

SLOPOS-I is an experimental Linux desktop environment with a compact design of its own on X11: grey chrome, coloured things, and a Day and a Night appearance. It is written in Rust: Openbox manages the windows, while SLOPOS provides the session, a global menu bar, desktop icons, a Dock and its own UI toolkit, with native applications built on it.

![A SLOPOS-I session: the menu bar at the top, Calculator in the middle, and the Dock at the bottom](docs/screenshots/session-dock-calculator.png)

![Files with the Places sidebar](docs/screenshots/p1/files.png)
![Control Panels on the Desktop page](docs/screenshots/p1/control-panels-desktop.png)

## Features

- A session supervisor that starts Openbox, the top bar, the desktop window, the Dock and an optional compositor; it restarts crashed components with backoff, re-applies display/keyboard/mouse settings at login, and logs out cleanly.
- A global menu bar with the System and desktop menus, the focused app's own menus, live sound/network/battery status and a clock.
- A Dock with pinned and running apps, a fuzzy launcher (Super+Space or Ctrl+F2), a notifications daemon and a desktop with icons for Home, volumes, your Desktop folder and the Trash.
- Native applications on the SLOPOS toolkit (no GTK): Files, Image Viewer, Media, Calculator, Control Panels and Software.
- A signed AppImage software catalogue with transactional install, update and remove.
- Ubuntu 24.04-based amd64 and arm64 live ISOs that boot straight into SLOPOS-I.

## Requirements

- Linux with X11 and Openbox to run a session.
- Rust: the version is pinned in `rust-toolchain.toml`; `rustup` installs it on first use.
- Ubuntu/Debian build dependencies: `build-essential pkg-config libx11-dev libxrandr-dev libssl-dev libdbus-1-dev`. For the session smoke test and the X11 QA scripts: `xvfb openbox xdotool imagemagick dbus-x11 pcmanfm`.

## Build

```bash
cargo build --workspace --locked
cargo test --workspace --locked
```

To build a live ISO: `sudo packaging/iso/build-live-iso.sh --arch amd64` (or `arm64`).

## Install

```bash
sudo ./install.sh --distro ubuntu   # or --distro arch
```

Installing changes system files, so use a disposable VM while SLOPOS is alpha. Building and running the tests is safe anywhere; see [docs/development.md](docs/development.md) for prerequisites and the full QA workflow.

## Run

Log out and pick **SLOPOS-I** in your display manager's X11 session list. Super+Space (or Ctrl+F2) opens the launcher. To run a session from the source tree, see [docs/development.md](docs/development.md).

## License

MIT. See [LICENSE](LICENSE). Third-party software and assets keep their own licenses; see [THIRD_PARTY_LICENSES.txt](THIRD_PARTY_LICENSES.txt).
