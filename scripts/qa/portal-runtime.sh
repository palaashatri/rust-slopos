#!/usr/bin/env bash
# portal-runtime.sh — live check of the SLOPOS FileChooser portal backend.
#
#   scripts/qa/portal-runtime.sh BIN_DIR [OUT_DIR]
#
# Starts slopos-portal on a private session bus under Xvfb + Openbox and
# calls org.freedesktop.impl.portal.FileChooser.OpenFile as a client, the way
# xdg-desktop-portal does. It checks that:
#   - the backend owns its bus name and exports the FileChooser interface;
#   - OpenFile opens the native chooser, and Escape answers "cancelled" (1);
#   - Request.Close from another caller is refused, and the dialog stays;
#   - with no chooser program installed the backend refuses to start, says
#     why, and does not claim its bus name.
# This talks to the backend directly. A running xdg-desktop-portal frontend,
# real application clients and an installed package are NOT covered.
# Needs Xvfb, openbox, xdotool, gdbus, dbus-run-session.
set -u

if [ "$#" -lt 1 ]; then
  echo "usage: portal-runtime.sh BIN_DIR [OUT_DIR]" >&2
  exit 2
fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"

if [ -z "${SLOPOS_PORTAL_RUNTIME_IN_BUS:-}" ]; then
  exec env SLOPOS_PORTAL_RUNTIME_IN_BUS=1 dbus-run-session -- "$0" "$BIN_DIR" "$OUT"
fi
for tool in Xvfb openbox xdotool gdbus; do
  command -v "$tool" >/dev/null || { echo "portal-runtime: $tool is required" >&2; exit 2; }
done
for bin in slopos-portal slopos-file-chooser; do
  [ -x "$BIN_DIR/$bin" ] || { echo "portal-runtime: $BIN_DIR/$bin is not built" >&2; exit 2; }
done

WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_PORTAL_RUNTIME_DISPLAY:-:94}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME/Documents" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
printf 'x\n' >"$HOME/Documents/a.txt"

FAILED=0
XVFB= OPENBOX= PORTAL= CALL=
cleanup() {
  [ -n "$CALL" ] && kill "$CALL" 2>/dev/null
  [ -n "$PORTAL" ] && kill "$PORTAL" 2>/dev/null
  [ -n "$OPENBOX" ] && kill "$OPENBOX" 2>/dev/null
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  pkill -P $$ 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
check() { # check LABEL EXIT-STATUS
  if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi
}

NAME=org.freedesktop.impl.portal.desktop.slopos
PATH_OBJ=/org/freedesktop/portal/desktop
IFACE=org.freedesktop.impl.portal.FileChooser

Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1

start_portal() { # start_portal PATH-VALUE [PORTAL-BINARY]
  PATH="$1" "${2:-$BIN_DIR/slopos-portal}" >"$WORK/portal.log" 2>&1 &
  PORTAL=$!
  for _ in $(seq 1 50); do
    gdbus introspect --session --dest "$NAME" --object-path "$PATH_OBJ" >/dev/null 2>&1 && return 0
    kill -0 "$PORTAL" 2>/dev/null || return 1
    sleep 0.2
  done
  return 1
}
open_file() { # open_file HANDLE -> reply on stdout
  gdbus call --session --dest "$NAME" --object-path "$PATH_OBJ" \
    --method "$IFACE.OpenFile" "/org/freedesktop/portal/desktop/request/1_1/$1" \
    "org.example.QA" "" "Open a file" "{}" 2>&1
}
chooser_window() { xdotool search --onlyvisible --class slopos-file-chooser 2>/dev/null | tail -n 1; }
wait_window() {
  local w=""
  for _ in $(seq 1 75); do w=$(chooser_window); [ -n "$w" ] && break; sleep 0.2; done
  echo "$w"
}

start_portal "$BIN_DIR:$PATH"
check "the backend owns $NAME on the session bus" $?
gdbus introspect --session --dest "$NAME" --object-path "$PATH_OBJ" 2>&1 | grep -q "interface $IFACE"
check "the backend exports $IFACE" $?

# 1. Open, then cancel with Escape.
open_file one >"$WORK/reply1" &
CALL=$!
win=$(wait_window)
check "OpenFile opens the native file chooser window" "$([ -n "$win" ]; echo $?)"
if [ -n "$win" ]; then
  sleep 2
  [ -n "$OUT" ] && import -window "$win" "$OUT/portal-chooser.png" 2>/dev/null
  # 2. Close from a different caller (a new gdbus connection) must be refused.
  gdbus call --session --dest "$NAME" \
    --object-path /org/freedesktop/portal/desktop/request/1_1/one \
    --method org.freedesktop.impl.portal.Request.Close >"$WORK/close-other" 2>&1
  [ -n "$(chooser_window)" ]
  check "Close from another caller leaves the dialog open" $?
  xdotool windowfocus --sync "$win" 2>/dev/null
  xdotool key Escape
fi
for _ in $(seq 1 50); do kill -0 "$CALL" 2>/dev/null || break; sleep 0.2; done
if kill -0 "$CALL" 2>/dev/null; then
  kill "$CALL" 2>/dev/null; check "Escape ends the OpenFile call" 1
else
  wait "$CALL" 2>/dev/null
  check "Escape answers 'cancelled' (response 1): $(tr -d '\n' <"$WORK/reply1")" \
    "$(grep -q '^(uint32 1,' "$WORK/reply1"; echo $?)"
fi
CALL=
sleep 1
[ -z "$(chooser_window)" ]
check "no chooser window is left after the answer" $?

# 3. No chooser program installed: the backend refuses to start and says why,
# and never claims the bus name (so the frontend does not offer a dead portal).
# The backend also looks beside its own executable, so run a lone copy of it.
kill "$PORTAL" 2>/dev/null; wait "$PORTAL" 2>/dev/null; PORTAL=
EMPTY="$WORK/empty-path"; SOLO="$WORK/solo"; mkdir -p "$EMPTY" "$SOLO"
cp "$BIN_DIR/slopos-portal" "$SOLO/slopos-portal"
PATH="$EMPTY" "$SOLO/slopos-portal" >"$WORK/solo.log" 2>&1
status=$?
[ "$status" -ne 0 ]
check "with no chooser installed the backend exits non-zero (status $status)" $?
grep -q "slopos-file-chooser is not installed" "$WORK/solo.log"
rc=$?
check "it says the chooser is missing: $(head -n 1 "$WORK/solo.log")" "$rc"
gdbus introspect --session --dest "$NAME" --object-path "$PATH_OBJ" >/dev/null 2>&1
[ $? -ne 0 ]
check "it never claims $NAME" $?
[ -n "$OUT" ] && echo "capture: $OUT/portal-chooser.png"
exit "$FAILED"
