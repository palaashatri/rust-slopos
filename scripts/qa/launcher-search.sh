#!/usr/bin/env bash
# launcher-search.sh — live check of the top bar's search launcher (Super+Space).
#
#   scripts/qa/launcher-search.sh BIN_DIR [OUT_DIR]
#
# Runs slopos-topbar on Xvfb + Openbox in a throwaway home that holds one
# document. The launcher is opened with SIGUSR1 (what Openbox sends for
# Super+Space) and driven with the keyboard only:
#   - "budget" finds the document and Enter opens its folder in Files;
#   - "wifi" finds the Network settings panel and Enter opens Control Panels;
#   - "shut" finds Shut Down and Enter asks for confirmation (it does not
#     shut anything down), and Escape cancels it;
#   - Escape closes the launcher.
# A real session with many applications installed is NOT covered. Needs Xvfb,
# openbox, xdotool, dbus-run-session, ImageMagick (import, compare).
set -u
if [ "$#" -lt 1 ]; then echo "usage: launcher-search.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
if [ -z "${SLOPOS_LAUNCHER_RUNTIME_IN_BUS:-}" ]; then
  exec env SLOPOS_LAUNCHER_RUNTIME_IN_BUS=1 dbus-run-session -- "$0" "$BIN_DIR" "$OUT"
fi
for bin in slopos-topbar slopos-files slopos-control-panels; do
  [ -x "$BIN_DIR/$bin" ] || { echo "launcher-search: $BIN_DIR/$bin is not built" >&2; exit 2; }
done
for tool in Xvfb openbox xdotool import compare; do
  command -v "$tool" >/dev/null || { echo "launcher-search: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_LAUNCHER_RUNTIME_DISPLAY:-:90}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8 PATH="$BIN_DIR:$PATH"
mkdir -p "$HOME/Documents" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
printf 'numbers\n' >"$HOME/Documents/budget-report.txt"
FAILED=0
XVFB= OPENBOX= BAR=
cleanup() {
  pkill -P $$ 2>/dev/null
  [ -n "$BAR" ] && kill "$BAR" 2>/dev/null
  [ -n "$OPENBOX" ] && kill "$OPENBOX" 2>/dev/null
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }
shot() { import -window root "$WORK/$1.png"; [ -n "$OUT" ] && cp "$WORK/$1.png" "$OUT/launcher-$1.png"; }
differs() { local p; p=$(compare -metric AE "$1" "$2" null: 2>&1 | grep -o '^[0-9]*'); [ "${p:-0}" -gt 200 ]; }
window_of() { xdotool search --onlyvisible --class "$1" 2>/dev/null | tail -n 1; }
wait_window() { local w=""; for _ in $(seq 1 60); do w=$(window_of "$1"); [ -n "$w" ] && break; sleep 0.2; done; echo "$w"; }
close_window() { local w; w=$(window_of "$1"); [ -n "$w" ] && { xdotool windowfocus "$w" 2>/dev/null; xdotool key alt+F4; sleep 1; }; }

Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
RUST_LOG=info "$BIN_DIR/slopos-topbar" >"$WORK/bar.log" 2>&1 &
BAR=$!
sleep 3
shot idle
open_launcher() { kill -USR1 "$BAR"; sleep 1; }

open_launcher
shot open
differs "$WORK/idle.png" "$WORK/open.png"
check "SIGUSR1 opens the launcher" $?
xdotool type --delay 40 'budget'
sleep 0.8
shot budget
differs "$WORK/open.png" "$WORK/budget.png"
check "typing a file name narrows the results" $?
xdotool key Return
files=$(wait_window slopos-files)
check "Enter on the file result opens its folder in Files" "$([ -n "$files" ]; echo $?)"
close_window slopos-files

open_launcher
xdotool type --delay 40 'wifi'
sleep 0.8
shot wifi
xdotool key Return
panels=$(wait_window slopos-control-panels)
check "a keyword (wifi) finds the Network panel and Enter opens Control Panels" "$([ -n "$panels" ]; echo $?)"
close_window slopos-control-panels

open_launcher
xdotool type --delay 40 'shut'
sleep 0.8
shot shutdown-query
xdotool key Return
sleep 1
shot shutdown-confirm
differs "$WORK/shutdown-query.png" "$WORK/shutdown-confirm.png"
check "Shut Down asks for confirmation instead of running" $?
kill -0 "$BAR" 2>/dev/null
check "the session is still up after choosing Shut Down" $?
xdotool key Escape
sleep 0.7

open_launcher
xdotool key Escape
sleep 0.7
shot closed
differs "$WORK/open.png" "$WORK/closed.png"
check "Escape closes the launcher" $?
kill -0 "$BAR" 2>/dev/null
check "the bar is still running" $?
grep -q panicked "$WORK/bar.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
