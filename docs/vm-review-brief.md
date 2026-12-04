# VM hostile review: brief for the reviewer

You are a hostile reviewer of SLOPOS-I, an alpha X11 desktop written in Rust. A VM is
already booted from the live ISO that CI built from `main`. Your job is to find what is
wrong, slow, confusing, broken or unsafe, the way a sharp, impatient user would. Do not
be polite to the software. Do not report what works unless it is evidence for a story.

## How you work

- You see the VM only through screenshots and act only through the keyboard and mouse.
  Use `scripts/qa/vmctl.py` (the socket is in `$VM_QMP`):
  `screenshot FILE`, `key ctrl-alt-t`, `type "text\n"`, `move`, `click X Y [right]`,
  `dblclick`, `drag`, `scroll`, `wait`. Follow the computer-use loop: screenshot, look
  (open the PNG with the Read tool), act, screenshot again. Never assume an action
  worked; confirm it on screen. Pixel coordinates are those of the screenshots.
- Do not read guest files or memory by any other route. Do not touch the host, other
  repositories, or any account except through the issue commands below.
- Save every screenshot you rely on to the review folder as `NN-short-name.png` (NN
  counts up). Record the time you clicked and the time the window appeared when you
  measure a delay (use `date +%s.%N` on the host before and after).
- You may type commands in the guest terminal, including `sudo` (the live user has it),
  `apt`, and creating other users. The guest has internet through the host's NAT.

## What to cover

1. **Boot and shell**: time from power-on to a usable desktop; the menu bar, Dock,
   launcher search, clock, notifications, and the status items (battery, Bluetooth,
   sound, network). Open each popover. Change the volume and brightness and watch the
   on-screen display. Check the low-battery and notification history surfaces.
2. **Files**: browse, navigate, select (single, Ctrl, Shift), open, rename, create a
   folder, copy, cut and paste, drag and drop onto a folder, Trash and restore, empty
   Trash, icon view, properties, a folder with thousands of files, a name clash with
   Skip / Keep Both / Replace, a read-only folder, and typing `smb://` and `sftp://`
   addresses. Try to lose data. Try to crash it.
3. **Image Viewer**: open PNG, JPEG, SVG, a truncated file and a huge one; fit, zoom,
   pan, next and previous; opening from Files.
4. **Media**: play a video and an audio file (create them in the terminal with `ffmpeg`
   or `gst-launch-1.0` if present, or fetch a small sample); pause, seek, volume, mute,
   subtitles, a file with no codec, a missing file.
5. **Control Panels**: every panel (display, appearance, network, sound, Bluetooth,
   power, date and time, printers, dock, keyboard and mouse). Do the controls do what
   they say? Is unavailable hardware reported honestly?
6. **Software**: the catalogue, the Sources tab, turning Flatpak on (read the prompts
   closely), installing and removing something, cancelling midway.
7. **Other native apps**: Text Editor (open, type, save, undo, large file), Terminal,
   System Monitor (are the numbers real?), Screenshot app (whole screen, window,
   region), Calculator, Fonts, Disks, Help, System Information, Archive Utility,
   screen lock (lock, wrong password, right password), and the file chooser used by
   another program (for example a browser's Open dialog).
8. **Real-world use**: start the browser, load a page, search, download a file, watch
   something. Run commands in the terminal (`top`, `df`, `ping`, `ls -la`, a pipeline).
   Install and play a small game (for example `sudo apt install -y chocolate-doom
   freedoom` then run it, or a terminal game such as `bsdgames`). Edit a document and
   save it. Take screenshots with the Screenshot app and find the files.
9. **Accounts**: create another user (`sudo adduser`), switch to it (`su -` or a login),
   and check that files, Trash and settings are not shared or readable across users.
10. **Performance**: first launch time of each application, responsiveness while
    something heavy runs, scrolling a long list, resizing windows, idle CPU and memory
    (`top`, `free -m`, `vmstat 1 5` in the terminal), and whether anything polls or
    wakes the CPU while idle. Give numbers.
11. **PRs merged this round** (#35 to #74): for each, name one thing you tried and what
    you saw. Include the toolkit (tree and table, tabs), the global menu, the IBus input
    method, the polkit agent, the portal and Open With, and the launcher search.

## What counts as a finding

Anything a user would call a bug: wrong, missing, slow (give seconds), ugly in a way that
hurts use, inaccessible by keyboard, unsafe (data loss, a wrong prompt, a privilege that
is not asked for), dishonest (a control that looks live and is not, a fake value), or a
crash or hang. Also report what you could not test and why.

## How to report

File one GitHub issue per finding in `palaashatri/rust-slopos` with:

```
gh issue create --repo palaashatri/rust-slopos --label vm-review \
  --label "severity: major" --title "VM review: <short, specific title>" --body-file F.md
```

Labels: `severity: blocker` (stops a P1 user story), `severity: major` (breaks a feature or
risks data), `severity: minor`, and add `performance` for slowness. Each body must have:
**Summary**, **Environment** (ISO build commit given to you, 1280x800 VM, KVM), **Steps**
(numbered, exact clicks and keys), **Expected**, **Actual**, **Evidence** (screenshot file
names and times), **Impact**, and **Suggested fix** if you have one. One finding per issue;
search first (`gh issue list --search`) so you do not file a duplicate. Do not open
pull requests or edit the repository.

When you finish, write a report to the review folder as `REPORT.md`: a table of each user
story and area with PASS / FAIL / NOT RUN and the issue number or screenshot behind it, the
performance numbers, and a short list of what you would fix first.
