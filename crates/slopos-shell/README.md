# SLOPOS shell (`slopos-shell`)

The menu bar across the top of the screen and the Dock at the bottom, in one
program. `slopos-session` starts it and starts it again if it ends.

![Files' View menu, shown in the menu bar](screenshots/files-view-menu.png)

*Captured 2026-11-27 (`scripts/capture-p1-screenshots.sh`), before the icons and
the bar were redrawn. Files' menus appear in the bar, not in the window.*

![The Dock, cropped from the desktop capture](screenshots/dock.png)

*Captured 2026-11-27: six pinned applications and no windows open.*

## Features

**Menu bar**

- The System menu: About, Control Panels, Software, Volume Mixer, Desktop
  Picture, the appearance choices, Switch User, Log Out, Restart and Shut Down
  (with confirmation).
- The focused window's own menus, after a menu with the application's name.
  Desktop menus (File, View, Special, Help) show when the desktop has the focus.
- Status icons with popovers: sound and the Volume Mixer, network, Bluetooth,
  battery, notices, desktops and the clock. A missing service says so.
- Find Applications: Super+Space. Ctrl+F2 opens the System menu.
- Notices as toasts under the bar's right end, with a history.

**Dock**

- Pinned applications, from `~/.config/slopos-i/dock-pins` (one desktop id per
  line; without the file, one installed application for each role), then the
  other running ones.
- A click starts an application, raises its top window, or cycles through its
  windows. A middle-click starts another instance. One dot per window, up to
  three; amber when a window asks for attention.
- Resting on a tile shows pictures of its windows. Ctrl+F3 works the Dock from
  the keyboard.
- Auto-hide, off by default: the right-click menu, Control Panels or
  `slopos-shell --autohide on|off`.

## How it works

- `src/main.rs`: the commands, starting both surfaces, and looking after the Dock.
- `src/bar/` and `src/dock/`: the two surfaces. Each has its own window, X
  connection and event loop, so a slow moment in one does not freeze the other.
- What they share is kept once: the installed applications (`src/apps.rs`), the
  open windows (`src/windows.rs`), signals (`src/signals.rs`), waking a surface
  from a thread (`src/wake.rs`) and the toolkit's fonts.
- If the Dock fails, only the Dock starts again, and it knows the open windows at
  once. If the menu bar fails, the program ends and the session starts it again,
  Dock included.
- The windows keep the classes `slopos-topbar` and `slopos-dock`, from when these
  were two programs, so window rules and scripts still match.

| Signal | What it does |
|---|---|
| `SIGUSR1` | opens or closes Find Applications (Openbox sends it) |
| `SIGUSR2` | opens the System menu |
| `SIGHUP` | reads the Dock's saved settings again |

## Running it

```sh
cargo run --locked -p slopos-shell        # on a running X session
slopos-shell --autohide on                # save it, and tell the running shell
slopos-shell --pin-defaults               # write the default pins to the pin file
slopos-shell --media-key volume-up        # what the volume and brightness keys run
```

`SLOPOS_NO_DOCK=1` leaves the Dock out.

## Tests

```sh
cargo test -p slopos-shell
bash scripts/smoke-session.sh             # both surfaces, and recovery, in a real session
bash scripts/qa/topbar-shell.sh target/debug
bash scripts/qa/dock-previews.sh target/debug
bash scripts/qa/dock-autohide.sh
```

## Status and limits

- Not built: a bar or Dock on each monitor, drag to reorder, and pinning from the
  Dock itself.
- A saved auto-hide choice from Control Panels applies when the Dock next starts.
- If the menu bar keeps failing, the session leaves the whole shell alone for five
  minutes, so the Dock is gone for that time too. The Openbox menu still works.
- X11 lets any program set another window's class and menus, so the bar cannot
  prove that an application's name and its menus come from the same program.
