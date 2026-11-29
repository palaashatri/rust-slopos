#!/bin/bash
# image-viewer.sh — runtime check of the native Image Viewer on Xvfb + Openbox.
# It generates real image files (JPEG, PNG, and a truncated JPEG), opens the first
# one, and steps through the folder with the keyboard. Each step is checked against
# the window title, which the app sets to the current file name. Zoom is checked by
# comparing the pictures painted before and after a zoom key. Screenshots are kept
# for visual review. Needs Xvfb, openbox, xdotool, ImageMagick (convert, import, compare).
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/.work/qa-runtime/image-viewer"
BIN="${SLOPOS_IMAGE_VIEWER:-$ROOT/target/debug/slopos-image-viewer}"
DISPLAY_NUMBER=:65
FAILED=0
XVFB= OPENBOX= VIEWER=

cleanup() { kill $VIEWER $OPENBOX $XVFB 2>/dev/null; wait $VIEWER $OPENBOX $XVFB 2>/dev/null; }
trap cleanup EXIT
trap 'exit 130' INT TERM

check() { # check LABEL CONDITION-EXIT-STATUS
  if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi
}

if [ ! -x "$BIN" ]; then
  echo "usage: image-viewer.sh   (build first: cargo build -p slopos-image-viewer --locked; binary: $BIN)" >&2
  exit 2
fi

rm -rf "$OUT" && mkdir -p "$OUT/photos" "$OUT/home"
export HOME="$OUT/home" XDG_CONFIG_HOME="$OUT/home/.config" XDG_DATA_HOME="$OUT/home/.local/share"
export DISPLAY="$DISPLAY_NUMBER"

# Real files: a 1600x1000 JPEG gradient, an 800x600 PNG plasma, and a JPEG cut short.
convert -size 1600x1000 gradient:'#2a6fdb-#f0a030' "$OUT/photos/a-landscape.jpg"
convert -size 800x600 plasma:fractal "$OUT/photos/b-plasma.png"
convert -size 1200x900 gradient:'#202020-#e0e0e0' "$OUT/photos/c-truncated.jpg"
head -c 1500 "$OUT/photos/c-truncated.jpg" > "$OUT/photos/c-cut.jpg" && rm -f "$OUT/photos/c-truncated.jpg"

Xvfb "$DISPLAY_NUMBER" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$OUT/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1

"$BIN" "$OUT/photos/a-landscape.jpg" >"$OUT/viewer.log" 2>&1 &
VIEWER=$!

# Wait up to 10 s for the window that shows the first picture.
win=""
for _ in $(seq 1 50); do
  win=$(xdotool search --name '^a-landscape\.jpg$' 2>/dev/null | head -n 1)
  [ -n "$win" ] && break
  sleep 0.2
done
check "the viewer opens a window titled with the first file" "$([ -n "$win" ]; echo $?)"
if [ -z "$win" ]; then
  echo "viewer log:"; cat "$OUT/viewer.log"
  exit 1
fi
xdotool windowfocus --sync "$win" 2>/dev/null
# The first decode runs on a worker thread; wait for it to paint before the capture.
sleep 4
import -window "$win" "$OUT/1-open.png"

title() { xdotool getwindowname "$win" 2>/dev/null; }
step() { # step KEY EXPECTED-TITLE LABEL
  xdotool key --window "$win" "$1"
  sleep 1.5
  local got; got=$(title)
  [ "$got" = "$2" ]; check "$3 (title '$got', expected '$2')" $?
}

step Right b-plasma.png "the Right key steps to the next picture"
import -window "$win" "$OUT/2-next.png"
step Right c-cut.jpg "Right steps to the truncated JPEG"
import -window "$win" "$OUT/3-truncated.png"
step Left b-plasma.png "Left steps back"
step Home a-landscape.jpg "Home goes to the first picture"
step End c-cut.jpg "End goes to the last picture"
step Home a-landscape.jpg "Home returns to the first picture"

# Zoom: a zoom-in key must change what is painted; 1 (actual size) and 0 (fit) must
# repaint differently from each other.
xdotool key --window "$win" 0; sleep 1
import -window "$win" "$OUT/4-fit.png"
xdotool key --window "$win" 1; sleep 1
import -window "$win" "$OUT/5-actual.png"
differ=$(compare -metric AE "$OUT/4-fit.png" "$OUT/5-actual.png" null: 2>&1 || true)
[ "${differ:-0}" -gt 0 ] 2>/dev/null; check "actual size (1) paints differently from fit (0): $differ pixels" $?
xdotool key --window "$win" plus; sleep 1
import -window "$win" "$OUT/6-zoom-in.png"
zoomed=$(compare -metric AE "$OUT/5-actual.png" "$OUT/6-zoom-in.png" null: 2>&1 || true)
[ "${zoomed:-0}" -gt 0 ] 2>/dev/null; check "zoom in (+) changes the painted picture: $zoomed pixels" $?

kill $VIEWER 2>/dev/null; wait $VIEWER 2>/dev/null
if [ -s "$OUT/viewer.log" ]; then echo "viewer log:"; cat "$OUT/viewer.log"; fi
echo "screenshots: $OUT/*.png"
exit $FAILED
