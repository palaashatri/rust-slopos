#!/usr/bin/env bash
# lock-runtime.sh — live check of slopos-lock against real PAM on a throwaway account.
#
#   scripts/qa/lock-runtime.sh BIN_DIR [OUT_DIR]
#
# Needs root in a disposable machine (it adds and removes a user and, if it is
# missing, /etc/pam.d/slopos-lock). It checks:
#   - with no PAM service file installed, slopos-lock refuses to lock and exits 3;
#   - with the service installed, the lock covers the screen, keeps covering it
#     when it grows, a wrong password keeps it locked, and the right one unlocks
#     it (exit 0);
#   - an expired password unlocks, and an expired account stays locked;
#   - neither password appears in the lock's log or output.
# Not covered: logind Lock/Unlock, idle locking, suspend, and the
# lockout delay on real hardware. Needs Xvfb, openbox, xdotool, useradd,
# userdel, chpasswd, chage, setpriv, xwininfo, python3, libXrandr, ImageMagick import.
set -u
if [ "$#" -lt 1 ]; then echo "usage: lock-runtime.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-lock"
[ -x "$BIN" ] || { echo "lock-runtime: $BIN is not built" >&2; exit 2; }
if [ "$(id -u)" -ne 0 ]; then echo "lock-runtime: needs root (NOT_RUN)" >&2; exit 2; fi
for tool in Xvfb openbox xdotool useradd userdel chpasswd chage setpriv pkill pgrep import; do
  command -v "$tool" >/dev/null || { echo "lock-runtime: $tool is required" >&2; exit 2; }
done
PAMFILE=/etc/pam.d/slopos-lock
PAMSRC="$(cd "$(dirname "$0")/../.." && pwd)/packaging/pam/slopos-lock.debian"
[ -r "$PAMSRC" ] || { echo "lock-runtime: $PAMSRC is missing" >&2; exit 2; }
[ -e "$PAMFILE" ] && { echo "lock-runtime: $PAMFILE already exists; refusing to touch it" >&2; exit 2; }

QA_USER=slopos-qa-lock
GOOD='correct horse 9' BAD='wrong battery 7'
WORK="$(mktemp -d)"
chmod 755 "$WORK"
FAILED=0
XVFB= OPENBOX= LOCK= CREATED=
cleanup() {
  [ -n "$LOCK" ] && kill "$LOCK" 2>/dev/null
  [ -n "$CREATED" ] && pkill -u "$QA_USER" -x slopos-lock 2>/dev/null
  [ -n "$OPENBOX" ] && kill "$OPENBOX" 2>/dev/null
  [ -n "${COMPOSITOR:-}" ] && kill "$COMPOSITOR" 2>/dev/null
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  wait 2>/dev/null
  rm -f "$PAMFILE"
  # Only an account this run created is removed, never a pre-existing one.
  # userdel refuses while a process of the user is still exiting.
  if [ -n "$CREATED" ]; then
    for _ in $(seq 1 25); do
      userdel -r "$QA_USER" >/dev/null 2>&1
      id "$QA_USER" >/dev/null 2>&1 || break
      sleep 0.2
    done
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }

id "$QA_USER" >/dev/null 2>&1 && { echo "lock-runtime: $QA_USER already exists; refusing to touch it" >&2; exit 2; }
useradd -m -s /bin/bash "$QA_USER" || { echo "lock-runtime: cannot add a user" >&2; exit 2; }
CREATED=1
printf '%s:%s\n' "$QA_USER" "$GOOD" | chpasswd
UID_QA=$(id -u "$QA_USER")
RUN="$WORK/run"; mkdir -p "$RUN"; chown "$QA_USER" "$RUN"; chmod 700 "$RUN"
as_user() { setpriv --reuid="$UID_QA" --regid="$(id -g "$QA_USER")" --init-groups env \
  HOME="/home/$QA_USER" XDG_RUNTIME_DIR="$RUN" LC_ALL=C.UTF-8 DISPLAY="$DISPLAY" "$@"; }

. "$(dirname "$0")/xvfb-lib.sh"
start_xvfb "$WORK/xvfb.log" -ac || exit 2
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
# LOCK_QA_COMPOSITOR=1 runs the whole check under a compositing manager, which
# makes the server report a covered window as unobscured.
if [ "${LOCK_QA_COMPOSITOR:-0}" = 1 ]; then
  command -v xcompmgr >/dev/null || { echo "LOCK_QA_COMPOSITOR needs xcompmgr" >&2; exit 2; }
  xcompmgr >"$WORK/xcompmgr.log" 2>&1 &
  COMPOSITOR=$!
  sleep 1
  kill -0 "$COMPOSITOR" 2>/dev/null
  check "a compositing manager is running" $?
fi

# 1. No PAM service: refuse to lock rather than lock the user out.
as_user "$BIN" >"$WORK/nopam.out" 2>&1
status=$?
[ "$status" -eq 3 ]
check "with no PAM service installed the lock refuses and exits 3 (status $status)" $?
grep -q "not locking" "$WORK/nopam.out"
rc=$?
check "it says why: $(head -n 1 "$WORK/nopam.out")" "$rc"

# 2. With the service installed, the lock takes a password.
install -m 644 "$PAMSRC" "$PAMFILE"
# Lock a smaller screen than the server's, so that it can grow while locked.
screen_size() { xwininfo -root | awk '/Width:|Height:/ { printf "%s ", $2 }'; }
FULL="$(screen_size)"
python3 -I "$(dirname "$0")/x11-resize-screen.py" 1024 640
[ "$(screen_size)" = "1024 640 " ]
check "the screen is 1024x640 before locking" $?
as_user "$BIN" >"$WORK/lock.out" 2>&1 &
LOCK=$!
sleep 4
kill -0 "$LOCK" 2>/dev/null
check "the lock is running and covering the screen" $?
# A display that grows while locked (one plugged in or enlarged) is covered too.
# shellcheck disable=SC2086 # two numbers
python3 -I "$(dirname "$0")/x11-resize-screen.py" $FULL
sleep 1
[ "$(screen_size)" = "$FULL" ]
check "the screen grew to ${FULL% } while locked" $?
lock_size="$(xwininfo -name 'Screen locked' | awk '/Width:|Height:/ { printf "%s ", $2 }')"
[ "$lock_size" = "$FULL" ]
check "the lock grew with it (lock ${lock_size:-none}, screen $FULL)" $?
# The same fact as pixels: the bottom-right corner is the lock's backdrop.
import -window root "$WORK/grown.png"
corner=$(convert "$WORK/grown.png" -format '%[hex:u.p{1270,790}]' info: 2>/dev/null)
[ "$corner" = "1E1E1E" ]
check "the newly shown part of the screen is covered (${corner:-unread})" $?
[ -n "$OUT" ] && import -window root "$OUT/lock-locked.png"
# Something mapped after the lock (a notification, a new window) must not end
# up above it: the lock raises itself when it is covered.
lock_win=$(xwininfo -root -children | grep '"Screen locked"' | grep -oE '0x[0-9a-f]+' | head -n 1)
as_user python3 "$(dirname "$0")/x11-override-window.py" 6 >"$WORK/cover.out" 2>&1 &
COVER=$!
sleep 2
cover_win=$(head -n 1 "$WORK/cover.out")
# xwininfo lists the root's children from the top of the stack down. The
# covering window (override-redirect, like a toast) must exist and sit below
# the lock.
children=$(xwininfo -root -children | grep -E '^ +0x')
top=$(printf '%s\n' "$children" | head -n 1 | grep -oE '0x[0-9a-f]+' | head -n 1)
printf '%s\n' "$children" | grep -q ' 300x120+200+200'
check "the covering window is mapped (${cover_win:-none})" $?
[ -n "$lock_win" ] && [ "$((top))" -eq "$((lock_win))" ]
check "a window mapped after the lock does not stay above it (top ${top:-none}, lock ${lock_win:-none})" $?
# The same fact as pixels: the covering window is solid red, so the screen
# where it sits must not be red while the lock is up.
import -window root "$WORK/covered.png"
cover_pixel=$(convert "$WORK/covered.png" -format '%[hex:u.p{350,260}]' info: 2>/dev/null)
[ -n "$cover_pixel" ] && [ "$cover_pixel" != "FF0000" ]
check "the screen where the covering window sits is not its colour (${cover_pixel:-unread})" $?
[ -n "$OUT" ] && cp "$WORK/covered.png" "$OUT/lock-covered.png"
kill "$COVER" 2>/dev/null
sleep 0.5
xdotool type --delay 40 "$BAD"
xdotool key Return
sleep 4
kill -0 "$LOCK" 2>/dev/null
check "a wrong password keeps the screen locked" $?
[ -n "$OUT" ] && import -window root "$OUT/lock-wrong.png"
xdotool type --delay 40 "$GOOD"
xdotool key Return
for _ in $(seq 1 50); do kill -0 "$LOCK" 2>/dev/null || break; sleep 0.2; done
if kill -0 "$LOCK" 2>/dev/null; then
  kill "$LOCK" 2>/dev/null; check "the right password unlocks and the lock exits" 1
else
  wait "$LOCK"; status=$?
  [ "$status" -eq 0 ]
  check "the right password unlocks and the lock exits 0 (status $status)" $?
fi
LOCK=
# 3. A password that is due for a change is still the user's password: PAM
# says so only after accepting it. An account that has expired is not let in.
relock_and_type() {
  as_user "$BIN" >>"$WORK/relock.out" 2>&1 &
  LOCK=$!
  sleep 3
  xdotool type --delay 40 "$GOOD"
  xdotool key Return
  for _ in $(seq 1 50); do kill -0 "$LOCK" 2>/dev/null || break; sleep 0.2; done
}
# $LOCK is the shell around the lock, so stop the lock itself by name, and wait
# for it to be gone: the next one cannot grab while it holds on.
stop_lock() {
  pkill -u "$UID_QA" -x slopos-lock
  for _ in $(seq 1 25); do pgrep -u "$UID_QA" -x slopos-lock >/dev/null || break; sleep 0.2; done
  wait "$LOCK" 2>/dev/null
  LOCK=
}
chage -d 0 "$QA_USER"
relock_and_type
if kill -0 "$LOCK" 2>/dev/null; then
  stop_lock; check "an expired password unlocks" 1
else
  wait "$LOCK"; status=$?
  [ "$status" -eq 0 ]
  check "an expired password unlocks (status $status)" $?
fi
chage -d "$(date +%F)" -E 1 "$QA_USER"
relock_and_type
kill -0 "$LOCK" 2>/dev/null
check "an expired account stays locked" $?
stop_lock
! grep -qF "$GOOD" "$WORK/lock.out" "$WORK/relock.out" && ! grep -qF "$BAD" "$WORK/lock.out"
check "neither password is in the lock's output" $?
exit "$FAILED"
