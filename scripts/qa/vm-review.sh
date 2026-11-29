#!/usr/bin/env bash
# vm-review.sh: start or stop the SLOPOS VM used for the hostile review.
#
#   scripts/qa/vm-review.sh start ISO [WORKDIR]   boot the live ISO and return
#   scripts/qa/vm-review.sh stop [WORKDIR]        power the VM off
#   scripts/qa/vm-review.sh status [WORKDIR]
#
# WORKDIR defaults to ./vm and receives qmp.sock, serial.log, disk.qcow2 and
# qemu.pid. The reviewer drives the VM with scripts/qa/vmctl.py against
# WORKDIR/qmp.sock (export VM_QMP=WORKDIR/qmp.sock). The VM has a blank 8 GB disk
# (so the review can install a package or save files), user-mode networking (the
# guest reaches the internet through the host, nothing reaches the guest), a USB
# tablet and keyboard, an HDA sound device with no host audio, and KVM when it is
# usable. Needs: qemu-system-x86_64, qemu-img.
set -euo pipefail

cmd="${1:-}"; shift || true
case "$cmd" in
  start)
    ISO="${1:?usage: vm-review.sh start ISO [WORKDIR]}"
    DIR="${2:-vm}"
    mkdir -p "$DIR"; DIR="$(cd "$DIR" && pwd)"
    [[ -f "$ISO" ]] || { echo "vm-review: no such ISO: $ISO" >&2; exit 2; }
    ACCEL=(-accel tcg,thread=multi)
    [[ -r /dev/kvm && -w /dev/kvm ]] && ACCEL=(-accel kvm)
    [[ -f "$DIR/disk.qcow2" ]] || qemu-img create -q -f qcow2 "$DIR/disk.qcow2" 8G
    rm -f "$DIR/qmp.sock"
    qemu-system-x86_64 -name slopos-review -m 4096 -smp 4 "${ACCEL[@]}" -cpu max \
      -vga std -usb -device usb-tablet -device usb-kbd \
      -audiodev none,id=snd0 -device intel-hda -device hda-duplex,audiodev=snd0 \
      -netdev user,id=net0 -device virtio-net-pci,netdev=net0 \
      -drive file="$DIR/disk.qcow2",if=virtio,format=qcow2 \
      -cdrom "$ISO" -boot d \
      -qmp "unix:$DIR/qmp.sock,server,nowait" \
      -serial "file:$DIR/serial.log" -display none \
      -pidfile "$DIR/qemu.pid" -daemonize
    for _ in $(seq 1 50); do [[ -S "$DIR/qmp.sock" ]] && break; sleep 0.2; done
    echo "vm-review: started (pid $(cat "$DIR/qemu.pid")); export VM_QMP=$DIR/qmp.sock"
    ;;
  stop)
    DIR="${1:-vm}"
    if [[ -f "$DIR/qemu.pid" ]] && kill -0 "$(cat "$DIR/qemu.pid")" 2>/dev/null; then
      kill "$(cat "$DIR/qemu.pid")"; echo "vm-review: stopped"
    else
      echo "vm-review: not running"
    fi
    ;;
  status)
    DIR="${1:-vm}"
    if [[ -f "$DIR/qemu.pid" ]] && kill -0 "$(cat "$DIR/qemu.pid")" 2>/dev/null; then
      echo "running (pid $(cat "$DIR/qemu.pid"))"
    else
      echo "not running"; exit 1
    fi
    ;;
  *)
    sed -n 2,14p "$0"; exit 2 ;;
esac
