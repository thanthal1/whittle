#!/bin/bash
# Checks `whittle harden` with a real kernel, udev and restarts, in a throwaway virtual
# machine. It is started four times: to turn blocking on, with it on, with whittle=off, and
# at the stricter level. A sound card is plugged into USB each time. Takes about a minute.
# Needs an Arch-based host with qemu, fakeroot and socat.
set -euo pipefail
cd "$(dirname "$0")/../.."
lab=$PWD/target/lab/harden-vm
rm -rf "${lab:?}"
add=$lab/add
kernel=$(uname -r)
mkdir -p "$add/usr/lib/modules"
cargo build --release --quiet
install -Dm755 tests/vm/harden/inside.sh "$add/usr/lib/whittle-test"
cp -r "/usr/lib/modules/$kernel" "$add/usr/lib/modules/" 2>/dev/null || true # Some links lead nowhere.
tests/vm/image.sh "$lab/disk" 3G "$add"
rm -r "$add"
truncate -s 100M "$lab/swap"
mkswap -q "$lab/swap"
trap 'kill $(jobs -p) 2>/dev/null || true; rm -f "${lab:?}/disk" "${lab:?}/swap"' EXIT

failed=0
start() { # name, more for the kernel command line
    local log=$lab/log-$1 monitor=$lab/monitor
    : >"$log"
    timeout 90 qemu-system-x86_64 -enable-kvm -cpu host -m 1024 -smp 2 -no-reboot -nic none -display none \
        -kernel "/usr/lib/modules/$kernel/vmlinuz" \
        -append "root=/dev/vda rw init=/usr/lib/systemd/systemd console=ttyS0 loglevel=4 panic=-1 systemd.show_status=0 systemd.mask=serial-getty@ttyS0.service systemd.mask=getty@tty1.service printk.devkmsg=on start=$1 ${2:-}" \
        -drive "file=$lab/disk,format=raw,if=virtio" -drive "file=$lab/swap,format=raw,if=virtio" \
        -audiodev none,id=a -device qemu-xhci,id=usb \
        -serial "file:$log" -monitor "unix:$monitor,server,nowait" &
    local pid=$!
    # Plug it in when asked.
    tail -n +1 -f --pid=$pid "$log" | while IFS= read -r line; do
        [[ $line != PLUG* ]] || echo "device_add usb-audio,audiodev=a,bus=usb.0" | socat - "unix-connect:$monitor" >/dev/null
    done
    wait $pid || true
    tr -d '\r' <"$log" | grep -aE '^(===|  (ok|FAIL)|      )' || true
    grep -aq '^=== passed' "$log" || { echo "Failed. See $log" >&2; failed=1; }
}
start before
start on
start bypassed whittle=off
start all
exit $failed
