#!/usr/bin/env bash
# workspaces.sh — live check of workspaces through a real window manager.
#
#   scripts/qa/workspaces.sh
#
# Starts Xvfb and Openbox with the shipped assets/config/openbox/rc.xml, then:
#   - runs the ignored slopos-topbar test that reads the desktops the window
#     manager advertises, switches with an EWMH request and moves a window;
#   - presses the shipped Super+Right and Super+Left keys with xdotool and
#     checks the visible desktop each time (wrapping from the last to the first).
# Needs Xvfb, openbox, xdotool and cargo. Exits 2 (NOT_RUN) when one is missing.
set -u
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
for tool in Xvfb openbox xdotool cargo; do
  command -v "$tool" >/dev/null || { echo "workspaces: $tool is required (NOT_RUN)" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
FAILED=0
PIDS=""
cleanup() {
  for pid in $PIDS $XVFB; do kill "$pid" 2>/dev/null; done
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }
. "$ROOT/scripts/qa/xvfb-lib.sh"
start_xvfb "$WORK/xvfb.log" || exit 2
openbox --config-file "$ROOT/assets/config/openbox/rc.xml" >"$WORK/openbox.log" 2>&1 & PIDS="$PIDS $!"
sleep 1

(cd "$ROOT" && cargo test -p slopos-topbar --locked -- --ignored live_switch_and_move) \
  >"$WORK/test.log" 2>&1
check "topbar reads, switches and moves through Openbox" $?
[ $FAILED -ne 0 ] && { grep -E "panicked|assert|left|right" "$WORK/test.log" | head; }

xdotool set_desktop 0
sleep 0.3
xdotool key super+Right; sleep 0.4
[ "$(xdotool get_desktop)" = "1" ]; check "Super+Right goes to desktop 2" $?
xdotool set_desktop 3; sleep 0.3
xdotool key super+Right; sleep 0.4
[ "$(xdotool get_desktop)" = "0" ]; check "Super+Right wraps from the last desktop to the first" $?
xdotool key super+Left; sleep 0.4
[ "$(xdotool get_desktop)" = "3" ]; check "Super+Left wraps from the first desktop to the last" $?
exit $FAILED
