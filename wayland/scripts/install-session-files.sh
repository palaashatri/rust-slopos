#!/usr/bin/env bash
# install-session-files.sh — install greeter/session packaging under PREFIX.
#
# Copies packaging desktops + start-slopos-i (and optional systemd user unit)
# into an FHS layout matching SessionPackagingLayout::under_prefix:
#
#   $PREFIX/share/wayland-sessions/slopos-i.desktop
#   $PREFIX/bin/start-slopos-i
#   $PREFIX/lib/systemd/user/slopos-i.service
#   $PAM_DIR/slopos-lock              (the screen lock's password service)
#
# Usage:
#   ./scripts/install-session-files.sh [--dry-run] [--prefix PREFIX]
#       [--pam-dir DIR] [--pam-flavor debian|arch]
#
# Defaults:
#   PREFIX=/usr/local
#   PAM_DIR=/etc/pam.d
#   PAM flavor is read from /etc/os-release (ID / ID_LIKE); pass
#   --pam-flavor when detection fails.
#
# Does NOT claim a live display manager was configured or tested. After install,
# pick SLOPOS-I on the greeter on a real seat to prove §12 criterion 1.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PREFIX="/usr/local"
PAM_DIR="/etc/pam.d"
PAM_FLAVOR=""
DRY_RUN=0

usage() {
  cat <<EOF
Usage: $(basename "$0") [--dry-run] [--prefix PREFIX] [--pam-dir DIR]
       [--pam-flavor debian|arch] [-h|--help]

Install SLOPOS-I session files for display-manager greeters.

  --dry-run          Print actions without writing files
  --prefix PATH      Install prefix (default: /usr/local)
  --pam-dir DIR      Directory for the lock's PAM service (default: /etc/pam.d)
  --pam-flavor NAME  debian (Debian, Ubuntu) or arch; default: detect from os-release
  -h, --help         Show this help

Artifacts (from repo):
  packaging/slopos-i-wayland.desktop → \$PREFIX/share/wayland-sessions/slopos-i.desktop
  (packaging/slopos-i.desktop is validated by the verify scripts but NOT
   installed: it is a Wayland entry and must not replace the X11 session at
   \$PREFIX/share/xsessions/slopos-i.desktop, which the X11 product owns.)
  scripts/start-slopos-i             → \$PREFIX/bin/start-slopos-i
  packaging/slopos-i.service         → \$PREFIX/lib/systemd/user/slopos-i.service
  packaging/pam/slopos-lock.<flavor> → \$PAM_DIR/slopos-lock

Note: Exec=start-slopos-i requires \$PREFIX/bin on PATH for the greeter user.
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --prefix)
      PREFIX="${2:?--prefix requires a path}"
      shift 2
      ;;
    --prefix=*)
      PREFIX="${1#--prefix=}"
      shift
      ;;
    --pam-dir)
      PAM_DIR="${2:?--pam-dir requires a path}"
      shift 2
      ;;
    --pam-flavor)
      PAM_FLAVOR="${2:?--pam-flavor requires debian or arch}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "install-session-files: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

# Pick the PAM service that matches the distro. The lock checks the password
# of the logged-in user through this service, so a wrong file is a real
# security problem; an unknown distro must be answered with --pam-flavor.
detect_pam_flavor() {
  local os_release="${OS_RELEASE:-/etc/os-release}" id="" like=""
  if [[ -r "$os_release" ]]; then
    id="$(. "$os_release" 2>/dev/null && printf '%s' "${ID:-}")"
    like="$(. "$os_release" 2>/dev/null && printf '%s' "${ID_LIKE:-}")"
  fi
  case " $id $like " in
    *" arch "*) echo arch ;;
    *" debian "*|*" ubuntu "*) echo debian ;;
    *) echo "" ;;
  esac
}

if [[ -z "$PAM_FLAVOR" ]]; then
  PAM_FLAVOR="$(detect_pam_flavor)"
fi
case "$PAM_FLAVOR" in
  debian|arch) ;;
  *)
    echo "install-session-files: cannot pick the PAM service for this distro; pass --pam-flavor debian|arch" >&2
    exit 2
    ;;
esac

WAYLAND_SRC="$ROOT/packaging/slopos-i-wayland.desktop"
START_SRC="$ROOT/scripts/start-slopos-i"
SERVICE_SRC="$ROOT/packaging/slopos-i.service"
PAM_SRC="$ROOT/packaging/pam/slopos-lock.$PAM_FLAVOR"

WAYLAND_DST="$PREFIX/share/wayland-sessions/slopos-i.desktop"
START_DST="$PREFIX/bin/start-slopos-i"
SERVICE_DST="$PREFIX/lib/systemd/user/slopos-i.service"
PAM_DST="$PAM_DIR/slopos-lock"

for src in "$WAYLAND_SRC" "$START_SRC" "$SERVICE_SRC" "$PAM_SRC"; do
  if [[ ! -f "$src" ]]; then
    echo "install-session-files: missing source: $src" >&2
    exit 1
  fi
done

run_install() {
  local mode="$1" src="$2" dst="$3"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "DRY-RUN install -Dm${mode} $src $dst"
  else
    install -Dm"${mode}" "$src" "$dst"
    echo "installed $dst"
  fi
}

echo "install-session-files: PREFIX=$PREFIX dry_run=$DRY_RUN"
echo "install-session-files: source tree=$ROOT"
echo "install-session-files: note — packaging only; live greeter login not verified by this script"
echo "install-session-files: PAM flavor=$PAM_FLAVOR"

run_install 644 "$WAYLAND_SRC" "$WAYLAND_DST"
run_install 755 "$START_SRC" "$START_DST"
run_install 644 "$SERVICE_SRC" "$SERVICE_DST"
# An existing PAM service that differs from the one being installed is kept
# beside it, once: the first copy is never overwritten, so a later install
# cannot discard the original the administrator wrote.
PAM_BACKUP="$PAM_DST.slopos-orig"
keep_pam_backup() {
  if [[ ! -f "$PAM_DST" ]] || cmp -s "$PAM_SRC" "$PAM_DST"; then
    return 0
  fi
  if [[ -e "$PAM_BACKUP" ]]; then
    echo "install-session-files: keeping the existing backup $PAM_BACKUP"
    return 0
  fi
  if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "DRY-RUN keep $PAM_DST as $PAM_BACKUP"
  else
    cp -p "$PAM_DST" "$PAM_BACKUP"
    echo "kept $PAM_DST as $PAM_BACKUP"
  fi
}

keep_pam_backup
run_install 644 "$PAM_SRC" "$PAM_DST"

echo
if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "install-session-files: dry-run complete (no files written)"
else
  echo "install-session-files: install complete under $PREFIX"
  echo "install-session-files: ensure $PREFIX/bin is on PATH for greeter sessions"
  echo "install-session-files: log out and select SLOPOS-I on a real DM to prove session start"
fi
exit 0
