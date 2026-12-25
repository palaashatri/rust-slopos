#!/usr/bin/env bash
# The greetd greeter for install.sh --with-greeter.
#
#   setup-greeter.sh check                      refuse beside another display manager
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
  local link="$SYSTEMD_ETC/display-manager.service" unit
  [[ -L "$link" ]] || return 0
  unit="$(basename "$(readlink "$link")")"
  [[ "$unit" == "greetd.service" ]] && return 0
  fail "$unit is this machine's display manager, so --with-greeter would break its login.
SLOPOS-I appears in its session list without a greeter: rerun without --with-greeter.
To switch anyway, run 'systemctl disable $unit' first."
}

packages() {
  case "$1" in
    arch)
      pacman -S --needed --noconfirm greetd greetd-tuigreet xorg-server xorg-xinit ||
        fail "could not install greetd-tuigreet; the login setup is unchanged."
      ;;
    ubuntu)
      apt-get install -y greetd tuigreet xinit xserver-xorg ||
        fail "could not install tuigreet (some Ubuntu and Debian releases do not package it);
the login setup is unchanged. Rerun without --with-greeter."
      ;;
    *) fail "unknown distribution: $1" ;;
  esac
}

# The value of `key` in the config the greetd package installed.
packaged_value() {
  local key="$1" file="$2"
  [[ -r "$file" ]] || return 0
  sed -n -E "s/^[[:space:]]*$key[[:space:]]*=[[:space:]]*\"?([A-Za-z0-9_-]+)\"?.*/\1/p" "$file" |
    head -n 1
}

configure() {
  local distro="$1" prefix="$2"
  local config="$SYSCONFDIR/greetd/config.toml" vt user
  check
  [[ "$prefix" =~ ^/[A-Za-z0-9._/+-]*$ ]] ||
    fail "the greeter cannot start a session from a prefix with spaces or quotes: $prefix"

  # The terminal and user must match the packaged service and account.
  vt="$(packaged_value vt "$config")"
  user="$(packaged_value user "$config")"
  case "$distro" in
    arch) vt="${vt:-1}"; user="${user:-greeter}" ;;
    ubuntu) vt="${vt:-7}"; user="${user:-_greetd}" ;;
    *) fail "unknown distribution: $distro" ;;
  esac

  mkdir -p "$SYSCONFDIR/greetd"
  if [[ -e "$config" && ! -e "$config.before-slopos" ]]; then
    cp -p "$config" "$config.before-slopos"
    echo "The previous greeter configuration is in $config.before-slopos"
  fi
  # tuigreet runs on a text console, so startx brings up the X server.
  # Written beside the old file and renamed over it, so that an interrupted
  # run cannot leave greetd half a configuration.
  [[ ! -e "$config" ]] || cp -p "$config" "$config.new"
  cat >"$config.new" <<EOF
[terminal]
vt = $vt

[default_session]
command = "tuigreet --time --cmd 'startx $prefix/bin/start-slopos-i'"
user = "$user"
EOF
  mv -f "$config.new" "$config"
  systemctl enable greetd
}

case "${1:-}" in
  check) check ;;
  packages) packages "${2:?distribution}" ;;
  configure) configure "${2:?distribution}" "${3:?prefix}" ;;
  *) fail "usage: setup-greeter.sh check|packages|configure" ;;
esac
