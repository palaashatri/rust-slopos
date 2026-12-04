#!/usr/bin/env bash
# supervisor-wakeups.sh — live check that the session supervisor sleeps until
# something happens instead of polling.
#
#   scripts/qa/supervisor-wakeups.sh BIN_DIR
#
# Starts a real session on a private Xvfb display, then checks that
#   - an idle supervisor wakes (voluntary context switches) at most twice
#     in 6 s (the old 250 ms poll woke 24 times);
#   - killing the shell restarts it promptly, from the child-exit wake-up;
#   - SIGTERM ends the session promptly.
# Needs Xvfb, openbox, dbus-run-session, xdotool.
set -u
[ "$#" -ge 1 ] || { echo "usage: supervisor-wakeups.sh BIN_DIR" >&2; exit 2; }
BIN_DIR="$(cd "$1" && pwd)"
for tool in Xvfb openbox dbus-run-session; do
  command -v "$tool" >/dev/null || { echo "supervisor-wakeups: $tool is required (NOT_RUN)" >&2; exit 2; }
done
for b in slopos-session slopos-topbar; do
  [ -x "$BIN_DIR/$b" ] || { echo "supervisor-wakeups: $BIN_DIR/$b is not built" >&2; exit 2; }
done
. "$(dirname "$0")/xvfb-lib.sh"
WORK="$(mktemp -d)"
export HOME="$WORK/home" XDG_RUNTIME_DIR="$WORK/run" XDG_CONFIG_HOME="$WORK/home/.config"
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"; chmod 700 "$XDG_RUNTIME_DIR"
export SLOPOS_SESSION_BIN="$BIN_DIR/slopos-session" SLOPOS_QA_NO_WELCOME=1 \
  SLOPOS_NO_COMPOSITOR=1 SLOPOS_NO_DOCK=1 SLOPOS_NO_DESKTOP=1
FAILED=0 XVFB= SESSION=
cleanup() {
  set +e
  [ -n "$SESSION" ] && kill "$SESSION" 2>/dev/null
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }

start_xvfb "$WORK/xvfb.log" || { echo "supervisor-wakeups: no X server (NOT_RUN)" >&2; exit 2; }
PATH="$BIN_DIR:$PATH" dbus-run-session -- "$BIN_DIR/slopos-session" >"$WORK/session.log" 2>&1 &
SESSION=$!
# The supervisor is slopos-session itself (dbus-run-session execs a child).
sup() { pgrep -x slopos-session | while read -r p; do
  tr '\0' '\n' <"/proc/$p/environ" 2>/dev/null | grep -qx "DISPLAY=$DISPLAY" && echo "$p"; done 2>/dev/null | head -1; }
topbar() { pgrep -x slopos-topbar | while read -r p; do
  tr '\0' '\n' <"/proc/$p/environ" 2>/dev/null | grep -qx "DISPLAY=$DISPLAY" && echo "$p"; done 2>/dev/null | head -1; }
for _ in $(seq 1 100); do [ -n "$(topbar)" ] && break; sleep 0.1; done
SUP="$(sup)"; TOP="$(topbar)"
[ -n "$SUP" ] && [ -n "$TOP" ] || { echo "supervisor-wakeups: session did not start" >&2; tail -20 "$WORK/session.log" >&2; exit 1; }
# Let crash-looping optional children (no polkit daemon here) use up their
# restart attempts, about 8 s of backoff; after that nothing is pending.
sleep 10

ctx() { awk '/^voluntary_ctxt_switches/ {print $2}' "/proc/$SUP/status"; }
A=$(ctx); sleep 6; B=$(ctx)
echo "idle wake-ups in 6 s: $((B - A))"
[ $((B - A)) -le 2 ]; check "idle supervisor wakes at most twice in 6 s" $?

kill -9 "$TOP"
NEW=
for _ in $(seq 1 40); do NEW="$(topbar)"; [ -n "$NEW" ] && [ "$NEW" != "$TOP" ] && break; NEW=; sleep 0.1; done
[ -n "$NEW" ]; check "a killed shell is restarted within 4 s" $?

kill -TERM "$SUP"
GONE=1
for _ in $(seq 1 50); do kill -0 "$SUP" 2>/dev/null || { GONE=0; break; }; sleep 0.1; done
check "SIGTERM ends the session within 5 s" $GONE
exit $FAILED
