#!/usr/bin/env bash
# desktop-ops.sh — live check of desktop icon rename and Move to Trash.
#
#   scripts/qa/desktop-ops.sh BIN_DIR [OUT_DIR]
#
# Runs slopos-shell (menu bar and desktop, the Dock left out) on Xvfb + Openbox
# with two files in ~/Desktop and checks on disk, as a person would:
#   - F2 renames a file; renaming onto an existing name shows an error and
#     replaces nothing;
#   - Delete moves a file to the Trash (~/.local/share/Trash/files);
#   - dragging a file onto the Trash icon moves it there too.
# Drag and drop between the desktop and Files windows is checked by
# scripts/qa/desktop-dnd.sh. Needs Xvfb, openbox, xdotool, xmodmap, dbus-run-session,
# ImageMagick import.
set -u
. "$(dirname "$0")/x11-lib.sh"
if [ "$#" -lt 1 ]; then echo "usage: desktop-ops.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
if [ -z "${SLOPOS_DESKTOP_RUNTIME_IN_BUS:-}" ]; then
  exec env SLOPOS_DESKTOP_RUNTIME_IN_BUS=1 dbus-run-session -- "$0" "$BIN_DIR" "$OUT"
fi
BIN="$BIN_DIR/slopos-shell"
[ -x "$BIN" ] || { echo "desktop-ops: $BIN is not built" >&2; exit 2; }
for tool in Xvfb openbox xdotool xmodmap import; do
  command -v "$tool" >/dev/null || { echo "desktop-ops: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_DESKTOP_RUNTIME_DISPLAY:-:89}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME/Desktop" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
printf 'first\n' >"$HOME/Desktop/a.txt"
printf 'second\n' >"$HOME/Desktop/b.txt"
TRASH="$XDG_DATA_HOME/Trash/files"
FAILED=0
XVFB= OPENBOX= APP=
cleanup() {
  [ -n "$APP" ] && kill "$APP" 2>/dev/null
  [ -n "$OPENBOX" ] && kill "$OPENBOX" 2>/dev/null
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }
shot() { [ -n "$OUT" ] && import -window root "$OUT/desktop-$1.png"; }
# Icons fill the right-hand column from the top in name order: Home, a.txt,
# b.txt, Trash. The names below keep that order, so the cells stay put.
col=1232; a_y=175; b_y=269; trash_y=363

Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
SLOPOS_NO_DOCK=1 "$BIN" >"$WORK/app.log" 2>&1 &
APP=$!
sleep 3
shot start
kill -0 "$APP" 2>/dev/null
check "the desktop starts with two files on it" $?

# Rename a.txt to a2.txt.
xdotool mousemove $col $a_y click 1
sleep 0.5
xdotool key "$(keycode_of F2)"
sleep 1
shot rename-dialog
xdotool key ctrl+a
xdotool type --delay 30 'a2.txt'
xdotool key Return
sleep 1.5
[ -e "$HOME/Desktop/a2.txt" ] && [ ! -e "$HOME/Desktop/a.txt" ] && grep -q first "$HOME/Desktop/a2.txt"
check "F2 renames a.txt to a2.txt and keeps its content" $?
shot renamed

# Rename b.txt onto the existing a2.txt: refused, nothing replaced.
xdotool mousemove $col $b_y click 1
sleep 0.5
xdotool key "$(keycode_of F2)"
sleep 1
xdotool key ctrl+a
xdotool type --delay 30 'a2.txt'
xdotool key Return
sleep 1.5
shot clash
[ -e "$HOME/Desktop/b.txt" ] && grep -q second "$HOME/Desktop/b.txt" && grep -q first "$HOME/Desktop/a2.txt"
check "renaming onto an existing name replaces nothing" $?
xdotool key Return
sleep 0.7
kill -0 "$APP" 2>/dev/null
check "the desktop is still running after the refused rename" $?

# Delete moves b.txt to the Trash.
xdotool mousemove $col $b_y click 1
sleep 0.5
xdotool key Delete
sleep 1.5
[ ! -e "$HOME/Desktop/b.txt" ] && [ -e "$TRASH/b.txt" ] && grep -q second "$TRASH/b.txt"
check "Delete moves b.txt to the Trash" $?
shot trashed

# Drag a2.txt onto the Trash icon, which moved up into b.txt's cell.
sleep 1
xdotool mousemove $col $a_y mousedown 1
sleep 0.3
xdotool mousemove_relative 0 30 mousemove_relative 0 40 mousemove_relative 0 20
xdotool mousemove $col $b_y
sleep 0.4
shot drag
xdotool mouseup 1
sleep 1.5
shot dragged
[ ! -e "$HOME/Desktop/a2.txt" ] && [ -e "$TRASH/a2.txt" ] && grep -q first "$TRASH/a2.txt"
check "dragging a2.txt onto the Trash icon moves it to the Trash" $?
grep -q panicked "$WORK/app.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
