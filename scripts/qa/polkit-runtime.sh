#!/usr/bin/env bash
# polkit-runtime.sh — the polkit agent against a real polkitd and its helper.
#
#   scripts/qa/polkit-runtime.sh TEST_BINARY
#
# TEST_BINARY is slopos-services' polkit_live test, built with
#   cargo test -p slopos-services --test polkit_live --no-run
# Needs root in a disposable machine: it adds and removes a user and a polkit
# action, and starts a system bus and polkitd if none is running.
# Where systemd runs, the checks happen inside a real login session, so the
# agent registers for that session as it does on a desktop. Without systemd
# (a container) there is no session, it registers for its own process, and a
# run that passes exits 3: partial, not a pass.
set -u
[ "$#" -eq 1 ] || { echo "usage: polkit-runtime.sh TEST_BINARY" >&2; exit 2; }
BIN="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
[ -x "$BIN" ] || { echo "polkit-runtime: $1 is not built" >&2; exit 2; }
[ "$(id -u)" -eq 0 ] || { echo "polkit-runtime: needs root (NOT_RUN)" >&2; exit 2; }
for tool in pkcheck dbus-daemon useradd userdel chpasswd setpriv; do
  command -v "$tool" >/dev/null || { echo "polkit-runtime: $tool is required" >&2; exit 2; }
done
ACTION=/usr/share/polkit-1/actions/org.slopos.qa.policy
[ -e "$ACTION" ] && { echo "polkit-runtime: $ACTION already exists; refusing to touch it" >&2; exit 2; }
QA_USER=slopos-qa-polkit
QA_PASSWORD='correct horse 9'
id "$QA_USER" >/dev/null 2>&1 && { echo "polkit-runtime: $QA_USER already exists; refusing to touch it" >&2; exit 2; }

WORK="$(mktemp -d)"
chmod 755 "$WORK"
BUS= POLKITD= CREATED=
cleanup() {
  [ -n "$POLKITD" ] && kill "$POLKITD" 2>/dev/null
  if [ -n "$BUS" ]; then kill "$BUS" 2>/dev/null; rm -f /run/dbus/system_bus_socket /run/dbus/pid; fi
  wait 2>/dev/null
  rm -f "$ACTION"
  # userdel refuses while a process of the user (the helper) is still exiting.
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

useradd -m -s /bin/bash "$QA_USER" || { echo "polkit-runtime: cannot add a user" >&2; exit 2; }
CREATED=1
printf '%s:%s\n' "$QA_USER" "$QA_PASSWORD" | chpasswd
cat >"$ACTION" <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<policyconfig>
  <action id="org.slopos.qa.authenticate">
    <description>SLOPOS polkit agent check</description>
    <message>The check needs your password.</message>
    <defaults>
      <allow_any>auth_self</allow_any>
      <allow_inactive>auth_self</allow_inactive>
      <allow_active>auth_self</allow_active>
    </defaults>
  </action>
</policyconfig>
XML
chmod 644 "$ACTION"

# The helper is setuid and clears its environment, so the bus has to be the
# system bus at its usual address.
if [ ! -S /run/dbus/system_bus_socket ]; then
  mkdir -p /run/dbus
  dbus-daemon --system --nofork --nopidfile >"$WORK/bus.log" 2>&1 &
  BUS=$!
  sleep 1
  polkitd="$(ls /usr/lib/polkit-1/polkitd /usr/libexec/polkitd 2>/dev/null | head -n 1)"
  "$polkitd" >"$WORK/polkitd.log" 2>&1 &
  POLKITD=$!
fi
sleep 2

cp "$BIN" "$WORK/polkit_live"
chmod 755 "$WORK/polkit_live"
cd "$WORK" || exit 2
if [ -d /run/systemd/system ]; then
  systemd-run --quiet --wait --pipe --collect -p User="$QA_USER" -p PAMName=login \
    -p WorkingDirectory="$WORK" --setenv=LANG=C.UTF-8 --setenv=SLOPOS_QA_SESSION=1 \
    --setenv=SLOPOS_QA_PASSWORD="$QA_PASSWORD" \
    "$WORK/polkit_live" --ignored --test-threads=1 --nocapture
else
  echo "polkit-runtime: no systemd here; login session registration is NOT_RUN"
  PARTIAL=1
  setpriv --reuid="$(id -u "$QA_USER")" --regid="$(id -g "$QA_USER")" --init-groups env \
    HOME="/home/$QA_USER" LANG=C.UTF-8 SLOPOS_QA_PASSWORD="$QA_PASSWORD" \
    "$WORK/polkit_live" --ignored --test-threads=1 --nocapture
fi
status=$?
if [ "$status" -ne 0 ]; then
  echo "--- polkitd"
  cat "$WORK/polkitd.log" 2>/dev/null || journalctl -u polkit -n 40 --no-pager
fi
# A run that skipped the login session is not a pass.
if [ "$status" -eq 0 ] && [ -n "${PARTIAL:-}" ]; then
  echo "polkit-runtime: PARTIAL (own-process checks passed, login session NOT_RUN)"
  exit 3
fi
exit "$status"
