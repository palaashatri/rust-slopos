#!/bin/bash
# media-player.sh — live check of the native Media player on Xvfb + Openbox.
# It generates a WebM clip (VP8 video, Vorbis audio) and an H.264 MP4 whose decoder is
# absent here. Checks: the window is titled with the file name; frames change while
# playing and stop while paused (k toggles); playback resumes; the H.264 file without a
# decoder keeps its window open. Screenshots are kept for review. Audio output is not
# checked: the run has no sound device. Needs Xvfb, openbox, xdotool, ImageMagick
# (import, compare), ffmpeg, and the GStreamer VP8/Vorbis/Matroska plugins.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/.work/qa-runtime/media-player"
BIN="${SLOPOS_MEDIA:-$ROOT/target/debug/slopos-media}"  # debug build: dev profile optimises tiny-skia (Cargo.toml)
DISPLAY_NUMBER=:66
FAILED=0
XVFB= OPENBOX= PLAYER= PLAYER2=

cleanup() { kill $PLAYER $PLAYER2 $OPENBOX $XVFB 2>/dev/null; wait $PLAYER $PLAYER2 $OPENBOX $XVFB 2>/dev/null; }
trap cleanup EXIT
trap 'exit 130' INT TERM

check() { # check LABEL EXIT-STATUS
  if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi
}

if [ ! -x "$BIN" ]; then
  echo "usage: media-player.sh   (build first: cargo build -p slopos-media --locked; binary: $BIN)" >&2
  exit 2
fi

rm -rf "$OUT" && mkdir -p "$OUT/clips" "$OUT/home"
export HOME="$OUT/home" XDG_CONFIG_HOME="$OUT/home/.config" XDG_DATA_HOME="$OUT/home/.local/share"
export DISPLAY="$DISPLAY_NUMBER"

ffmpeg -hide_banner -loglevel error -f lavfi -i testsrc2=size=320x240:rate=10 \
  -f lavfi -i sine=frequency=440:sample_rate=48000 -t 12 \
  -c:v libvpx -b:v 300k -c:a libvorbis "$OUT/clips/clip.webm" || { echo "FAIL could not encode the WebM clip"; exit 1; }
ffmpeg -hide_banner -loglevel error -f lavfi -i testsrc2=size=320x240:rate=10 -t 2 \
  -c:v libx264 "$OUT/clips/clip-h264.mp4" || { echo "FAIL could not encode the H.264 clip"; exit 1; }

Xvfb "$DISPLAY_NUMBER" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$OUT/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1

wait_window() { # wait_window NAME-REGEX -> window id on stdout, empty if none in 10 s
  local id=""
  for _ in $(seq 1 50); do
    id=$(xdotool search --name "$1" 2>/dev/null | head -n 1)
    [ -n "$id" ] && break
    sleep 0.2
  done
  echo "$id"
}

"$BIN" "$OUT/clips/clip.webm" >"$OUT/player.log" 2>&1 &
PLAYER=$!
win=$(wait_window '^clip\.webm$')
check "the player opens a window titled with the clip's file name" "$([ -n "$win" ]; echo $?)"
if [ -z "$win" ]; then echo "player log:"; cat "$OUT/player.log"; exit 1; fi
xdotool windowfocus --sync "$win" 2>/dev/null
# The player starts paused at 0:00 (its status line says "Paused"). The picture must not
# move until k starts playback.
sleep 2
import -window "$win" "$OUT/0-start-a.png"
sleep 1.5
import -window "$win" "$OUT/0-start-b.png"
idle=$(compare -metric AE "$OUT/0-start-a.png" "$OUT/0-start-b.png" null: 2>&1 || true)
[ "${idle:-1}" -eq 0 ] 2>/dev/null; check "the player starts paused: picture still over 1.5 s ($idle pixels changed)" $?

xdotool key --window "$win" k; sleep 1.5
import -window "$win" "$OUT/1-playing-a.png"
sleep 1
import -window "$win" "$OUT/2-playing-b.png"
moving=$(compare -metric AE "$OUT/1-playing-a.png" "$OUT/2-playing-b.png" null: 2>&1 || true)
[ "${moving:-0}" -gt 0 ] 2>/dev/null; check "k starts playback: frames change ($moving pixels)" $?

# Pause must take effect promptly: the picture is sampled 0.6 s and 1.2 s after the
# k press, so a UI that keeps painting frames for a second or more after the press fails.
xdotool key --window "$win" k; sleep 0.6
import -window "$win" "$OUT/3-paused-a.png"
sleep 0.6
import -window "$win" "$OUT/4-paused-b.png"
still=$(compare -metric AE "$OUT/3-paused-a.png" "$OUT/4-paused-b.png" null: 2>&1 || true)
[ "${still:-1}" -eq 0 ] 2>/dev/null; check "k pauses: picture still 0.6 s after the press ($still pixels changed)" $?

xdotool key --window "$win" k; sleep 1.5
import -window "$win" "$OUT/5-resumed-a.png"
sleep 1.5
import -window "$win" "$OUT/6-resumed-b.png"
resumed=$(compare -metric AE "$OUT/5-resumed-a.png" "$OUT/6-resumed-b.png" null: 2>&1 || true)
[ "${resumed:-0}" -gt 0 ] 2>/dev/null; check "k resumes: frames change again ($resumed pixels)" $?

kill $PLAYER 2>/dev/null; wait $PLAYER 2>/dev/null

"$BIN" "$OUT/clips/clip-h264.mp4" >"$OUT/player-h264.log" 2>&1 &
PLAYER2=$!
win2=$(wait_window '^clip-h264\.mp4$')
check "a file with no installed H.264 decoder opens its window" "$([ -n "$win2" ]; echo $?)"
if [ -n "$win2" ]; then
  xdotool windowfocus --sync "$win2" 2>/dev/null
  sleep 3
  kill -0 $PLAYER2 2>/dev/null; check "the player stays open and shows the failure (see screenshot)" $?
  import -window "$win2" "$OUT/7-missing-codec.png"
fi

kill $PLAYER2 2>/dev/null; wait $PLAYER2 2>/dev/null
[ -s "$OUT/player.log" ] && { echo "player log:"; cat "$OUT/player.log"; }
echo "screenshots: $OUT/*.png (audio output NOT_RUN: no sound device)"
exit $FAILED
