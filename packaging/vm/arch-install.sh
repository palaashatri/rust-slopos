#!/usr/bin/env bash
# Unattended Arch Linux installer for the SLOPOS-I X11 verification VM.
#
# This is intentionally a QA image builder, not an end-user OS installer. It
# creates a small UEFI VM that auto-logs in on tty1 and starts Xorg + SLOPOS so
# boot/session evidence can be collected reproducibly.
set -euo pipefail

DISK="${DISK:-/dev/sda}"
HOSTNAME="${HOSTNAME:-slopos-i-vm}"
USERNAME="${USERNAME:-retro}"
PASSWORD="${PASSWORD:-retro}"
REPO_URL="${REPO_URL:-https://github.com/palaashatri/rust-slopos.git}"
REPO_COMMIT="${REPO_COMMIT:-}"
HOST_HTTP="${HOST_HTTP:-http://10.0.2.2:8000}"
GUEST_TARGET_DIR="${CARGO_TARGET_DIR:-/home/$USERNAME/.cache/slopos-i/cargo-target}"
PREBUILT_DIR="${PREBUILT_DIR:-}"
QA_PUBLIC_KEY_FILE="${QA_PUBLIC_KEY_FILE:-}"

case "$GUEST_TARGET_DIR" in
  /*) ;;
  *) echo "CARGO_TARGET_DIR must be absolute: $GUEST_TARGET_DIR" >&2; exit 2 ;;
esac

if [[ $EUID -ne 0 ]]; then
  echo "Run this script as root from the Arch ISO." >&2
  exit 1
fi
if [[ ! -b "$DISK" ]]; then
  echo "Target disk does not exist: $DISK" >&2
  exit 1
fi
if [[ ! "$REPO_URL" =~ ^https:// ]]; then
  echo "REPO_URL must use HTTPS: $REPO_URL" >&2
  exit 2
fi
if [[ ! "$REPO_COMMIT" =~ ^[0-9a-fA-F]{40}$ ]]; then
  echo "REPO_COMMIT must be a full 40-character commit SHA" >&2
  exit 2
fi

USE_PREBUILT=0
if [[ -n "$PREBUILT_DIR" ]]; then
  case "$PREBUILT_DIR" in
    /*) ;;
    *) echo "PREBUILT_DIR must be absolute: $PREBUILT_DIR" >&2; exit 2 ;;
  esac
  test -d "$PREBUILT_DIR" || {
    echo "PREBUILT_DIR does not exist: $PREBUILT_DIR" >&2
    exit 2
  }
  test -s "$PREBUILT_DIR/source-commit" || {
    echo "PREBUILT_DIR is missing source-commit" >&2
    exit 2
  }
  PREBUILT_COMMIT="$(tr -d '\r\n' < "$PREBUILT_DIR/source-commit")"
  [[ "$PREBUILT_COMMIT" =~ ^[0-9a-fA-F]{40}$ ]] || {
    echo "PREBUILT_DIR/source-commit is not a full commit SHA" >&2
    exit 2
  }
  [[ "${PREBUILT_COMMIT,,}" == "${REPO_COMMIT,,}" ]] || {
    echo "Prebuilt commit $PREBUILT_COMMIT does not match requested $REPO_COMMIT" >&2
    exit 2
  }
  test -s "$PREBUILT_DIR/binaries.txt" || {
    echo "PREBUILT_DIR is missing binaries.txt" >&2
    exit 2
  }
  # The installer installs every name in packaging/binaries.txt, so the prebuilt set must be the same list.
  mapfile -t PREBUILT_BINARIES < <(grep -v '^#' "$PREBUILT_DIR/binaries.txt")
  for binary in "${PREBUILT_BINARIES[@]}"; do
    test -x "$PREBUILT_DIR/$binary" || {
      echo "PREBUILT_DIR is missing executable $binary" >&2
      exit 2
    }
  done
  USE_PREBUILT=1
fi

if [[ -n "$QA_PUBLIC_KEY_FILE" ]]; then
  case "$QA_PUBLIC_KEY_FILE" in
    /*) ;;
    *) echo "QA_PUBLIC_KEY_FILE must be absolute: $QA_PUBLIC_KEY_FILE" >&2; exit 2 ;;
  esac
  test -s "$QA_PUBLIC_KEY_FILE" || {
    echo "QA public key is missing: $QA_PUBLIC_KEY_FILE" >&2
    exit 2
  }
  grep -Eq '^(ssh-ed25519|ecdsa-sha2-[^ ]+|ssh-rsa) [A-Za-z0-9+/=]+' "$QA_PUBLIC_KEY_FILE" || {
    echo "QA public key has an unsupported format: $QA_PUBLIC_KEY_FILE" >&2
    exit 2
  }
fi

partition_path() {
  local number="$1"
  if [[ "$DISK" =~ [0-9]$ ]]; then
    printf '%sp%s\n' "$DISK" "$number"
  else
    printf '%s%s\n' "$DISK" "$number"
  fi
}

ESP_PART="$(partition_path 1)"
ROOT_PART="$(partition_path 2)"
cleanup_mounts() { set +e; umount -R /mnt >/dev/null 2>&1 || true; }
trap cleanup_mounts EXIT

echo "=== enable clock and current keyring ==="
timedatectl set-ntp true || true
pacman -Sy --noconfirm archlinux-keyring

echo "=== partition $DISK: 512 MiB ESP + root ==="
sgdisk --zap-all "$DISK"
sgdisk -n 1:0:+512M -t 1:ef00 -c 1:EFI "$DISK"
sgdisk -n 2:0:0 -t 2:8300 -c 2:ROOT "$DISK"
partprobe "$DISK"
sleep 2
mkfs.fat -F32 "$ESP_PART"
mkfs.ext4 -F "$ROOT_PART"
mount "$ROOT_PART" /mnt
mkdir -p /mnt/boot
mount "$ESP_PART" /mnt/boot

echo "=== install base system, X11 and representative desktop applications ==="
build_packages=()
if [[ "$USE_PREBUILT" -eq 0 ]]; then
  build_packages=(base-devel rust pkgconf)
fi
pacstrap -K /mnt \
  base linux linux-firmware networkmanager sudo git curl "${build_packages[@]}" \
  xorg-server xorg-xinit xorg-xrandr xorg-xsetroot xorg-xdpyinfo openbox \
  gtk3 libx11 libxrandr openssl dbus librsvg \
  ttf-dejavu ttf-liberation inter-font ttf-atkinson-hyperlegible ttf-jetbrains-mono \
  xfce4-terminal mousepad zathura supertux \
  xfce4-power-manager \
  xdotool wmctrl scrot imagemagick \
  pipewire pipewire-pulse wireplumber upower bluez \
  gstreamer gst-plugins-base gst-plugins-good polkit udisks2 \
  openssh grub efibootmgr

genfstab -U /mnt >>/mnt/etc/fstab

echo "=== configure installed system ==="
arch-chroot /mnt /bin/bash -euo pipefail <<CHROOT
ln -sf /usr/share/zoneinfo/UTC /etc/localtime
hwclock --systohc
echo 'en_US.UTF-8 UTF-8' >/etc/locale.gen
locale-gen
echo 'LANG=en_US.UTF-8' >/etc/locale.conf
echo '$HOSTNAME' >/etc/hostname
cat >/etc/hosts <<EOF
127.0.0.1 localhost
::1 localhost
127.0.1.1 $HOSTNAME.localdomain $HOSTNAME
EOF

echo 'root:$PASSWORD' | chpasswd
useradd -m -G wheel,video,input -s /bin/bash '$USERNAME'
echo '$USERNAME:$PASSWORD' | chpasswd
install -Dm440 /dev/stdin /etc/sudoers.d/10-wheel <<'EOF'
%wheel ALL=(ALL:ALL) NOPASSWD: ALL
EOF

systemctl enable NetworkManager
systemctl enable sshd
systemctl enable bluetooth || true

grub-install --target=x86_64-efi --efi-directory=/boot --bootloader-id=SLOPOS-QA --removable
sed -i 's/^GRUB_TIMEOUT=.*/GRUB_TIMEOUT=1/' /etc/default/grub
grub-mkconfig -o /boot/grub/grub.cfg

mkdir -p /etc/systemd/system/getty@tty1.service.d
cat >/etc/systemd/system/getty@tty1.service.d/autologin.conf <<EOF
[Service]
ExecStart=
ExecStart=-/sbin/agetty --noclear --autologin $USERNAME %I \$TERM
EOF
CHROOT

USER_UID="$(arch-chroot /mnt id -u "$USERNAME")"
USER_GID="$(arch-chroot /mnt id -g "$USERNAME")"

key_source=""
if [[ -n "$QA_PUBLIC_KEY_FILE" ]]; then
  key_source="$QA_PUBLIC_KEY_FILE"
elif curl -fsS "$HOST_HTTP/qa_key.pub" -o /tmp/slopos-qa-key 2>/dev/null; then
  if grep -Eq '^(ssh-ed25519|ecdsa-sha2-[^ ]+|ssh-rsa) [A-Za-z0-9+/=]+' /tmp/slopos-qa-key; then
    key_source=/tmp/slopos-qa-key
  else
    echo "WARNING: host-provided QA key has an unsupported format; SSH key provisioning skipped" >&2
  fi
fi
if [[ -n "$key_source" ]]; then
  install -d -m700 "/mnt/home/$USERNAME/.ssh"
  install -m600 "$key_source" "/mnt/home/$USERNAME/.ssh/authorized_keys"
  chown -R "$USER_UID:$USER_GID" "/mnt/home/$USERNAME/.ssh"
fi

if [[ "$USE_PREBUILT" -eq 1 ]]; then
  echo "=== stage exact-commit prebuilt release binaries ==="
  install -d "/mnt$GUEST_TARGET_DIR/release"
  for binary in "${PREBUILT_BINARIES[@]}"; do
    install -m755 "$PREBUILT_DIR/$binary" "/mnt$GUEST_TARGET_DIR/release/$binary"
  done
  chown -R "$USER_UID:$USER_GID" "/mnt$GUEST_TARGET_DIR"
fi

echo "=== clone, pin, verify and install current X11 product ==="
arch-chroot /mnt /bin/bash -euo pipefail <<CHROOT
runuser -u '$USERNAME' -- bash -lc '
  set -euo pipefail
  rm -rf ~/slopos-i
  git init ~/slopos-i
  git -C ~/slopos-i remote add origin "$REPO_URL"
  git -C ~/slopos-i fetch --depth 1 origin "$REPO_COMMIT"
  git -C ~/slopos-i checkout --detach "$REPO_COMMIT"
  test "\$(git -C ~/slopos-i rev-parse HEAD)" = "$REPO_COMMIT"
  cd ~/slopos-i
  export CARGO_TARGET_DIR="$GUEST_TARGET_DIR"
  mkdir -p "\$CARGO_TARGET_DIR"
  if [[ "$USE_PREBUILT" == "1" ]]; then
    for binary in \$(grep -v '^#' packaging/binaries.txt); do
      test -x "\$CARGO_TARGET_DIR/release/\$binary"
    done
  else
    cargo build --release --workspace --locked
    cargo test --release --workspace --locked
  fi
'
cd "/home/$USERNAME/slopos-i"
CARGO_TARGET_DIR="$GUEST_TARGET_DIR" ./install.sh --no-deps --no-build --distro arch

cat >"/home/$USERNAME/.xinitrc" <<'EOF'
#!/bin/sh
exec /usr/local/bin/start-slopos-i
EOF
chmod +x "/home/$USERNAME/.xinitrc"
cat >"/home/$USERNAME/.bash_profile" <<'EOF'
if [ -z "\${DISPLAY:-}" ] && [ "\$(tty 2>/dev/null)" = /dev/tty1 ]; then
  exec startx -- :0 vt1 -nolisten tcp
fi
EOF
chown '$USERNAME:$USERNAME' "/home/$USERNAME/.xinitrc" "/home/$USERNAME/.bash_profile"
CHROOT

if [[ "$USE_PREBUILT" -eq 1 ]]; then
  echo "SLOPOS_PREBUILT_INSTALL_STATUS_0=$REPO_COMMIT"
fi

echo "=== installation complete ==="
echo "Pinned source commit: $REPO_COMMIT"
echo "The VM will boot to tty1, start Xorg, Openbox and the SLOPOS shell automatically."
echo "QA login: $USERNAME / $PASSWORD"
umount -R /mnt
systemctl reboot
