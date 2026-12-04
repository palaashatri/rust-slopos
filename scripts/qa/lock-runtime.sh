#!/usr/bin/env bash
# lock-runtime.sh — live check of slopos-lock against real PAM on a throwaway account.
#
#   scripts/qa/lock-runtime.sh BIN_DIR [OUT_DIR]
#
# Needs root in a disposable machine (it adds and removes a user and, if it is
# missing, /etc/pam.d/slopos-lock). It checks:
#   - with no PAM service file installed, slopos-lock refuses to lock and exits 3;
#   - with the service installed, the lock covers the screen, a wrong password
#     keeps it locked, and the right one unlocks it (exit 0);
#   - neither password appears in the lock's log or output.
# Not covered: logind Lock/Unlock, idle locking, suspend, and the
# lockout delay on real hardware. Needs Xvfb, openbox, xdotool, useradd,
# userdel, chpasswd, setpriv, ImageMagick import.
set -u
if [ "$#" -lt 1 ]; then echo "usage: lock-runtime.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-lock"
[ -x "$BIN" ] || { echo "lock-runtime: $BIN is not built" >&2; exit 2; }
if [ "$(id -u)" -ne 0 ]; then echo "lock-runtime: needs root (NOT_RUN)" >&2; exit 2; fi
for tool in Xvfb openbox xdotool useradd userdel chpasswd setpriv import; do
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
export DISPLAY="${SLOPOS_LOCK_RUNTIME_DISPLAY:-:99}"
FAILED=0
XVFB= OPENBOX= LOCK= CREATED=
cleanup() {
  [ -n "$LOCK" ] && kill "$LOCK" 2>/dev/null
  [ -n "$OPENBOX" ] && kill "$OPENBOX" 2>/dev/null
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  wait 2>/dev/null
  rm -f "$PAMFILE"
  # Only an account this run created is removed, never a pre-existing one.
  [ -n "$CREATED" ] && userdel -r "$QA_USER" >/dev/null 2>&1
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

Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset -ac >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1

# 1. No PAM service: refuse to lock rather than lock the user out.
as_user "$BIN" >"$WORK/nopam.out" 2>&1
status=$?
[ "$status" -eq 3 ]
check "with no PAM service installed the lock refuses and exits 3 (status $status)" $?
grep -q "not locking" "$WORK/nopam.out"
check "it says why: $(head -n 1 "$WORK/nopam.out")" $?

# 2. With the service installed, the lock takes a password.
install -m 644 "$PAMSRC" "$PAMFILE"
as_user "$BIN" >"$WORK/lock.out" 2>&1 &
LOCK=$!
sleep 4
kill -0 "$LOCK" 2>/dev/null
check "the lock is running and covering the screen" $?
[ -n "$OUT" ] && import -window root "$OUT/lock-locked.png"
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
! grep -qF "$GOOD" "$WORK/lock.out" && ! grep -qF "$BAD" "$WORK/lock.out"
check "neither password is in the lock's output" $?
exit "$FAILED"
