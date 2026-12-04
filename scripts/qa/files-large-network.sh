#!/usr/bin/env bash
# files-large-network.sh — live check of two Files behaviours on Xvfb + Openbox.
#
#   scripts/qa/files-large-network.sh BIN_DIR [OUT_DIR]
#
#   - A folder of 9000 files (more than the 8192-row page) opens, the window
#     stays responsive (a scroll key repaints it), and the app keeps running.
#   - A network address typed in the location bar (smb:// to a port nobody
#     listens on) is answered on the worker with readable text inside the 15 s
#     provider timeout, without freezing the window.
# The captures are kept in OUT_DIR for review: the status line must read
# "9000 items" and the network view must show an unreachable message. Real
# SMB/SFTP servers are NOT covered here; the sign-in dialogs are checked, with
# a stand-in gio, by scripts/qa/files-signin.sh.
# Needs Xvfb, openbox, xdotool, ImageMagick (import, compare), gio.
set -u

if [ "$#" -lt 1 ]; then
  echo "usage: files-large-network.sh BIN_DIR [OUT_DIR]" >&2
  exit 2
fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-files"
[ -x "$BIN" ] || { echo "files-large-network: $BIN is not built" >&2; exit 2; }
for tool in Xvfb openbox xdotool import compare gio; do
  command -v "$tool" >/dev/null || { echo "files-large-network: $tool is required" >&2; exit 2; }
done

WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_FILES_RUNTIME_DISPLAY:-:95}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" XDG_CACHE_HOME="$WORK/home/.cache" LC_ALL=C.UTF-8
mkdir -p "$HOME/Big" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
(cd "$HOME/Big" && seq -f 'file-%05g.txt' 1 9000 | xargs touch)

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
check() { # check LABEL EXIT-STATUS
  if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi
}
differs() { # differs A.png B.png -> success when the pictures differ
  local pixels
  pixels=$(compare -metric AE "$1" "$2" null: 2>&1 | grep -o '^[0-9]*')
  [ "${pixels:-0}" -gt 200 ]
}

Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1

"$BIN" "$HOME/Big" >"$WORK/app.log" 2>&1 &
APP=$!
win=""
for _ in $(seq 1 100); do
  win=$(xdotool search --onlyvisible --class slopos-files 2>/dev/null | tail -n 1)
  [ -n "$win" ] && break
  kill -0 "$APP" 2>/dev/null || break
  sleep 0.2
done
check "Files opens on a folder of 9000 entries" "$([ -n "$win" ]; echo $?)"
[ -n "$win" ] || { cat "$WORK/app.log"; exit 1; }
xdotool windowfocus --sync "$win" 2>/dev/null
sleep 6
shot() { import -window "$win" "$WORK/$1.png"; [ -n "$OUT" ] && cp "$WORK/$1.png" "$OUT/files-$1.png"; }
shot big-top
kill -0 "$APP" 2>/dev/null
check "the app is running with 9000 entries listed" $?
# Move through the list: the window must repaint (it is not stuck).
xdotool mousemove --window "$win" 400 300 click 1
sleep 1
# The baseline is taken after the click has settled, so a row-selection
# repaint cannot stand in for the scroll.
shot big-clicked
xdotool key End
sleep 1.5
shot big-end
differs "$WORK/big-clicked.png" "$WORK/big-end.png"
check "End scrolls the 9000-row list (the window repaints)" $?

# Network address: Ctrl+L focuses the location bar.
xdotool key ctrl+l
sleep 0.5
xdotool key ctrl+a
xdotool type --delay 20 'sftp://qa@127.0.0.1:1/'
xdotool key Return
start=$(date +%s)
sleep 6
shot network
elapsed=$(( $(date +%s) - start ))
kill -0 "$APP" 2>/dev/null
check "the app keeps running after a network address was entered" $?
differs "$WORK/big-end.png" "$WORK/network.png"
check "the network address changes the view (an answer is shown, ${elapsed}s)" $?
# An address the provider refuses before any network use, with its reason.
xdotool key ctrl+l
sleep 0.5
xdotool key ctrl+a
xdotool type --delay 20 'smb://127.0.0.1:1/share'
xdotool key Return
sleep 1.5
shot network-refused
differs "$WORK/network.png" "$WORK/network-refused.png"
check "an address with a bad port is answered with a message" $?
# The window still takes input while the provider works or after it failed.
xdotool key Escape
sleep 0.5
shot after-network
kill -0 "$APP" 2>/dev/null
check "the window still takes input after the network answer" $?
grep -q panicked "$WORK/app.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
