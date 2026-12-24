#!/usr/bin/env bash
# panels-dock.sh — live check that the Dock panel saves the Dock's configuration
# and that a running Dock applies it at once.
#
#   scripts/qa/panels-dock.sh BIN_DIR [OUT_DIR]
#
# Starts slopos-shell for its Dock and opens slopos-control-panels on its Dock
# panel (--dock) on Xvfb + Openbox in a throwaway home. Clicks "Hide the Dock
# automatically", reads $XDG_CONFIG_HOME/slopos-i/dock.conf, the file the Dock
# itself reads, and waits for the running Dock to give up its strut; then clicks
# again and checks both go back. Needs Xvfb, openbox, xdotool, xprop,
# ImageMagick import.
set -u
if [ "$#" -lt 1 ]; then echo "usage: panels-dock.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-control-panels"
for bin in "$BIN" "$BIN_DIR/slopos-shell"; do
  [ -x "$bin" ] || { echo "panels-dock: $bin is not built" >&2; exit 2; }
done
for tool in Xvfb openbox xdotool xprop import; do
  command -v "$tool" >/dev/null || { echo "panels-dock: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
CONF="$XDG_CONFIG_HOME/slopos-i/dock.conf"
FAILED=0
XVFB= OPENBOX= APP= SHELL_PID=
cleanup() {
  [ -n "$APP" ] && kill "$APP" 2>/dev/null
  [ -n "$SHELL_PID" ] && kill "$SHELL_PID" 2>/dev/null
  [ -n "$OPENBOX" ] && kill "$OPENBOX" 2>/dev/null
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
# A message with $(...) in it replaces $?, so such a check passes rc=$? instead.
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }
. "$(dirname "$0")/xvfb-lib.sh"
start_xvfb "$WORK/xvfb.log" || exit 2
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
# The height the Dock reserves at the bottom of the screen: 0 while it hides.
dock_strut() {
  local dock
  dock=$(xdotool search --name '^SLOPOS Dock$' 2>/dev/null | head -n 1)
  [ -n "$dock" ] && xprop -id "$dock" _NET_WM_STRUT_PARTIAL 2>/dev/null |
    sed -n 's/.*= //p' | awk -F', ' '{print $4}'
}
strut_becomes() { # zero|reserved
  local now
  for _ in $(seq 1 50); do
    now=$(dock_strut)
    case "$1:${now:-none}" in
      zero:0) return 0 ;;
      reserved:none | reserved:0) ;;
      reserved:*) return 0 ;;
    esac
    sleep 0.1
  done
  return 1
}
SLOPOS_NO_DESKTOP=1 "$BIN_DIR/slopos-shell" >"$WORK/shell.log" 2>&1 &
SHELL_PID=$!
strut_becomes reserved
check "the running Dock reserves its strip" $?
"$BIN" --dock >"$WORK/app.log" 2>&1 &
APP=$!
win=""
for _ in $(seq 1 75); do
  win=$(xdotool search --onlyvisible --class slopos-control-panels 2>/dev/null | tail -n 1)
  [ -n "$win" ] && break
  sleep 0.2
done
check "Control Panels opens on the Dock panel" "$([ -n "$win" ]; echo $?)"
[ -n "$win" ] || { cat "$WORK/app.log"; exit 1; }
xdotool windowfocus --sync "$win" 2>/dev/null
sleep 3
[ -n "$OUT" ] && import -window "$win" "$OUT/panels-dock-before.png"
[ ! -e "$CONF" ] || ! grep -q 'autohide *= *\(true\|yes\|1\|on\)' "$CONF"
check "auto-hide starts off (no dock.conf, or it says off)" $?
xdotool mousemove --window "$win" 172 142 click 1
sleep 1.5
[ -n "$OUT" ] && import -window "$win" "$OUT/panels-dock-on.png"
grep -q 'autohide *= *\(true\|yes\|1\|on\)' "$CONF" 2>/dev/null
rc=$?
check "ticking the box saves autohide to dock.conf: $(tr '\n' ' ' <"$CONF" 2>/dev/null)" "$rc"
strut_becomes zero
rc=$?
check "the running Dock hides at once (strut $(dock_strut))" "$rc"
xdotool mousemove --window "$win" 172 142 click 1
sleep 1.5
[ -n "$OUT" ] && import -window "$win" "$OUT/panels-dock-off.png"
[ -e "$CONF" ] && ! grep -q 'autohide *= *\(true\|yes\|1\|on\)' "$CONF"
rc=$?
check "clearing the box turns it off in dock.conf: $(tr '\n' ' ' <"$CONF" 2>/dev/null)" "$rc"
strut_becomes reserved
rc=$?
check "the running Dock comes back at once (strut $(dock_strut))" "$rc"
kill -0 "$APP" 2>/dev/null
check "the app is still running" $?
kill -0 "$SHELL_PID" 2>/dev/null
check "the shell is still running" $?
grep -q panicked "$WORK/app.log" "$WORK/shell.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
