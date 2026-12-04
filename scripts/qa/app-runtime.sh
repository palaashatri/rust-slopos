#!/usr/bin/env bash
# app-runtime.sh — live check of one native SLOPOS app on Xvfb + Openbox.
#
#   scripts/qa/app-runtime.sh BIN_DIR OUT_DIR APP [ARG...]
#
# For the scales 1 and 2 (SLOPOS_SCALE) it starts BIN_DIR/APP in a throwaway
# home and session bus, waits for its window, captures that window, and then
# asks the window manager to close it. Checks, each printed as PASS or FAIL:
#   - a window of the app's class appears;
#   - the capture shows more than a few colours (a blank window fails);
#   - the app is still running when captured and logs no panic;
#   - the app exits with status 0 after the close request.
# The captures are kept in OUT_DIR/APP-<scale>x.png for visual review. This
# does not check behaviour beyond start-up and close; use an app-specific
# script (image-viewer.sh, media-player.sh, ...) for journeys.
# Needs Xvfb, openbox, xdotool, ImageMagick (import, convert), dbus-run-session.
set -u

if [ "$#" -lt 3 ]; then
  echo "usage: app-runtime.sh BIN_DIR OUT_DIR APP [ARG...]" >&2
  exit 2
fi
BIN_DIR="$(cd "$1" && pwd)"
mkdir -p "$2"
OUT="$(cd "$2" && pwd)"
APP="$3"
shift 3

if [ -z "${SLOPOS_APP_RUNTIME_IN_BUS:-}" ]; then
  exec env SLOPOS_APP_RUNTIME_IN_BUS=1 dbus-run-session -- "$0" "$BIN_DIR" "$OUT" "$APP" "$@"
fi

for tool in Xvfb openbox xdotool import convert; do
  command -v "$tool" >/dev/null || { echo "app-runtime: $tool is required" >&2; exit 2; }
done
[ -x "$BIN_DIR/$APP" ] || { echo "app-runtime: $BIN_DIR/$APP is not built" >&2; exit 2; }

WORK="$(mktemp -d)"
DISPLAY_NUMBER="${SLOPOS_APP_RUNTIME_DISPLAY:-:96}"
export DISPLAY="$DISPLAY_NUMBER"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME"/{Desktop,Documents,Downloads,Pictures} "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
printf 'Hello from SLOPOS.\n' >"$HOME/Documents/Readme.txt"

FAILED=0
XVFB= OPENBOX= PID=
cleanup() {
  [ -n "$PID" ] && kill "$PID" 2>/dev/null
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

Xvfb "$DISPLAY_NUMBER" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1

for scale in 1 2; do
  label="$APP at ${scale}x"
  SLOPOS_SCALE="$scale" "$BIN_DIR/$APP" "$@" >"$WORK/app-$scale.log" 2>&1 &
  PID=$!
  win=""
  for _ in $(seq 1 75); do
    win=$(xdotool search --onlyvisible --class "$APP" 2>/dev/null | tail -n 1)
    [ -n "$win" ] && break
    kill -0 "$PID" 2>/dev/null || break
    sleep 0.2
  done
  check "$label: a window of class $APP appears" "$([ -n "$win" ]; echo $?)"
  if [ -z "$win" ]; then
    echo "--- log ($scale x):"; cat "$WORK/app-$scale.log"
    # Stop the app before forgetting it, so cleanup never waits on it.
    if [ -n "$PID" ]; then
      kill "$PID" 2>/dev/null
      for _ in $(seq 1 25); do kill -0 "$PID" 2>/dev/null || break; sleep 0.2; done
      kill -9 "$PID" 2>/dev/null
      wait "$PID" 2>/dev/null
    fi
    PID=
    continue
  fi
  xdotool windowfocus --sync "$win" 2>/dev/null
  sleep 3
  shot="$OUT/$APP-${scale}x.png"
  rm -f "$shot"
  import -window "$win" "$shot"
  captured=$?
  colours=0
  [ "$captured" -eq 0 ] && colours=$(convert "$shot" -format %k info: 2>/dev/null || echo 0)
  check "$label: the capture is not blank ($colours colours, $(identify -format '%wx%h' "$shot" 2>/dev/null))" \
    "$([ "${colours:-0}" -gt 3 ]; echo $?)"
  kill -0 "$PID" 2>/dev/null
  check "$label: still running when captured" $?
  if grep -q "panicked" "$WORK/app-$scale.log"; then check "$label: no panic in the log" 1; else check "$label: no panic in the log" 0; fi
  # Openbox closes the focused window on Alt+F4 (a WM_DELETE_WINDOW request).
  xdotool windowfocus "$win" 2>/dev/null
  xdotool key alt+F4 2>/dev/null
  status=""
  for _ in $(seq 1 75); do
    if ! kill -0 "$PID" 2>/dev/null; then
      wait "$PID"; status=$?
      break
    fi
    sleep 0.2
  done
  if [ -z "$status" ]; then
    kill "$PID" 2>/dev/null; wait "$PID" 2>/dev/null
    check "$label: exits when asked to close" 1
  else
    check "$label: exits with status 0 when asked to close (status $status)" "$([ "$status" -eq 0 ]; echo $?)"
  fi
  PID=
done
echo "captures: $OUT/$APP-1x.png $OUT/$APP-2x.png"
exit "$FAILED"
