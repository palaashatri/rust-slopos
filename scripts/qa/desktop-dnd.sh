#!/usr/bin/env bash
# desktop-dnd.sh — live drag and drop between the desktop and a Files window.
#
#   scripts/qa/desktop-dnd.sh BIN_DIR [OUT_DIR]
#
# Runs slopos-shell (for the desktop; the Dock left out) and slopos-files on
# Xvfb + Openbox and drags a desktop icon onto the Files window with the pointer,
# speaking XDND between them:
#   - a file dragged onto empty space in Files is copied into its folder, and
#     stays on the desktop;
#   - a file dragged onto a folder row is copied into that folder;
#   - a name that already exists is not overwritten (the Skip/Keep Both/Replace
#     question is shown instead);
#   - releasing a drag over no other window still moves the icon on the desktop.
# Drops from or to other toolkits (GTK, Qt) and real HiDPI screens are NOT
# covered. Needs Xvfb, openbox, xdotool, dbus-run-session, ImageMagick import.
set -u
if [ "$#" -lt 1 ]; then echo "usage: desktop-dnd.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
if [ -z "${SLOPOS_DND_RUNTIME_IN_BUS:-}" ]; then
  exec env SLOPOS_DND_RUNTIME_IN_BUS=1 dbus-run-session -- "$0" "$BIN_DIR" "$OUT"
fi
for bin in slopos-shell slopos-files; do
  [ -x "$BIN_DIR/$bin" ] || { echo "desktop-dnd: $BIN_DIR/$bin is not built" >&2; exit 2; }
done
for tool in Xvfb openbox xdotool import; do
  command -v "$tool" >/dev/null || { echo "desktop-dnd: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_DND_RUNTIME_DISPLAY:-:92}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" XDG_CACHE_HOME="$WORK/home/.cache" LC_ALL=C.UTF-8
mkdir -p "$HOME/Desktop" "$HOME/Target/Inner" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
printf 'from the desktop\n' >"$HOME/Desktop/a.txt"
printf 'desktop b\n' >"$HOME/Desktop/b.txt"
printf 'already here\n' >"$HOME/Target/b.txt"
FAILED=0
XVFB= OPENBOX= DESK= FILES=
cleanup() {
  for p in "$FILES" "$DESK" "$OPENBOX" "$XVFB"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }
shot() { [ -n "$OUT" ] && import -window root "$OUT/dnd-$1.png"; }
# Icons fill the right-hand column from the top in name order: Home, a.txt,
# b.txt, Trash (the same cells desktop-ops.sh uses).
col=1232; a_y=175; b_y=269

Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
SLOPOS_NO_DOCK=1 "$BIN_DIR/slopos-shell" >"$WORK/desktop.log" 2>&1 &
DESK=$!
sleep 2
"$BIN_DIR/slopos-files" "$HOME/Target" >"$WORK/files.log" 2>&1 &
FILES=$!
win=""
for _ in $(seq 1 75); do
  win=$(xdotool search --onlyvisible --class slopos-files 2>/dev/null | tail -n 1)
  [ -n "$win" ] && break
  sleep 0.2
done
check "Files opens beside the desktop" "$([ -n "$win" ]; echo $?)"
[ -n "$win" ] || { cat "$WORK/files.log"; exit 1; }
xdotool windowmove "$win" 40 40
sleep 2
shot start
# The window is aware: XdndAware (type ATOM, value 5, which xprop prints as the
# atom BITMAP) is set on it.
xprop -id "$win" XdndAware 2>/dev/null | grep -q "XdndAware(ATOM) = BITMAP"
check "the Files window announces XdndAware version 5" $?

drag_to() { # drag_to FROM_Y TO_X TO_Y : press an icon, move over steps, release
  xdotool mousemove $col "$1" mousedown 1
  sleep 0.3
  xdotool mousemove_relative -- -40 0
  sleep 0.2
  xdotool mousemove_relative -- -200 0
  sleep 0.2
  xdotool mousemove "$2" "$3"
  sleep 0.5
  shot "over-$4"
  xdotool mouseup 1
  sleep 2
}

# 1. Onto empty space in the Files list (below the rows): copy into Target.
drag_to $a_y 500 400 empty
[ -e "$HOME/Target/a.txt" ] && grep -q "from the desktop" "$HOME/Target/a.txt"
check "a file dropped on empty space is copied into the Files folder" $?
[ -e "$HOME/Desktop/a.txt" ]
check "the original stays on the desktop (a drop copies)" $?
shot after-empty

# 2. Onto a folder row: copy into that folder. The window lists Inner first,
# at y=121 on the screen with the window at 40,40 (the menu bar holds Files'
# menus, so the window has no menu row of its own).
drag_to $a_y 300 121 folder
shot after-folder
[ -e "$HOME/Target/Inner/a.txt" ]
check "a file dropped on a folder row is copied into that folder" $?

# 3. A name that exists is never overwritten silently.
drag_to $b_y 500 400 clash
sleep 0.5
shot clash-dialog
grep -q "already here" "$HOME/Target/b.txt"
check "an existing name is not overwritten by the drop" $?
xdotool key Escape
sleep 0.5

# 4. Released over no other window: the icon moves on the desktop as before.
before=$(ls -1 "$HOME/.config/slopos-i" 2>/dev/null | wc -l)
xdotool mousemove $col $b_y mousedown 1
sleep 0.3
xdotool mousemove_relative -- -300 0
sleep 0.2
xdotool mousemove_relative -- -300 -20
sleep 0.4
xdotool mouseup 1
sleep 1.5
[ -e "$HOME/Desktop/b.txt" ]
check "a drag that no window takes leaves the file on the desktop" $?
grep -q "desktop b" "$HOME/Desktop/b.txt"
check "its content is intact" $?
kill -0 "$DESK" 2>/dev/null && kill -0 "$FILES" 2>/dev/null
check "both programs are still running" $?
grep -q panicked "$WORK/desktop.log" "$WORK/files.log"
[ $? -ne 0 ]
check "no panic in either log" $?
exit "$FAILED"
