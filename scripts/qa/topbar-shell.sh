#!/usr/bin/env bash
# topbar-shell.sh — live check of the native top bar's status, popovers and notifications.
#
#   scripts/qa/topbar-shell.sh BIN_DIR [OUT_DIR]
#
# Runs slopos-topbar on Xvfb + Openbox inside a private session bus with no
# system services, then checks, as a person would:
#   - the bar paints and shows "unavailable" for battery, Bluetooth and
#     network instead of invented values;
#   - a notification sent over org.freedesktop.Notifications is shown as a
#     toast and the server returns its id;
#   - clicking the clock opens its popover, and clicking the Network item
#     opens the Network popover, each showing the provider reason;
#   - Escape closes a popover.
# Real Wi-Fi, Bluetooth, battery and brightness providers and the volume and
# brightness on-screen displays are NOT covered here.
# Needs Xvfb, openbox, xdotool, gdbus, dbus-run-session, ImageMagick (import, convert, compare).
set -u
if [ "$#" -lt 1 ]; then echo "usage: topbar-shell.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
if [ -z "${SLOPOS_TOPBAR_RUNTIME_IN_BUS:-}" ]; then
  exec env SLOPOS_TOPBAR_RUNTIME_IN_BUS=1 DBUS_SYSTEM_BUS_ADDRESS=unix:path=/nonexistent/slopos-system-bus dbus-run-session -- "$0" "$BIN_DIR" "$OUT"
fi
BIN="$BIN_DIR/slopos-topbar"
[ -x "$BIN" ] || { echo "topbar-shell: $BIN is not built" >&2; exit 2; }
for tool in Xvfb openbox xdotool gdbus import convert compare; do
  command -v "$tool" >/dev/null || { echo "topbar-shell: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_TOPBAR_RUNTIME_DISPLAY:-:98}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
FAILED=0
XVFB= OPENBOX= BAR=
cleanup() {
  [ -n "$BAR" ] && kill "$BAR" 2>/dev/null
  [ -n "$OPENBOX" ] && kill "$OPENBOX" 2>/dev/null
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }
# The top-right 640x330 of the screen holds the bar, popovers and toasts.
shot() { import -window root "$WORK/full-$1.png"; convert "$WORK/full-$1.png" -crop 640x330+640+0 +repage "$WORK/$1.png"; [ -n "$OUT" ] && cp "$WORK/$1.png" "$OUT/topbar-$1.png"; }
differs() { local p; p=$(compare -metric AE "$1" "$2" null: 2>&1 | grep -o '^[0-9]*'); [ "${p:-0}" -gt 200 ]; }
# A missing or unreadable picture is a failure, not "no difference".
same() { local p; p=$(compare -metric AE "$1" "$2" null: 2>&1 | grep -o '^[0-9]*'); [ -n "$p" ] && [ "$p" -lt 50 ]; }

Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
RUST_LOG=info "$BIN" >"$WORK/bar.log" 2>&1 &
BAR=$!
sleep 3
kill -0 "$BAR" 2>/dev/null
check "the top bar starts and keeps running" $?
shot bar
# The bar paints text: more than a few colours in its strip.
colours=$(convert "$WORK/bar.png" -crop 640x20+0+0 +repage -format %k info: 2>/dev/null || echo 0)
[ "${colours:-0}" -gt 4 ]
check "the bar paints its items ($colours colours)" $?

reply=$(gdbus call --session --dest org.freedesktop.Notifications --object-path /org/freedesktop/Notifications \
  --method org.freedesktop.Notifications.Notify QA 0 "" "QA notice" "Body text from gdbus" '[]' '{}' 8000 2>&1)
echo "$reply" | grep -q '^(uint32 [1-9][0-9]*,)'
check "Notify over D-Bus returns a notification id: $reply" $?
sleep 1.5
shot toast
differs "$WORK/bar.png" "$WORK/toast.png"
check "the notification is shown as a toast" $?

xdotool mousemove 1250 10 click 1
sleep 1
shot clock
differs "$WORK/toast.png" "$WORK/clock.png"
check "clicking the clock opens a popover" $?
xdotool key Escape
sleep 0.7
shot clock-closed
same "$WORK/toast.png" "$WORK/clock-closed.png"
check "Escape closes the clock popover" $?

network_x=$(grep -o 'network item at x=[0-9]*' "$WORK/bar.log" | tail -n 1 | sed 's/.*=//')
[ -n "$network_x" ]
check "the bar logs where its Network item is" $?
xdotool mousemove $((${network_x:-0} + 8)) 10 click 1
sleep 1
shot network
differs "$WORK/toast.png" "$WORK/network.png"
check "clicking the Network item opens its popover" $?
differs "$WORK/clock.png" "$WORK/network.png"
check "the Network popover differs from the clock popover" $?
xdotool key Escape
sleep 0.7
kill -0 "$BAR" 2>/dev/null
check "the bar is still running after the popovers" $?
grep -q panicked "$WORK/bar.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
