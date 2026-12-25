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
  local link="$SYSTEMD_ETC/display-manager.service" unit
  [[ -L "$link" ]] || return 0
  unit="$(basename "$(readlink "$link")")"
  [[ "$unit" == "greetd.service" ]] && return 0
  fail "$unit is this machine's display manager, so --with-greeter would break its login.
SLOPOS-I appears in its session list without a greeter: rerun without --with-greeter.
To switch anyway, run 'systemctl disable $unit' first."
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

# The value of `key` in the `[section]` of a config, as written there: a string
# keeps its quotes, so that it stays a string. Prints `?` for a value that is
# there in a form this cannot write back: a string over several lines, or a
# section written as dotted or inline keys.
packaged_value() {
  local section="$1" key="$2" file="$3"
  [[ -r "$file" ]] || return 0
  awk -v section="[$section]" -v key="$key" '
    name == "" && $0 ~ ("^[[:space:]]*[\"\047]?" substr(section, 2, length(section) - 2) "[\"\047]?[[:space:]]*[.=]") {
      print "?"
      exit
    }
    /^[[:space:]]*\[/ { name = $0; sub(/#.*/, "", name); gsub(/[[:space:]"\047]/, "", name); next }
    name == section && $0 ~ ("^[[:space:]]*[\"\047]?" key "[\"\047]?[[:space:]]*=") {
      sub(/^[^=]*=[[:space:]]*/, "")
      if ($0 ~ /^"""/ || $0 ~ /^\047\047\047/) print "?"
      else if (match($0, /^"([^"\\]|\\.)*"/) || match($0, /^\047[^\047]*\047/) || match($0, /^[0-9]+/))
        print substr($0, 1, RLENGTH)
      else print "?"
      exit
    }' "$file"
}

# Copies `file` to the first free .before-slopos name, unless one of them
# already holds these bytes. A copy cut short never takes such a name.
keep() {
  local file="$1" copy="$1.before-slopos" n=0 tmp
  tmp="$(mktemp "$file.XXXXXX")"
  cp -p "$file" "$tmp" || { rm -f "$tmp"; fail "could not back up $file"; }
  # ln, unlike mv, never replaces a name another run has just taken.
  until [[ ! -e "$copy" ]] && ln "$tmp" "$copy" 2>/dev/null; do
    if cmp -s "$tmp" "$copy"; then
      rm -f "$tmp"
      return 0
    fi
    [[ -e "$copy" ]] || { rm -f "$tmp"; fail "could not back up $file"; }
    n=$((n + 1))
    copy="$file.before-slopos.$n"
  done
  rm -f "$tmp"
  echo "The previous greeter configuration is in $copy"
}

configure() {
  local distro="$1" prefix="$2"
  local config="$SYSCONFDIR/greetd/config.toml" vt user tmp
  check "$prefix"

  # The terminal and user must match the packaged service and account.
  vt="$(packaged_value terminal vt "$config")"
  user="$(packaged_value default_session user "$config")"
  [[ "$vt" != "?" && "$user" != "?" ]] ||
    fail "cannot read the terminal or user in $config, so it is left as it is.
Write them as plain 'vt = 7' and 'user = \"name\"' under [terminal] and [default_session]."
  case "$distro" in
    arch) vt="${vt:-1}"; user="${user:-\"greeter\"}" ;;
    ubuntu) vt="${vt:-7}"; user="${user:-\"_greetd\"}" ;;
    *) fail "unknown distribution: $distro" ;;
  esac

  mkdir -p "$SYSCONFDIR/greetd"
  # Written under a name of its own and renamed over the old file, so that an
  # interrupted or concurrent run cannot leave greetd half a configuration.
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
user = $user
EOF
  if [[ -e "$config" ]] && ! cmp -s "$config" "$tmp"; then
    keep "$config"
  fi
  mv -f "$tmp" "$config"
  systemctl enable greetd
}

case "${1:-}" in
  check) check "${2:-}" ;;
  available) available "${2:?distribution}" ;;
  packages) packages "${2:?distribution}" ;;
  configure) configure "${2:?distribution}" "${3:?prefix}" ;;
  *) fail "usage: setup-greeter.sh check|available|packages|configure" ;;
esac
