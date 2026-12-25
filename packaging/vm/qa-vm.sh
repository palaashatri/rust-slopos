#!/usr/bin/env bash
# In-guest release QA for an installed SLOPOS-I X11 verification VM.
set -euo pipefail

QA="${QA_DIR:-$HOME/qa/slopos-vm}"
DISPLAY="${DISPLAY:-:0}"
export DISPLAY
mkdir -p "$QA"
exec > >(tee "$QA/qa-vm.log") 2>&1

step() { printf '\n=== [%s] %s ===\n' "$(date +%H:%M:%S)" "$*"; }
fail() { echo "ERROR: $*" >&2; exit 1; }

step "installed release assets"
for binary in slopos-session slopos-shell slopos-calculator slopos-control-panels slopos-software slopos-volume-mixer start-slopos-i slopos-recovery; do
  command -v "$binary" >/dev/null 2>&1 || fail "$binary is not installed"
done
session_asset=""
for candidate in /usr/share/xsessions/slopos-i.desktop /usr/local/share/xsessions/slopos-i.desktop; do
  if [[ -s "$candidate" ]]; then
    session_asset="$candidate"
    break
  fi
done
test -n "$session_asset" || fail "missing installed X11 session descriptor"
for asset in \
  "$session_asset" \
  /usr/local/share/applications/slopos-browser.desktop \
  /usr/local/share/slopos-i/openbox/rc.xml \
  /usr/local/share/slopos-i/mimeapps.list \
  /usr/local/share/slopos-i/slopos-logo.png \
  /usr/local/share/slopos-i/recovery/appearance \
  /usr/local/share/slopos-i/recovery/openbox/rc.xml \
  /usr/local/share/slopos-i/recovery/openbox/menu.xml \
  /usr/local/share/themes/slopos-openbox/openbox-3/themerc \
  /usr/local/share/themes/slopos-gtk/gtk-3.0/gtk.css; do
  test -s "$asset" || fail "missing installed asset: $asset"
done
grep -Fqx platinum /usr/local/share/slopos-i/recovery/appearance ||
  fail "installed recovery default does not reset to Platinum"
for obsolete_session in \
  /usr/share/wayland-sessions/slopos-i.desktop \
  /usr/local/share/wayland-sessions/slopos-i.desktop; do
  ! test -e "$obsolete_session" || fail "obsolete Wayland session is installed: $obsolete_session"
done

step "UEFI boot and installed loader"
test -d /sys/firmware/efi || fail "installed VM is not booted through UEFI"
test -r /sys/firmware/efi/fw_platform_size || fail "UEFI runtime metadata is unavailable"
efi_loader=""
for candidate in \
  /boot/EFI/BOOT/BOOTX64.EFI \
  /boot/EFI/SLOPOS-QA/grubx64.efi \
  /boot/efi/EFI/BOOT/BOOTX64.EFI \
  /boot/efi/EFI/SLOPOS-QA/grubx64.efi; do
  if [[ -s "$candidate" ]]; then
    efi_loader="$candidate"
    break
  fi
done
test -n "$efi_loader" || fail "installed EFI loader was not found under /boot"
echo "EFI_BOOT_STATUS_0=firmware=$(< /sys/firmware/efi/fw_platform_size) loader=$efi_loader"

step "X11 session identity and processes"
command -v xdpyinfo >/dev/null || fail "xdpyinfo is required"
command -v xrandr >/dev/null || fail "xrandr is required"
command -v xdotool >/dev/null || fail "xdotool is required"
command -v wmctrl >/dev/null || fail "wmctrl is required"
xdpyinfo -display "$DISPLAY" >/dev/null
pgrep -x openbox >/dev/null || fail "Openbox is not running"
pgrep -x slopos-shell >/dev/null || fail "the top bar (the supervised shell child) is not running"
test "$(pgrep -xc slopos-shell)" -eq 1 || fail "exactly one shell instance is required"
xdotool search --onlyvisible --name "^SLOPOS Top Bar$" >/dev/null
! xdotool search --onlyvisible --name "^SLOPOS Application Strip$" >/dev/null 2>&1 || fail "retired application strip returned"

step "shell geometry"
XRANDR_CURRENT="$(xrandr --current)"
grep -q ' connected ' <<<"$XRANDR_CURRENT" || fail "xrandr reports no connected output"
read -r screen_width screen_height < <(
  sed -nE 's/.*current ([0-9]+) x ([0-9]+).*/\1 \2/p' <<<"$XRANDR_CURRENT" | head -1
)
test -n "${screen_width:-}" && test -n "${screen_height:-}" || fail "cannot read XRandR geometry"
bar_id="$(xdotool search --onlyvisible --name "^SLOPOS Top Bar$" | head -1)"
bar_geometry="$(xdotool getwindowgeometry --shell "$bar_id")"
grep -q "WIDTH=$screen_width" <<<"$bar_geometry" || fail "top bar does not span the screen"

echo "screen=${screen_width}x${screen_height}"
# Record the active mode's refresh-rate token when the X11 driver exposes it.
# This is diagnostic evidence only; it does not claim physical high-refresh or
# VRR support, which requires a real monitor and GPU-backed run.
current_mode_line="$(awk '
  / connected / && !seen { in_output=1; seen=1; next }
  in_output && /^[^[:space:]]/ { exit }
  in_output && /^[[:space:]]+[0-9]+x[0-9]+[[:space:]]/ && /\*/ { print; exit }
' <<<"$XRANDR_CURRENT")"
refresh_token="$(grep -oE '[0-9]+([.][0-9]+)?\*' <<<"$current_mode_line" | head -1 | tr -d '*' || true)"
echo "X11_ACTIVE_REFRESH_HZ=${refresh_token:-unknown}"
available_refresh_hz="$(awk '
  / connected / && !seen { in_output=1; seen=1; next }
  in_output && /^[^[:space:]]/ { exit }
  in_output && /^[[:space:]]+[0-9]+x[0-9]+[[:space:]]/ {
    line=$0
    sub(/^[[:space:]]+[0-9]+x[0-9]+[[:space:]]+/, "", line)
    gsub(/[+*]/, "", line)
    count=split(line, rates, /[[:space:]]+/)
    for (i=1; i<=count; i++) {
      if (rates[i] ~ /^[0-9]+([.][0-9]+)?$/) {
        printf "%s%s", separator, rates[i]
        separator=" "
      }
    }
  }
' <<<"$XRANDR_CURRENT")"
echo "X11_AVAILABLE_REFRESH_HZ=${available_refresh_hz:-unknown}"
if [[ -n "${SLOPOS_MIN_REFRESH_HZ:-}" ]]; then
  [[ "$SLOPOS_MIN_REFRESH_HZ" =~ ^[0-9]+([.][0-9]+)?$ ]] ||
    fail "SLOPOS_MIN_REFRESH_HZ must be numeric"
  awk -v minimum="$SLOPOS_MIN_REFRESH_HZ" \
    'BEGIN { exit !(minimum + 0 > 0) }' ||
    fail "SLOPOS_MIN_REFRESH_HZ must be greater than zero"
  [[ "$refresh_token" =~ ^[0-9]+([.][0-9]+)?$ ]] ||
    fail "active X11 refresh rate is unknown; cannot satisfy SLOPOS_MIN_REFRESH_HZ=$SLOPOS_MIN_REFRESH_HZ"
  awk -v actual="$refresh_token" -v minimum="$SLOPOS_MIN_REFRESH_HZ" \
    'BEGIN { exit !(actual + 0 >= minimum + 0) }' ||
    fail "active X11 refresh ${refresh_token}Hz is below requested ${SLOPOS_MIN_REFRESH_HZ}Hz"
  echo "X11_MIN_REFRESH_HZ_STATUS_0=${SLOPOS_MIN_REFRESH_HZ}"
fi

step "launcher singleton and keyboard behavior"
# The launcher is a popup of the top bar (SIGUSR1, what Super+Space sends), so
# it has no window name of its own: compare screenshots instead.
command -v scrot >/dev/null 2>&1 || fail "scrot is required to observe the launcher"
before="$(pgrep -xc slopos-shell)"
scrot -z "$QA/launcher-idle.png"
pkill -USR1 -x slopos-shell
sleep 1
scrot -z "$QA/launcher-open.png"
cmp -s "$QA/launcher-idle.png" "$QA/launcher-open.png" && fail "Search did not open"
after="$(pgrep -xc slopos-shell)"
test "$before" -eq 1 && test "$after" -eq 1 || fail "Search created a duplicate top bar"
xdotool key Escape
sleep 0.5
scrot -z "$QA/launcher-closed.png"
cmp -s "$QA/launcher-open.png" "$QA/launcher-closed.png" && fail "Escape did not dismiss Search"

step "Control Panels and Software windows"
slopos-control-panels >"$QA/control-panels.log" 2>&1 & SETTINGS_PID=$!
slopos-software >"$QA/software.log" 2>&1 & CATALOGUE_PID=$!
cleanup_apps() {
  kill "${SETTINGS_PID:-}" "${CATALOGUE_PID:-}" 2>/dev/null || true
}
trap cleanup_apps EXIT
for _ in $(seq 1 40); do
  xdotool search --onlyvisible --name "^Control Panels$" >/dev/null 2>&1 && break
  sleep 0.1
done
xdotool search --onlyvisible --name "^Control Panels$" >/dev/null || fail "Control Panels window missing"
for _ in $(seq 1 40); do
  xdotool search --onlyvisible --name "^Software$" >/dev/null 2>&1 && break
  sleep 0.1
done
xdotool search --onlyvisible --name "^Software$" >/dev/null || fail "Software window missing"

step "capture VM evidence"
command -v scrot >/dev/null 2>&1 || fail "scrot is required for VM evidence"
scrot -z "$QA/installed-session-${screen_width}x${screen_height}.png"
test -s "$QA/installed-session-${screen_width}x${screen_height}.png" || fail "VM screenshot is missing or empty"

# Close ordinary application windows before intentionally restarting shell
# infrastructure so recovery failures cannot be hidden behind unrelated apps.
cleanup_apps
wait "${SETTINGS_PID:-}" 2>/dev/null || true
wait "${CATALOGUE_PID:-}" 2>/dev/null || true
SETTINGS_PID=""
CATALOGUE_PID=""
trap - EXIT

step "installer purge and installed launchers"
# Calamares is the installer used only from live media. An installed system must
# not keep it, its branding, or a desktop entry that would start it again.
! command -v calamares >/dev/null 2>&1 || fail "Calamares installer binary is still installed"
for leftover in /etc/calamares /usr/share/calamares /usr/share/applications/calamares.desktop; do
  ! test -e "$leftover" || fail "installer leftover remains: $leftover"
done
for entry_dir in /usr/share/applications /usr/local/share/applications "$HOME/Desktop"; do
  if [[ -d "$entry_dir" ]] && grep -Rqi '^Name=Install SLOPOS' "$entry_dir" 2>/dev/null; then
    fail "an installer launcher remains in $entry_dir"
  fi
done
echo "INSTALLER_PURGE_STATUS_0"

# Every process started below is recorded here and stopped before the evidence
# screenshot, so these checks never leave windows on the captured desktop.
integration_pids=()
stop_integration_app() {
  local pid="$1"
  [[ -n "$pid" ]] || return 0
  kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
  sleep 0.3
  kill -KILL -- "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}
stop_all_integration_apps() {
  for pid in ${integration_pids[@]+"${integration_pids[@]}"}; do
    stop_integration_app "$pid"
  done
  integration_pids=()
}
trap stop_all_integration_apps EXIT

# Wait for a visible window owned by the given PID (slopos-ui sets _NET_WM_PID).
wait_for_pid_window() {
  local pid="$1" window=""
  for _ in $(seq 1 50); do
    window="$(xdotool search --onlyvisible --pid "$pid" 2>/dev/null | head -1 || true)"
    [[ -n "$window" ]] && break
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
  done
  printf '%s\n' "$window"
}

step "plain-text default opens the native Text Editor"
mimeapps=/usr/local/share/slopos-i/mimeapps.list
grep -Fqx 'text/plain=slopos-text-editor.desktop' "$mimeapps" ||
  fail "text/plain is not routed to the native Text Editor in $mimeapps"
if command -v xdg-mime >/dev/null 2>&1; then
  # Query with the session's own XDG search path (see scripts/start-slopos-i):
  # SSH sessions do not inherit it, so the installed MIME file would be missed.
  editor_default="$(XDG_DATA_DIRS="/usr/local/share:/usr/share" \
    XDG_CONFIG_DIRS="/usr/local/share/slopos-i:/etc/xdg" \
    xdg-mime query default text/plain 2>/dev/null || true)"
  [[ "$editor_default" == slopos-text-editor.desktop ]] ||
    fail "xdg-mime reports text/plain default as '${editor_default:-none}'"
fi
editor_file="$QA/editor-role.txt"
printf '%s\n' 'SLOPOS editor role check' >"$editor_file"
setsid slopos-text-editor "$editor_file" >"$QA/editor-role.log" 2>&1 &
editor_pid=$!
integration_pids=("$editor_pid")
[[ -n "$(wait_for_pid_window "$editor_pid")" ]] ||
  fail "Text Editor did not open a window for $editor_file (see $QA/editor-role.log)"
stop_integration_app "$editor_pid"
integration_pids=()
echo "EDITOR_ROLE_STATUS_0"

step "desktop launchers open a window"
launched_count=0
for desktop in /usr/local/share/applications/slopos-*.desktop /usr/share/applications/slopos-*.desktop; do
  test -f "$desktop" || continue
  name="$(basename "$desktop" .desktop)"
  # The session entry starts the session itself, and the browser entry needs
  # a network-facing wrapper; neither is a plain launcher check.
  case "$name" in slopos-i|slopos-browser) continue ;; esac
  grep -Fqx 'Terminal=false' "$desktop" || continue
  exec_line="$(sed -n 's/^Exec=//p' "$desktop" | head -1)"
  [[ -n "$exec_line" ]] || fail "$name has no Exec line"
  # Split the Exec line without eval and drop field codes (%f, %U, ...),
  # which is what a menu click does when no file is supplied.
  read -ra raw_argv <<<"$exec_line"
  argv=()
  for token in "${raw_argv[@]}"; do
    case "$token" in
      %[fFuUdDnNickvm]) ;;
      *) argv+=("$token") ;;
    esac
  done
  [[ ${#argv[@]} -gt 0 ]] || fail "$name Exec line has no program"
  command -v "${argv[0]}" >/dev/null 2>&1 || fail "$name launcher binary is missing: ${argv[0]}"
  setsid "${argv[@]}" >"$QA/launch-$name.log" 2>&1 &
  app_pid=$!
  integration_pids=("$app_pid")
  [[ -n "$(wait_for_pid_window "$app_pid")" ]] ||
    fail "$name did not open a visible window from its launcher (see $QA/launch-$name.log)"
  stop_integration_app "$app_pid"
  integration_pids=()
  launched_count=$((launched_count + 1))
  echo "LAUNCHER_OK $name"
done
test "$launched_count" -gt 0 || fail "no slopos launcher was found under the application directories"
echo "LAUNCHER_STATUS_0=${launched_count}"

step "Lock Screen starts and covers the display"
command -v slopos-lock >/dev/null 2>&1 || fail "slopos-lock is not installed"
test -s /etc/pam.d/slopos-lock || fail "PAM service /etc/pam.d/slopos-lock is missing"
slopos-lock >"$QA/lock.log" 2>&1 &
lock_pid=$!
integration_pids=("$lock_pid")
sleep 3
kill -0 "$lock_pid" 2>/dev/null || fail "slopos-lock exited within 3 seconds (see $QA/lock.log)"
lock_window="$(xdotool search --onlyvisible --pid "$lock_pid" 2>/dev/null | head -1 || true)"
[[ -n "$lock_window" ]] || fail "slopos-lock shows no visible window"
lock_geometry="$(xdotool getwindowgeometry --shell "$lock_window")"
grep -qx "WIDTH=$screen_width" <<<"$lock_geometry" &&
  grep -qx "HEIGHT=$screen_height" <<<"$lock_geometry" ||
  fail "lock window does not cover the ${screen_width}x${screen_height} display"
stop_integration_app "$lock_pid"
integration_pids=()
echo "LOCK_SCREEN_STATUS_0"

stop_all_integration_apps
trap - EXIT

step "installed configuration recovery"
recovery_backup="$QA/recovery-backup"
rm -rf "$recovery_backup"
mkdir -p "$HOME/.config/slopos-i"
printf '%s\n' graphite >"$HOME/.config/slopos-i/appearance"
printf '%s\n' preserve-installed-user-state >"$HOME/.config/slopos-i/qa-user-marker"
supervisor_before="$(pgrep -xo slopos-session)"
wm_before="$(pgrep -xo openbox)"
shell_before="$(pgrep -xo slopos-shell)"
test -n "$supervisor_before" && test -n "$wm_before" && test -n "$shell_before" ||
  fail "cannot capture pre-recovery process identities"
echo "RECOVERY_PROCESSES_BEFORE:"
ps -eo pid,ppid,etime,user,args 2>/dev/null | grep -E 'slopos|openbox|start-slopos' | grep -v grep || true
SLOPOS_RECOVERY_BACKUP_DIR="$recovery_backup" slopos-recovery | tee "$QA/recovery.log"
grep -Fqx 'SLOPOS_RECOVERY_STATUS_0' "$QA/recovery.log" || fail "installed recovery marker missing"
supervisor_after="$(pgrep -xo slopos-session)"
wm_after="$(pgrep -xo openbox)"
shell_after="$(pgrep -xo slopos-shell)"
if [ "$supervisor_after" != "$supervisor_before" ]; then
  echo "RECOVERY_SUPERVISOR before=$supervisor_before after=$supervisor_after"
  echo "RECOVERY_PROCESSES_AFTER:"
  ps -eo pid,ppid,etime,user,args 2>/dev/null | grep -E 'slopos|openbox|start-slopos' | grep -v grep || true
fi
test "$supervisor_after" = "$supervisor_before" || fail "installed recovery replaced the healthy session supervisor"
test "$wm_after" != "$wm_before" || fail "installed recovery did not replace Openbox"
test "$shell_after" != "$shell_before" || fail "installed recovery did not replace the shell"
test "$(pgrep -xc slopos-session)" -eq 1 || fail "installed recovery created duplicate supervisors"
test "$(pgrep -xc openbox)" -eq 1 || fail "installed recovery created duplicate Openbox processes"
test "$(pgrep -xc slopos-shell)" -eq 1 || fail "installed recovery created duplicate shells"
grep -Fqx graphite "$recovery_backup/slopos-i/appearance" || fail "recovery did not preserve previous appearance"
grep -Fqx preserve-installed-user-state "$recovery_backup/slopos-i/qa-user-marker" || fail "recovery did not preserve user config"
grep -Fqx platinum "$HOME/.config/slopos-i/appearance" || fail "recovery did not stage Platinum reset state"
for _ in $(seq 1 80); do
  if xdotool search --onlyvisible --name "^SLOPOS Top Bar$" >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done
xdotool search --onlyvisible --name "^SLOPOS Top Bar$" >/dev/null || fail "top bar did not recover"
! xdotool search --onlyvisible --name "^SLOPOS Application Strip$" >/dev/null 2>&1 || fail "retired application strip returned"
scrot -z "$QA/installed-recovered-${screen_width}x${screen_height}.png"
test -s "$QA/installed-recovered-${screen_width}x${screen_height}.png" || fail "recovery screenshot is missing or empty"
echo "INSTALLED_RECOVERY_STATUS_0"

step "source/install contract"
source_root="${SLOPOS_SOURCE_ROOT:-$HOME/slopos-i}"
case "$source_root" in
  /*) ;;
  *) fail "SLOPOS_SOURCE_ROOT must be an absolute path: $source_root" ;;
esac
test -e "$source_root/.git" || fail "pinned source checkout is missing: $source_root"
source_commit="$(git -C "$source_root" rev-parse --verify HEAD 2>/dev/null)" ||
  fail "pinned source checkout has no readable HEAD: $source_root"
[[ "$source_commit" =~ ^[0-9a-fA-F]{40}$ ]] ||
  fail "pinned source checkout reported an invalid commit: $source_commit"
if [[ -n "${SLOPOS_EXPECTED_COMMIT:-}" ]]; then
  [[ "$SLOPOS_EXPECTED_COMMIT" =~ ^[0-9a-fA-F]{40}$ ]] ||
    fail "SLOPOS_EXPECTED_COMMIT must be a full 40-character commit SHA"
  [[ "$source_commit" == "$SLOPOS_EXPECTED_COMMIT" ]] ||
    fail "pinned source commit $source_commit does not match expected $SLOPOS_EXPECTED_COMMIT"
fi
echo "SLOPOS_SOURCE_COMMIT=$source_commit"
cd "$source_root"
# Scan only files that can ship the product. QA helpers intentionally carry
# negative assertions containing the forbidden terms; recursively scanning
# scripts/ would therefore make a healthy installed VM fail its own check.
shipping_files=(
  Cargo.toml
  install.sh
  scripts/start-slopos-i
  scripts/install-session-files.sh
  scripts/slopos-recovery.sh
  packaging/slopos-i.desktop
  packaging/slopos-browser.desktop
  packaging/arch/PKGBUILD
  packaging/debian/changelog
  packaging/debian/control
  packaging/debian/rules
  packaging/iso/build-iso.sh
  packaging/iso/packages.x86_64
  packaging/deps/arch.txt
  packaging/deps/ubuntu.txt
  packaging/deps/arch-build.txt
  packaging/deps/ubuntu-build.txt
  packaging/vm/arch-install.sh
)
for path in "${shipping_files[@]}"; do
  test -f "$path" || fail "missing source-contract file: $path"
  if grep -Eiq '(^|[^[:alnum:]])(wayland|smithay|wlroots|xwayland|slopos-compositor)([^[:alnum:]]|$)' "$path"; then
    fail "obsolete display-stack reference remains in shipping file: $path"
  fi
done
echo "shipping source contract clean (${#shipping_files[@]} files)"
echo "SLOPOS_SOURCE_CONTRACT_STATUS_0"

echo "SLOPOS_X11_INSTALLED_VM_QA=PASS"
echo "Evidence directory: $QA"
