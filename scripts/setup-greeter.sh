#!/usr/bin/env bash
# The greetd greeter for install.sh --with-greeter.
#
#   setup-greeter.sh check [PREFIX]             refuse what cannot end in a working login
#   setup-greeter.sh available arch|ubuntu      the release packages tuigreet
#   setup-greeter.sh packages arch|ubuntu       install greetd, tuigreet and startx
#   setup-greeter.sh configure arch|ubuntu PREFIX
#                                               keep the old config, write ours, enable
#
# SYSCONFDIR (/etc) and SYSTEMD_ETC (/etc/systemd/system) can be overridden.
set -euo pipefail

SYSCONFDIR="${SYSCONFDIR:-/etc}"
SYSTEMD_ETC="${SYSTEMD_ETC:-/etc/systemd/system}"

fail() {
  echo "ERROR: $*" >&2
  exit 1
}

# Two display managers fight over the screen, and enabling greetd would replace
# the login the user has. That is theirs to decide.
check() {
  local prefix="${1:-}"
  [[ -z "$prefix" || "$prefix" =~ ^/[A-Za-z0-9._/+-]*$ ]] ||
    fail "the greeter cannot start a session from a prefix with spaces or quotes: $prefix"
  local config="$SYSCONFDIR/greetd/config.toml"
  [[ ! -L "$config" ]] ||
    fail "$config is a symbolic link, so whatever manages it keeps it. Point its
greeter at 'startx ${prefix:-/usr/local}/bin/start-slopos-i' there."
  local link="$SYSTEMD_ETC/display-manager.service" target unit
  [[ -L "$link" ]] || return 0
  target="$(readlink "$link")"
  unit="$(basename "$target")"
  [[ "$unit" == "greetd.service" ]] && return 0
  fail "$unit is this machine's display manager, so --with-greeter would break its login.
SLOPOS-I appears in its session list without a greeter: rerun without --with-greeter.
To switch anyway, first make sure your release packages tuigreet
('apt-cache show tuigreet', or 'pacman -Si greetd-tuigreet' on Arch), then run
'systemctl disable $unit' and rerun. Keep this command: it brings $unit back,
also after a run that failed part way ('systemctl enable' cannot for every unit):
  ln -sfn '$target' '$link' && systemctl daemon-reload
Before you reboot, 'systemctl status display-manager' should name the one you want."
}

# Asked before the build, without installing: Debian's greetd enables itself as
# the display manager, so it is only installed once nothing else can fail.
available() {
  case "$1" in
    arch) pacman -Si greetd-tuigreet >/dev/null 2>&1 ;;
    ubuntu) apt-cache show tuigreet >/dev/null 2>&1 ;;
    *) fail "unknown distribution: $1" ;;
  esac || fail "this release does not package tuigreet (some Ubuntu and Debian releases
do not). Rerun without --with-greeter."
}

packages() {
  # They may have turned their old login off to get here.
  local back="If you turned another display manager off for this, bring it back with
the 'ln -sfn' command this installer printed when it refused, and check that
'systemctl status display-manager' names it before you reboot."
  case "$1" in
    arch)
      pacman -S --needed --noconfirm greetd greetd-tuigreet xorg-server xorg-xinit ||
        fail "could not install greetd-tuigreet; SLOPOS-I did not change the login setup.
$back"
      ;;
    ubuntu)
      apt-get install -y greetd tuigreet xinit xserver-xorg ||
        fail "could not install tuigreet (some Ubuntu and Debian releases do not package it);
SLOPOS-I did not change the login setup. Rerun without --with-greeter.
$back"
      ;;
    *) fail "unknown distribution: $1" ;;
  esac
}

# Keeps the config about to be replaced under the first free .before-slopos
# name. It is linked, not copied:
# the backup is the old file itself, so nothing is cut short and a write to it
# that is still under way ends up there too. ln never replaces a name.
keep() {
  local file="$1" copy="$1.before-slopos" n=0
  until [[ ! -e "$copy" ]] && ln "$file" "$copy" 2>/dev/null; do
    # -ef follows symbolic links, and a link to the file is no copy of it.
    [[ ! -L "$copy" && "$copy" -ef "$file" ]] && break
    [[ -e "$copy" ]] || fail "could not back up $file"
    n=$((n + 1))
    copy="$file.before-slopos.$n"
  done
  echo "The previous greeter configuration is in $copy
Any other settings you made there have to be copied over by hand."
}

configure() {
  local distro="$1" prefix="$2"
  local config="$SYSCONFDIR/greetd/config.toml" vt user tmp
  check "$prefix"

  # The terminal and account the distribution's greetd package sets up. They
  # are not carried over from an old config: that would mean reading TOML here.
  case "$distro" in
    arch) vt=1; user=greeter ;;
    ubuntu) vt=7; user=_greetd ;;
    *) fail "unknown distribution: $distro" ;;
  esac

  mkdir -p "$SYSCONFDIR/greetd"
  # One run at a time, from the backup to the rename.
  exec 9<"$SYSCONFDIR/greetd"
  flock 9
  # Written under a name of its own and renamed over the old file, so that an
  # interrupted run cannot leave greetd half a configuration.
  tmp="$(mktemp "$config.XXXXXX")"
  trap "rm -f '$tmp'" EXIT
  if [[ -e "$config" ]]; then
    cp -p "$config" "$tmp"
  else
    chmod 644 "$tmp"
  fi
  # tuigreet runs on a text console, so startx brings up the X server.
  cat >"$tmp" <<EOF
[terminal]
vt = $vt

[default_session]
command = "tuigreet --time --cmd 'startx $prefix/bin/start-slopos-i'"
user = "$user"
EOF
  # A rerun that would write the same bytes leaves the file itself alone.
  if ! cmp -s "$config" "$tmp"; then
    [[ ! -e "$config" ]] || keep "$config"
    mv -f "$tmp" "$config"
  fi
  systemctl enable greetd
}

case "${1:-}" in
  check) check "${2:-}" ;;
  available) available "${2:?distribution}" ;;
  packages) packages "${2:?distribution}" ;;
  configure) configure "${2:?distribution}" "${3:?prefix}" ;;
  *) fail "usage: setup-greeter.sh check|available|packages|configure" ;;
esac
