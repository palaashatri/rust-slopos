#!/usr/bin/env bash
# screenshot-runtime.sh — live capture check of the native Screenshot app.
#
#   scripts/qa/screenshot-runtime.sh BIN_DIR [OUT_DIR]
#
# Runs slopos-screenshot on Xvfb + Openbox with a known solid root colour and
# drives it with the pointer, as a person would:
#   - Screen mode, no delay: the saved PNG is the whole 1280x800 screen and
#     shows the root colour where nothing covers it;
#   - Region mode: dragging a rectangle in the picker and pressing Enter saves
#     a PNG of exactly that size;
#   - Escape in the picker saves nothing.
# Capture of other X servers, Wayland and real displays is NOT covered.
# Needs Xvfb, openbox, xdotool, ImageMagick (display, import, convert, identify).
set -u

if [ "$#" -lt 1 ]; then
  echo "usage: screenshot-runtime.sh BIN_DIR [OUT_DIR]" >&2
  exit 2
fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-screenshot"
[ -x "$BIN" ] || { echo "screenshot-runtime: $BIN is not built" >&2; exit 2; }
for tool in Xvfb openbox xdotool xprop xwininfo display import convert identify; do
  command -v "$tool" >/dev/null || { echo "screenshot-runtime: $tool is required" >&2; exit 2; }
done

WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_SCREENSHOT_RUNTIME_DISPLAY:-:93}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8 XDG_PICTURES_DIR="$WORK/home/Pictures"
mkdir -p "$HOME/Pictures" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"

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
wm_state() { xprop -id "$win" WM_STATE 2>/dev/null | grep -o 'Iconic\|Normal'; }
wait_normal() { # the app hides itself during a capture; wait for it to come back
  for _ in $(seq 1 60); do
    # Normal and stable for a moment: the window is mapped and has repainted.
    if [ "$(wm_state)" = Normal ]; then sleep 1; [ "$(wm_state)" = Normal ] && return 0; fi
    sleep 0.2
  done
  return 1
}
wait_picker() { # the picker is the app window resized to the screen preview
  for _ in $(seq 1 75); do
    width=$(xwininfo -id "$win" 2>/dev/null | sed -n 's/^ *Width: *//p')
    [ "$(wm_state)" = Normal ] && [ "${width:-0}" -ge 1000 ] && return 0
    sleep 0.2
  done
  return 1
}
wait_small() { # back to the control window after the picker closes
  for _ in $(seq 1 75); do
    width=$(xwininfo -id "$win" 2>/dev/null | sed -n 's/^ *Width: *//p')
    [ "$(wm_state)" = Normal ] && [ "${width:-9999}" -lt 600 ] && return 0
    sleep 0.2
  done
  return 1
}
pictures() { find "$HOME/Pictures" -maxdepth 1 -type f -name '*.png' | sort; }
wait_for_files() { # wait_for_files COUNT
  for _ in $(seq 1 50); do
    [ "$(pictures | wc -l)" -ge "$1" ] && return 0
    sleep 0.2
  done
  return 1
}

Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
display -window root -size 1280x800 xc:'#336699'
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1

"$BIN" >"$WORK/app.log" 2>&1 &
APP=$!
win=""
for _ in $(seq 1 75); do
  win=$(xdotool search --onlyvisible --class slopos-screenshot 2>/dev/null | tail -n 1)
  [ -n "$win" ] && break
  sleep 0.2
done
check "the Screenshot window appears" "$([ -n "$win" ]; echo $?)"
[ -n "$win" ] || { cat "$WORK/app.log"; exit 1; }
xdotool windowfocus --sync "$win" 2>/dev/null
# Move the window to the top-left so the bottom-right of the screen is bare root.
xdotool windowmove "$win" 10 10
sleep 2
[ -n "$OUT" ] && import -window root "$OUT/screenshot-app.png"

# Screen mode is selected and No delay is the default: click Take Screenshot.
# Pointer moves are relative to the client window, which sits below the frame.
xdotool mousemove --window "$win" 210 139 click 1
wait_for_files 1
check "Take Screenshot in Screen mode saves a PNG" $?
shot=$(pictures | head -n 1)
dims=$(identify -format '%wx%h' "$shot" 2>/dev/null)
[ "$dims" = "1280x800" ]
check "the saved screen capture is 1280x800 (got ${dims:-none})" $?
pixel=$(convert "$shot" -format '%[hex:u.p{1270,790}]' info: 2>/dev/null)
[ "${pixel:0:6}" = "336699" ]
check "the capture shows the root colour where nothing covers it (got ${pixel:-none})" $?
# The app sat at the top-left (10,10 and about 400 wide): its footprint must
# show the root colour too, or the capture contains the app itself.
pixel=$(convert "$shot" -format '%[hex:u.p{150,100}]' info: 2>/dev/null)
[ "${pixel:0:6}" = "336699" ]
check "the capture shows the root colour where the app window was (got ${pixel:-none})" $?
[ -n "$OUT" ] && [ -n "$shot" ] && cp "$shot" "$OUT/screenshot-saved-screen.png"

# Region mode: pick Region, take, drag in the picker, press Enter. The picker
# shows the 1280x800 screen at 0.8 in the top-left of the window, so a drag of
# 160x120 window pixels is 200x150 screen pixels.
wait_normal
check "the window is back after the Screen capture" $?
before=$(pictures | wc -l)
xdotool windowfocus --sync "$win" 2>/dev/null
xdotool mousemove --window "$win" 342 42 click 1
sleep 0.5
xdotool mousemove --window "$win" 210 139 click 1
wait_picker
check "the region picker is on screen after the capture" $?
sleep 1
[ -n "$OUT" ] && import -window root "$OUT/screenshot-picker.png"
xdotool mousemove --window "$win" 100 100 mousedown 1 mousemove_relative 80 60 mousemove_relative 80 60 mouseup 1
sleep 0.5
xdotool key Return
if wait_for_files $((before + 1)); then
  region=$(pictures | tail -n 1)
  dims=$(identify -format '%wx%h' "$region" 2>/dev/null)
  [ "$dims" = "200x150" ]
  check "the region capture is the dragged 200x150 (got ${dims:-none})" $?
  [ -n "$OUT" ] && cp "$region" "$OUT/screenshot-saved-region.png"
else
  check "Region mode saves a PNG after a drag and Enter" 1
  echo "--- app log:"; cat "$WORK/app.log"
fi

# Escape in the picker saves nothing.
wait_small
check "the window returns to its control size after the region is saved" $?
before=$(pictures | wc -l)
xdotool windowfocus --sync "$win" 2>/dev/null
xdotool mousemove --window "$win" 210 139 click 1
wait_picker
check "the picker opens again for the Escape check" $?
xdotool key Escape
sleep 1
[ "$(pictures | wc -l)" -eq "$before" ]
check "Escape in the region picker saves nothing" $?
kill -0 "$APP" 2>/dev/null
check "the app is still running after Escape" $?
grep -q panicked "$WORK/app.log"
[ $? -ne 0 ]
check "no panic in the log" $?

# Quick capture, as the Print key binding starts it: the app opens already set
# to Screen mode and takes the screenshot without a click.
kill "$APP" 2>/dev/null; wait "$APP" 2>/dev/null
before=$(pictures | wc -l)
"$BIN" --mode screen --take >"$WORK/quick.log" 2>&1 &
APP=$!
wait_for_files $((before + 1))
check "--mode screen --take saves a screenshot without a click" $?
quick=$(pictures | tail -n 1)
dims=$(identify -format '%wx%h' "$quick" 2>/dev/null)
[ "$dims" = "1280x800" ]
check "the quick capture is the whole 1280x800 screen (got ${dims:-none})" $?
"$BIN" --frobnicate >"$WORK/bad.log" 2>&1
[ $? -eq 2 ]
check "an unknown option is refused with status 2" $?
exit "$FAILED"
