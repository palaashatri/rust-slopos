# Developing SLOPOS-I

## Prerequisites

Ubuntu or Debian:

```bash
sudo apt-get install -y build-essential pkg-config libx11-dev libxrandr-dev \
  libssl-dev libdbus-1-dev
# For the session smoke test and the X11 QA scripts:
sudo apt-get install -y xvfb openbox xdotool imagemagick dbus-x11 pcmanfm
```

The Rust version is pinned in `rust-toolchain.toml` (currently 1.99.0); `rustup` installs it on first use.

## Everyday checks

These are the commands CI runs (`.github/workflows/ci.yml`):

```bash
cargo metadata --locked --format-version 1 --no-deps > /dev/null   # Cargo.lock matches Cargo.toml
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

python3 -m venv .venv && .venv/bin/pip install -r qa/requirements-architecture.txt
.venv/bin/python -m pytest -q scripts/test_check_architecture.py \
  scripts/test_classic_source_mapping.py scripts/test_release_runner_inventory.py
python3 scripts/check-architecture.py          # apps/ must not depend on GTK
python3 scripts/check-classic-source-mapping.py
python3 scripts/check-release-runner-inventory.py

cargo build --workspace --locked
bash scripts/smoke-session.sh                  # real session under Xvfb, ~30 s
bash scripts/run-calculator-qa.sh --bin-dir target/debug   # Calculator via keyboard, pointer and AT-SPI
```

`smoke-session.sh` uses display `:97` (override with `SMOKE_DISPLAY`) and a throwaway `HOME`. It checks:

- the menu bar and the Dock appear;
- a menu opens;
- Calculator opens, the Dock adds a tile for it, and destroying its window ends the process;
- logging out ends every session process.

It writes screenshots and logs to `artifacts/smoke/` and is safe to run on a desktop machine.

`run-calculator-qa.sh` uses display `:93` (`CALC_QA_DISPLAY`), its own AT-SPI bus and Openbox with the SLOPOS `rc.xml`, at scales 1 and 2 (`CALC_QA_SCALES`). It launches Calculator from its desktop entry and checks, through AT-SPI:

- the window, the result label's text and the 19 named keys;
- typed sums, Escape, Backspace, Delete, F9, Return and division by zero;
- Tab and Shift+Tab focus, and Space on the focused key;
- pointer clicks at the centres AT-SPI reports, so wrong accessible geometry fails;
- the AT-SPI Click action;
- that the live window is pixel-identical to `--snapshot`, and that Super+Q ends the process.

`--deb FILE` runs the same checks on a package's desktop entry and binary, extracted into a throwaway root. `CALC_QA_BASELINE_BIN` compares renders with an earlier build and writes a diff image for review. Output goes to `artifacts/calculator-qa/`. It needs `at-spi2-core`, `python3-gi` and `gir1.2-atspi-2.0`; it picks whichever `python3*` loads the AT-SPI bindings.

`slopos-text-editor`'s `permission_denied_is_reported_for_a_read_only_folder_and_an_unreadable_file` fails when the tests run as root, because root ignores file permissions. Run the tests as an ordinary user, as CI does.

### Dependency audit

`.github/workflows/audit.yml` runs when a manifest, a lockfile or `deny.toml` changes, and weekly. To run it here (the version is the one the workflow installs):

```bash
cargo install cargo-deny --locked --version 0.22.3
(status=0
for workspace in . wayland; do
  cargo deny --manifest-path "$PWD/$workspace/Cargo.toml" --config "$PWD/deny.toml" check advisories bans sources || status=1
done
exit "$status")
```

## Running things from the source tree

| What | Command |
|---|---|
| Calculator | `cargo run -p slopos-calculator` |
| Files | `cargo run -p slopos-files -- /home/user` |
| Volume Mixer | `cargo run -p slopos-volume-mixer` |
| Files snapshot (no X server) | `cargo run -p slopos-files -- --snapshot files.png /tmp` |
| Image Viewer proof (PNG/SVG) | `cargo run -p slopos-image-viewer -- /path/to/sample.png` |
| Image Viewer headless screenshot | `cargo run -p slopos-image-viewer -- --snapshot preview.png /path/to/sample.png` |
| Calculator, headless PNG | `cargo run -p slopos-calculator -- --snapshot calc.png` |
| Component gallery | `cargo run -p slopos-ui-gallery -- --component buttons --scale 2` |
| Menu bar and Dock on the current display | `cargo run -p slopos-shell` |
| Whole session in a nested X server | `Xephyr :5 -screen 1280x800 & DISPLAY=:5 SLOPOS_SESSION_BIN=$PWD/target/debug/slopos-session dbus-run-session -- scripts/start-slopos-i` |

These environment variables change a session's behaviour:

| Variable | Effect |
|---|---|
| `SLOPOS_SCALE` / `GDK_SCALE` | Integer UI scale, 1 to 4. |
| `SLOPOS_ICON_THEME` | Icon theme for toolkit apps. The default is `SLOPOS-Platinum`. |
| `SLOPOS_NO_COMPOSITOR` | Do not start picom/xcompmgr. |
| `SLOPOS_NO_DOCK` | Start the session without the Dock. |
| `SLOPOS_NO_DESKTOP` | Start the session without the desktop icons window (the root picture stays). |
| `SLOPOS_OPENBOX_CONFIG` | Use this Openbox rc file. |
| `RUST_LOG=debug` | Verbose logs. |

## Writing a toolkit app

1. Create `apps/<name>` and add it to the workspace `members`.
2. Depend on `slopos-ui` (and `slopos-core` if needed). Do not depend on GTK; the architecture check fails if you do.
3. Implement `slopos_ui::platform::App`:
   - `event` handles input and uses `Control` to request a redraw, start timers or quit;
   - `paint` draws the whole window into the `RasterSurface`;
   - `accessibility` returns an AccessKit tree, so screen readers can use the app.
4. Keep app logic in a plain module with unit tests (see `apps/calculator/src/engine.rs`). Test the UI by sending events and checking pixels (see `apps/calculator/src/main.rs`).
5. Add a `packaging/<app>.desktop` entry, install it in `packaging/debian/rules`, `packaging/arch/PKGBUILD` and `install.sh`, and add the binary to the payload lists in the package workflows and QA scripts.

A missing control belongs in `crates/slopos-ui/src/controls`, with its own state machine and tests, not inside one app.

## Longer QA

The scripts in `scripts/run-*-qa.sh` drive heavier X11, AT-SPI, multi-monitor, resolution, packaging and recovery checks. They run nightly in `.github/workflows/qa.yml`, and you can start them by hand with *Run workflow*. Read a script before running it locally: several use fixed displays (`:90`, `:95`) and name-based `pkill`, so run them one at a time on a machine where that is safe.

The ISO, installed-VM, recovery and hardware-contract workflows run weekly and on demand.

### Journeys in `scripts/qa`

CI syntax-checks all of them on every PR. "Nightly" is the native-journeys job of `.github/workflows/qa.yml`, "every PR" is `.github/workflows/ci.yml`.

| Script | Run by |
| --- | --- |
| `control-panels-journey.sh` | nightly |
| `launcher-search.sh` | nightly |
| `dock-autohide.sh` | every PR (smoke test) and nightly |
| `dock-keyboard.sh` | nightly |
| `dock-previews.sh` | nightly |
| `panels-dock.sh` | every PR (smoke test) and nightly |
| `desktop-ops.sh` | nightly |
| `desktop-dnd.sh` | nightly |
| `files-large-network.sh` | nightly |
| `files-signin.sh` | nightly |
| `image-viewer.sh` | nightly |
| `media-player.sh` | nightly |
| `portal-runtime.sh` | nightly |
| `screenshot-runtime.sh` | nightly |
| `workspaces.sh` | nightly |
| `text-editor-journey.sh` | nightly |
| `supervisor-wakeups.sh` | nightly |
| `ui-scale.sh` | nightly |
| `topbar-shell.sh` | nightly |
| `topbar-mixer.sh` | every PR (smoke test) and nightly |
| `volume-mixer.sh` | every PR (smoke test) and nightly |
| `lock-runtime.sh` | every PR (root) |
| `polkit-runtime.sh` | every PR (root, in a login session) |
| `app-runtime.sh` | by hand: `app-runtime.sh BIN_DIR OUT_DIR APP` checks that one app starts, draws and closes |
| `vm-review.sh` | by hand: boots a live ISO in QEMU for a review (see [vm-review.md](vm-review.md)) |

## Packages and releases

- `nightly.yml` builds packages on pushes to `main`, its daily schedule, and manual dispatch. Runs whose ref is `main` publish them, with SHA256SUMS, to the rolling [`nightly`](https://github.com/palaashatri/rust-slopos/releases/tag/nightly) pre-release.
- Local Debian build: `cp -a packaging/debian debian && dpkg-buildpackage --build=binary --no-sign`.
- Local Arch build: `cd packaging/arch && makepkg`.

## Where to look

| Task | Start here |
|---|---|
| How the pieces fit | [architecture.md](architecture.md) |
| Target behaviour of a component or app | [CONTRACT.md](CONTRACT.md) → the area file |
| Design rules and review checklist | [contract §5.2](contract/02-design.md) |
| What was verified, when | [ledger](contract/ledger.md) |

## P1 and recovered code

Read [P1 X11 release milestones](p1-x11-release.md) before assigning new
application work, and [the preservation manifest](branch-preservation.md)
before importing historical source. The existing Design Bible is
[contract/02-design.md §5.2](contract/02-design.md).

The first native Image Viewer remains a PNG/SVG proof. This branch also
adds its freedesktop launcher, MIME association and package/install script
entries, but real file-opening/packaging QA and additional image codecs
must pass before it is reported as a shipped photo viewer.

### Files

`apps/files` browses, copies, moves, renames and trashes files; the Native
Files section of [architecture.md](architecture.md) lists its safety rules.
All disk work runs off the UI thread. Its tests use temporary folders and a
private `XDG_DATA_HOME`, never your real Trash.
Run `cargo test -p slopos-files --locked` and
`cargo test -p slopos-ui --locked`, then execute and visually inspect the
[specific X11 QA plan](p1-files-live-qa.md) inside an isolated Linux VM.
Do not call this app release-ready because a snapshot or Cargo test exists.
