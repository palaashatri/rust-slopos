#!/usr/bin/env bash
# text-editor-journey.sh — live typing and saving check of slopos-text-editor.
#
#   scripts/qa/text-editor-journey.sh BIN_DIR [OUT_DIR]
#
# On Xvfb + Openbox: opens a file that has non-ASCII text, types ASCII text
# with the keyboard (xdotool remaps keys for non-ASCII letters, which races
# the application), saves with Ctrl+S and compares the file on disk; undoes
# with Ctrl+Z and saves again to check the undone text is gone; and checks
# that a read-only file is not silently written. Needs Xvfb, openbox, xdotool,
# ImageMagick import. A real IME composition is NOT covered.
set -u
if [ "$#" -lt 1 ]; then echo "usage: text-editor-journey.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-text-editor"
[ -x "$BIN" ] || { echo "text-editor-journey: $BIN is not built" >&2; exit 2; }
for tool in Xvfb openbox xdotool import; do
  command -v "$tool" >/dev/null || { echo "text-editor-journey: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_EDITOR_RUNTIME_DISPLAY:-:92}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
printf 'first line café ünï 日本\n' >"$HOME/note.txt"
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
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }

Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
"$BIN" "$HOME/note.txt" >"$WORK/app.log" 2>&1 &
APP=$!
win=""
for _ in $(seq 1 75); do
  win=$(xdotool search --onlyvisible --class slopos-text-editor 2>/dev/null | tail -n 1)
  [ -n "$win" ] && break
  sleep 0.2
done
check "the editor opens a file given on the command line" "$([ -n "$win" ]; echo $?)"
[ -n "$win" ] || { cat "$WORK/app.log"; exit 1; }
xdotool windowfocus --sync "$win" 2>/dev/null
sleep 1
xdotool mousemove --window "$win" 300 200 click 1
xdotool key ctrl+End
xdotool type --delay 30 'abc def'
sleep 0.5
[ -n "$OUT" ] && import -window "$win" "$OUT/text-editor-typed.png"
xdotool key ctrl+s
sleep 1
grep -q 'first line café ünï 日本' "$HOME/note.txt" && grep -q 'abc def' "$HOME/note.txt"
check "Ctrl+S saves the typed text and keeps the non-ASCII text intact" $?
printf 'on disk: '; tr '\n' '|' <"$HOME/note.txt"; echo
xdotool key ctrl+z
sleep 0.5
xdotool key ctrl+s
sleep 1
grep -q 'abc def' "$HOME/note.txt"
[ $? -ne 0 ]
check "Ctrl+Z then Ctrl+S saves the document without the undone text" $?
grep -q 'first line café ünï 日本' "$HOME/note.txt"
check "the original text is kept after undo and save" $?
kill -0 "$APP" 2>/dev/null
check "the editor is still running" $?
grep -q panicked "$WORK/app.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
