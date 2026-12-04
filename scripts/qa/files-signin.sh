#!/usr/bin/env bash
# files-signin.sh — live check of Files' network sign-in prompts on Xvfb + Openbox.
#
#   scripts/qa/files-signin.sh BIN_DIR [OUT_DIR]
#
# A stand-in `gio` first on PATH plays a server that wants a password: `gio
# list` fails with "Permission denied" until `gio mount` has been given user
# "alice" and password "s3cret" on its standard input. Files must then
#   - open a sign-in dialog for the address (user name, then masked password);
#   - after a wrong password say the server refused it and ask again;
#   - after the right one list the share's files;
#   - never put the password on a command line (the stand-in records its argv).
# Real SMB/SFTP servers are NOT covered; only the dialog flow, the prompt
# answering and the listing do. Needs Xvfb, openbox, xdotool, ImageMagick.
set -u
if [ "$#" -lt 1 ]; then echo "usage: files-signin.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-files"
[ -x "$BIN" ] || { echo "files-signin: $BIN is not built" >&2; exit 2; }
for tool in Xvfb openbox xdotool import compare; do
  command -v "$tool" >/dev/null || { echo "files-signin: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" XDG_CACHE_HOME="$WORK/home/.cache" LC_ALL=C.UTF-8
mkdir -p "$HOME" "$XDG_RUNTIME_DIR" "$WORK/bin"
chmod 700 "$XDG_RUNTIME_DIR"
cat >"$WORK/bin/gio" <<'FAKE'
#!/bin/sh
printf '%s\n' "$@" >>"$FAKE_ARGS"
case "$1" in
  mount)
    printf 'User: '; read u
    printf 'Domain: '; read d
    printf 'Password: '; read p
    if [ "$u:$p" = "alice:s3cret" ]; then : >"$FAKE_MOUNTED"; exit 0; fi
    echo "Failed to mount: Logon failure: bad password" >&2; exit 2 ;;
  list)
    if [ -e "$FAKE_MOUNTED" ]; then : >"$FAKE_LISTED"; echo Holiday.jpg; echo Notes.txt; echo Budget.ods; exit 0; fi
    echo "Failed to list: Permission denied" >&2; exit 1 ;;
esac
FAKE
chmod +x "$WORK/bin/gio"
export FAKE_ARGS="$WORK/args" FAKE_MOUNTED="$WORK/mounted" FAKE_LISTED="$WORK/listed"
export PATH="$WORK/bin:$PATH"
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
differs() { local px; px=$(compare -metric AE "$1" "$2" null: 2>&1 | grep -o '^[0-9]*'); [ "${px:-0}" -gt 200 ]; }

. "$(dirname "$0")/xvfb-lib.sh"
start_xvfb "$WORK/xvfb.log" || exit 2
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
mkdir -p "$HOME/Documents"
"$BIN" "$HOME/Documents" >"$WORK/app.log" 2>&1 &
APP=$!
win=""
for _ in $(seq 1 100); do
  win=$(xdotool search --onlyvisible --class slopos-files 2>/dev/null | tail -n 1)
  [ -n "$win" ] && break
  sleep 0.2
done
check "Files opens" "$([ -n "$win" ]; echo $?)"
[ -n "$win" ] || { cat "$WORK/app.log"; exit 1; }
xdotool windowfocus --sync "$win" 2>/dev/null
sleep 3
shot() { import -window "$win" "$WORK/$1.png"; [ -n "$OUT" ] && cp "$WORK/$1.png" "$OUT/files-signin-$1.png"; }
shot start
xdotool key ctrl+l; sleep 0.4; xdotool key ctrl+a
xdotool type --delay 20 'smb://nas.test/Share'
xdotool key Return
sleep 2.5
shot user-dialog
differs "$WORK/start.png" "$WORK/user-dialog.png"
check "a sign-in dialog replaces the plain error (user name asked)" $?
xdotool type --delay 20 'alice'; xdotool key Return
sleep 1
shot password-dialog
differs "$WORK/user-dialog.png" "$WORK/password-dialog.png"
check "the password is asked next (masked field)" $?
xdotool type --delay 20 'wrong'; xdotool key Return
sleep 2.5
shot rejected
differs "$WORK/password-dialog.png" "$WORK/rejected.png"
check "a wrong password is refused and the user is asked again" $?
xdotool type --delay 20 'alice'; xdotool key Return
sleep 1
xdotool type --delay 20 's3cret'; xdotool key Return
sleep 3
shot listed
differs "$WORK/rejected.png" "$WORK/listed.png"
check "the right password lists the share" $?
[ -e "$FAKE_MOUNTED" ]
check "the provider was signed in (mount accepted alice/s3cret)" $?
[ -e "$FAKE_LISTED" ]
check "Files asked the provider to list the share after signing in" $?
grep -q "s3cret\|wrong" "$FAKE_ARGS"
[ $? -ne 0 ]
check "no password was passed on a command line" $?
kill -0 "$APP" 2>/dev/null
check "Files is still running" $?
grep -q panicked "$WORK/app.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
