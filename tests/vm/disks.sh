#!/bin/bash
# Does systemd/90-whittle-slow-disks.rules find the slow disks, and only those? Starts a
# throwaway virtual machine with a real udev, a hard disk, an SSD and a USB stick.
# Takes about half a minute. Needs an Arch-based host with qemu and fakeroot.
set -euo pipefail
cd "$(dirname "$0")/../.."
lab=$PWD/target/lab/disks-vm
rm -rf "${lab:?}"
add=$lab/add
kernel=$(uname -r)
mkdir -p "$add/usr/lib/modules"
cargo build --release --quiet
install -Dm755 tests/vm/disks/inside.sh "$add/usr/lib/whittle-test"
install -Dm644 -t "$add/etc/udev/rules.d" systemd/90-whittle-slow-disks.rules
cp -r "/usr/lib/modules/$kernel" "$add/usr/lib/modules/" 2>/dev/null || true # Some links lead nowhere.
tests/vm/image.sh "$lab/system" 3G "$add"
rm -r "$add"
trap 'rm -f "${lab:?}"/{system,swap,a,b,c}' EXIT
truncate -s 100M "$lab"/{swap,a,b,c}
mkswap -q "$lab/swap"
timeout 90 qemu-system-x86_64 -enable-kvm -cpu host -m 1024 -smp 2 -no-reboot -nic none -display none \
    -kernel "/usr/lib/modules/$kernel/vmlinuz" \
    -append "root=/dev/vda rw init=/usr/lib/systemd/systemd console=ttyS0 loglevel=4 panic=-1 systemd.show_status=0 systemd.mask=serial-getty@ttyS0.service systemd.mask=getty@tty1.service" \
    -drive "file=$lab/system,format=raw,if=virtio" -drive "file=$lab/swap,format=raw,if=virtio" \
    -device virtio-scsi-pci -device qemu-xhci \
    -drive "id=a,file=$lab/a,format=raw,if=none" -device scsi-hd,drive=a,rotation_rate=5400,product=turning \
    -drive "id=b,file=$lab/b,format=raw,if=none" -device scsi-hd,drive=b,rotation_rate=1,product=ssd \
    -drive "id=c,file=$lab/c,format=raw,if=none" -device usb-storage,drive=c,removable=on \
    -serial "file:$lab/log" || true
tr -d '\r' <"$lab/log" | grep -aE '^(===|  (ok|FAIL)|      )' || true
grep -aq '^=== passed' "$lab/log" || { echo "Failed. See $lab/log" >&2; exit 1; }
