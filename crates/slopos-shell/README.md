# SLOPOS shell (`slopos-shell`)

The menu bar across the top of the screen, the Dock at the bottom and the
desktop behind the windows, in one program. `slopos-session` starts it and
starts it again if it ends.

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

**Desktop**

![The desktop with its icons and the top bar's desktop menus](screenshots/desktop.png)

*Captured 2026-11-27: Home, Projects and Welcome.txt from `~/Desktop`, Trash,
the top bar's desktop menus, and the Dock.*

![The desktop's context menu](screenshots/desktop-context-menu.png)

*Right-click on empty desktop: New Folder, Change Desktop Picture… and Open
Desktop in Files.*

- Shows the root picture that `slopos-session` paints. It reads the picture again
  when the root changes, and follows screen-size changes. The screen looks the
  same with or without the desktop.
- Icons for Home, removable volumes under `/media` and `/run/media`, the items of
  `XDG_DESKTOP_DIR` (hidden files skipped, at most 400) and the Trash (full or
  empty). They start in the top-right corner; where you drag them to is kept in
  `~/.config/slopos-i/desktop-positions`.
- Click, Ctrl-click, arrow keys and type-to-select. Double-click, Return or
  Ctrl+O opens: folders, volumes and Home in Files, the Trash as
  `slopos-files --trash`, files in their default application.
- Ctrl+Shift+N makes a folder, F2 renames, Delete moves to the Trash. Files can
  be dragged to and from other programs, and onto folders and the Trash.
- A right click opens New Folder, Change Desktop Picture… and Open Desktop in
  Files.

## How it works

- `src/main.rs`: the commands, starting the surfaces, and looking after the Dock
  and the desktop.
- `src/bar/`, `src/dock/` and `src/desktop/`: the three surfaces. Each has its
  own window, X connection and event loop, so a slow moment in one does not
  freeze the others.
- What they share is kept once: the installed applications (`src/apps.rs`), the
  open windows (`src/windows.rs`), signals (`src/signals.rs`), waking a surface
  from a thread (`src/wake.rs`) and the toolkit's fonts.
- If the Dock or the desktop fails, only that one starts again; a new Dock knows
  the open windows at once. If the menu bar fails, the program ends and the
  session starts it again, Dock and desktop included.
- The desktop refreshes on events: inotify on the desktop folder and the Trash,
  `/proc/self/mountinfo` for mounts, the root window for the picture. Its watcher
  threads end with it.
- The windows keep the classes `slopos-topbar`, `slopos-dock` and
  `slopos-desktop`, from when these were separate programs, so window rules and
  scripts still match.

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

`SLOPOS_NO_DOCK=1` leaves the Dock out, `SLOPOS_NO_DESKTOP=1` the desktop.

## Tests

```sh
cargo test -p slopos-shell
bash scripts/smoke-session.sh             # the surfaces, and recovery, in a real session
bash scripts/qa/desktop-ops.sh target/debug
bash scripts/qa/desktop-dnd.sh target/debug
bash scripts/qa/topbar-shell.sh target/debug
bash scripts/qa/dock-previews.sh target/debug
bash scripts/qa/dock-autohide.sh
```

## Status and limits

- Not built: a bar, Dock or desktop on each monitor, drag to reorder and pinning
  in the Dock, and mounting unmounted volumes from the desktop.
- A saved auto-hide choice from Control Panels applies when the Dock next starts.
- If the menu bar keeps failing, the session leaves the whole shell alone for five
  minutes, so the Dock and the desktop icons are gone for that time too. The
  Openbox menu still works.
- X11 lets any program set another window's class and menus, so the bar cannot
  prove that an application's name and its menus come from the same program.
