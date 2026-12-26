#!/usr/bin/env bash
# SLOPOS-I X11 layered installer
# Installs the SLOPOS X11 desktop onto a supported Arch/Ubuntu-family system.
set -euo pipefail

CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/slopos-i/cargo-target}"
export CARGO_TARGET_DIR

PREFIX="${PREFIX:-/usr/local}"
SYSCONFDIR="${SYSCONFDIR:-/etc}"
XSESSION_DIR="${XSESSION_DIR:-/usr/share/xsessions}"
NO_DEPS=0
NO_BUILD=0
WITH_GREETER=0
DISTRO="auto"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --prefix) PREFIX="$2"; shift 2 ;;
    --sysconfdir) SYSCONFDIR="$2"; shift 2 ;;
    --no-deps) NO_DEPS=1; shift ;;
    --no-build) NO_BUILD=1; shift ;;
    --with-greeter) WITH_GREETER=1; shift ;;
    --distro) DISTRO="$2"; shift 2 ;;
    -h|--help)
      cat <<EOF
Usage: sudo ./install.sh [--prefix /usr/local] [--sysconfdir /etc] [--no-deps] [--no-build]
                         [--with-greeter] [--distro auto|arch|ubuntu]

Installs the X11-only SLOPOS-I desktop.
--with-greeter also sets up greetd with tuigreet, keeping any old greetd
configuration as config.toml.before-slopos. It refuses on a machine that
already has another display manager.
The XSESSION_DIR environment variable overrides the display-manager session
directory (default: /usr/share/xsessions).
EOF
      exit 0
      ;;
    *) echo "Unknown option: $1" >&2; exit 2 ;;
  esac
done

if [[ "$DISTRO" == "auto" ]]; then
  if [[ ! -f /etc/os-release ]]; then
    echo "ERROR: /etc/os-release is unavailable; pass --distro arch|ubuntu" >&2
    exit 1
  fi
  # shellcheck source=/dev/null
  source /etc/os-release
  if [[ "${ID:-}" == "arch" || "${ID_LIKE:-}" =~ arch ]]; then
    DISTRO="arch"
  elif [[ "${ID:-}" == "ubuntu" || "${ID:-}" == "debian" || "${ID_LIKE:-}" =~ debian ]]; then
    DISTRO="ubuntu"
  else
    echo "ERROR: Unsupported distribution '${ID:-unknown}'. Pass --distro arch|ubuntu only when compatible." >&2
    exit 1
  fi
fi

if [[ "$DISTRO" != "arch" && "$DISTRO" != "ubuntu" ]]; then
  echo "ERROR: --distro must be arch or ubuntu" >&2
  exit 2
fi

for install_path_name in PREFIX XSESSION_DIR SYSCONFDIR; do
  install_path_value="${!install_path_name}"
  case "$install_path_value" in
    /*) ;;
    *)
      echo "ERROR: $install_path_name must be an absolute path: $install_path_value" >&2
      exit 2
      ;;
  esac
done

# Refuse before anything is installed or changed.
if [[ $WITH_GREETER -eq 1 ]]; then
  # The tests write to a throwaway directory; an install has to write where
  # greetd and systemd read.
  if [[ "${SLOPOS_GREETER_TEST:-0}" != 1 ]]; then
    unset SYSTEMD_ETC
    if [[ "$SYSCONFDIR" != /etc ]]; then
      echo "ERROR: greetd reads only /etc/greetd, so --with-greeter cannot write under $SYSCONFDIR" >&2
      exit 2
    fi
  fi
  SYSCONFDIR="$SYSCONFDIR" bash scripts/setup-greeter.sh check "$PREFIX"
fi

mkdir -p "$CARGO_TARGET_DIR"

echo "=== SLOPOS-I X11 Installer ==="
echo "Distribution family: $DISTRO"
echo "Prefix: $PREFIX"

if [[ $NO_DEPS -eq 0 ]]; then
  echo "Installing X11 runtime/build dependencies..."
  if [[ "$DISTRO" == "arch" ]]; then
    mapfile -t runtime_deps < <(grep -Ev '^\s*(#|$)' packaging/deps/arch.txt)
    pacman -S --needed --noconfirm "${runtime_deps[@]}"
    if [[ $NO_BUILD -eq 0 ]]; then
      mapfile -t build_deps < <(grep -Ev '^\s*(#|$)' packaging/deps/arch-build.txt)
      pacman -S --needed --noconfirm "${build_deps[@]}"
    fi
  else
    apt-get update
    mapfile -t runtime_deps < <(grep -Ev '^\s*(#|$)' packaging/deps/ubuntu.txt)
    apt-get install -y "${runtime_deps[@]}"
    if [[ $NO_BUILD -eq 0 ]]; then
      mapfile -t build_deps < <(grep -Ev '^\s*(#|$)' packaging/deps/ubuntu-build.txt)
      apt-get install -y "${build_deps[@]}"
    fi
  fi
fi

# Here, not after the build: a release without tuigreet should fail early.
if [[ $WITH_GREETER -eq 1 ]]; then
  bash scripts/setup-greeter.sh available "$DISTRO"
fi

if [[ $NO_BUILD -eq 0 ]]; then
  if ! command -v cargo >/dev/null 2>&1; then
    echo "ERROR: cargo is required. Install Rust before running this installer." >&2
    exit 1
  fi
  cargo build --release --workspace --locked
fi

mapfile -t BINARIES < <(grep -v '^#' packaging/binaries.txt)
for name in "${BINARIES[@]}"; do
  src="$CARGO_TARGET_DIR/release/$name"
  if [[ ! -x "$src" ]]; then
    echo "ERROR: missing built binary: $src" >&2
    exit 1
  fi
  install -Dm755 "$src" "$PREFIX/bin/$name"
done
install -Dm755 scripts/start-slopos-i "$PREFIX/bin/start-slopos-i"
# The lock checks passwords through PAM service slopos-lock; without this file
# slopos-lock refuses to cover the screen.
if [[ "$DISTRO" == "arch" ]]; then
  install -Dm644 packaging/pam/slopos-lock.arch "$SYSCONFDIR/pam.d/slopos-lock"
else
  install -Dm644 packaging/pam/slopos-lock.debian "$SYSCONFDIR/pam.d/slopos-lock"
fi
install -Dm755 scripts/start-slopos-browser "$PREFIX/bin/start-slopos-browser"
install -Dm755 scripts/install-browser-theme.sh "$PREFIX/bin/install-browser-theme.sh"
install -Dm755 scripts/slopos-appearance "$PREFIX/bin/slopos-appearance"
install -Dm755 scripts/slopos-recovery.sh "$PREFIX/bin/slopos-recovery"
# The FileChooser backend: routing config, D-Bus activation and the portal descriptor.
install -Dm644 packaging/slopos-portals.conf "$PREFIX/share/xdg-desktop-portal/slopos-portals.conf"
# The D-Bus service starts the portal binary from this prefix, so its Exec line
# is written for the prefix. Package installs keep the packaged /usr/bin path.
service_tmp="$(mktemp)"
sed "s|^Exec=.*|Exec=$PREFIX/bin/slopos-portal|" packaging/org.freedesktop.impl.portal.desktop.slopos.service > "$service_tmp"
install -Dm644 "$service_tmp" "$PREFIX/share/dbus-1/services/org.freedesktop.impl.portal.desktop.slopos.service"
rm -f "$service_tmp"
# xdg-desktop-portal loads .portal descriptors from its data directory (usually /usr/share), not from PREFIX.
install -Dm644 packaging/slopos.portal "/usr/share/xdg-desktop-portal/portals/slopos.portal"
for entry in slopos-browser slopos-calculator slopos-image-viewer slopos-files slopos-media slopos-control-panels slopos-software slopos-system-monitor slopos-volume-mixer slopos-text-editor slopos-screenshot slopos-system-information slopos-archive-utility slopos-fonts slopos-disks slopos-help; do
  install -Dm644 "packaging/$entry.desktop" "$PREFIX/share/applications/$entry.desktop"
done

bash scripts/install-session-files.sh --prefix "$PREFIX" --session-dir "$XSESSION_DIR"

install -Dm644 assets/config/openbox/rc.xml "$PREFIX/share/slopos-i/openbox/rc.xml"
install -Dm644 assets/config/openbox/rc-classic.xml "$PREFIX/share/slopos-i/openbox/rc-classic.xml"
install -Dm644 assets/config/openbox/rc-graphite.xml "$PREFIX/share/slopos-i/openbox/rc-graphite.xml"
install -Dm644 assets/config/openbox/rc-oled.xml "$PREFIX/share/slopos-i/openbox/rc-oled.xml"
install -Dm644 assets/config/openbox/menu.xml "$PREFIX/share/slopos-i/openbox/menu.xml"

# Ship the complete Openbox theme trees. The Platinum parity theme includes
# original XBM title-button glyphs in addition to the theme definition.
test -f themes/slopos-openbox/openbox-3/themerc
for openbox_theme in \
  slopos-openbox \
  slopos-openbox-classic \
  slopos-openbox-graphite \
  slopos-openbox-oled; do
  mkdir -p "$PREFIX/share/themes/$openbox_theme/openbox-3"
  cp -a "themes/$openbox_theme/openbox-3/." "$PREFIX/share/themes/$openbox_theme/openbox-3/"
done

install -Dm644 assets/config/gtk-3.0/gtk.css \
  "$PREFIX/share/themes/slopos-gtk/gtk-3.0/gtk.css"
install -Dm644 assets/config/gtk-3.0/gtk-classic.css \
  "$PREFIX/share/themes/slopos-gtk-classic/gtk-3.0/gtk.css"
install -Dm644 assets/config/gtk-3.0/gtk-graphite.css \
  "$PREFIX/share/themes/slopos-gtk-graphite/gtk-3.0/gtk.css"
install -Dm644 assets/config/gtk-3.0/gtk-oled.css \
  "$PREFIX/share/themes/slopos-gtk-oled/gtk-3.0/gtk.css"

install -Dm644 themes/platinum/gtk-2.0/gtkrc \
  "$PREFIX/share/themes/slopos-gtk/gtk-2.0/gtkrc"
install -Dm644 themes/high-contrast/gtk-2.0/gtkrc \
  "$PREFIX/share/themes/slopos-gtk-classic/gtk-2.0/gtkrc"
install -Dm644 themes/graphite/gtk-2.0/gtkrc \
  "$PREFIX/share/themes/slopos-gtk-graphite/gtk-2.0/gtkrc"
install -Dm644 themes/oled-graphite/gtk-2.0/gtkrc \
  "$PREFIX/share/themes/slopos-gtk-oled/gtk-2.0/gtkrc"

if [[ -f assets/config/gtk-3.0/settings.ini ]]; then
  install -Dm644 assets/config/gtk-3.0/settings.ini \
    "$PREFIX/share/slopos-i/gtk-3.0/settings.ini"
fi
install -Dm644 assets/config/mimeapps.list "$PREFIX/share/slopos-i/mimeapps.list"

# Install SLOPOS desktop backgrounds.
mkdir -p "$PREFIX/share/slopos-i/wallpapers"
if [[ -d assets/wallpapers ]]; then
  cp -a assets/wallpapers/* "$PREFIX/share/slopos-i/wallpapers/"
fi

# Install theme preview thumbnails
mkdir -p "$PREFIX/share/slopos-i/themes"
if [[ -d assets/themes ]]; then
  cp -a assets/themes/* "$PREFIX/share/slopos-i/themes/"
fi

# Recovery defaults are intentionally a tiny user-config reset payload rather
# than a copy of the whole system share tree. Reset always returns to Platinum.
mkdir -p "$PREFIX/share/slopos-i/recovery"
printf '%s\n' platinum >"$PREFIX/share/slopos-i/recovery/appearance"
install -Dm644 assets/config/openbox/rc.xml \
  "$PREFIX/share/slopos-i/recovery/openbox/rc.xml"
install -Dm644 assets/config/openbox/menu.xml \
  "$PREFIX/share/slopos-i/recovery/openbox/menu.xml"

rm -rf "$PREFIX/share/slopos-i/themes/platinum" "$PREFIX/share/slopos-i/themes/graphite"
mkdir -p "$PREFIX/share/slopos-i/themes"
cp -a themes/platinum "$PREFIX/share/slopos-i/themes/platinum"
cp -a themes/graphite "$PREFIX/share/slopos-i/themes/graphite"

# Install the original SLOPOS freedesktop icon theme at the standard location
# so upstream GTK applications such as PCManFM resolve SLOPOS folders, files,
# devices and actions instead of falling straight through to Adwaita.
rm -rf "$PREFIX/share/icons/SLOPOS-Platinum"
mkdir -p "$PREFIX/share/icons"
cp -a themes/platinum/icon-theme "$PREFIX/share/icons/SLOPOS-Platinum"
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$PREFIX/share/icons/SLOPOS-Platinum" >/dev/null 2>&1 || true
fi

mkdir -p "$PREFIX/share/slopos-i/browser"
cp -a packaging/browser/chromium "$PREFIX/share/slopos-i/browser/chromium"
cp -a packaging/browser/firefox "$PREFIX/share/slopos-i/browser/firefox"
install -Dm644 assets/slopos-logo.png "$PREFIX/share/slopos-i/slopos-logo.png"
install -Dm644 assets/icons/notification.png "$PREFIX/share/slopos-i/icons/notification.png"

# Last: installing greetd can already make it the display manager.
if [[ $WITH_GREETER -eq 1 ]]; then
  bash scripts/setup-greeter.sh packages "$DISTRO"
  SYSCONFDIR="$SYSCONFDIR" bash scripts/setup-greeter.sh configure "$DISTRO" "$PREFIX"
fi

cat <<EOF

=== SLOPOS-I installation complete ===
Binaries:
  $PREFIX/bin/slopos-session
  $PREFIX/bin/slopos-shell
  $PREFIX/bin/slopos-calculator
  $PREFIX/bin/slopos-image-viewer
  $PREFIX/bin/slopos-files
  $PREFIX/bin/slopos-media
  $PREFIX/bin/slopos-control-panels
  $PREFIX/bin/slopos-software
  $PREFIX/bin/slopos-system-monitor
  $PREFIX/bin/slopos-system-information
  $PREFIX/bin/slopos-archive-utility
  $PREFIX/bin/slopos-fonts
  $PREFIX/bin/slopos-disks
  $PREFIX/bin/slopos-help
  $PREFIX/bin/slopos-volume-mixer
  $PREFIX/bin/slopos-text-editor
  $PREFIX/bin/slopos-screenshot
  $PREFIX/bin/slopos-lock
  $PREFIX/bin/start-slopos-i
  $SYSCONFDIR/pam.d/slopos-lock
  $PREFIX/bin/slopos-appearance
  $PREFIX/bin/slopos-recovery

X11 session:
  $XSESSION_DIR/slopos-i.desktop

Appearance:
  slopos-appearance platinum
  slopos-appearance graphite

Recovery:
  slopos-recovery

This release is X11-only. Select “SLOPOS-I” from your display manager's X11 session list,
or start it from an existing X server with: start-slopos-i
EOF
