#!/bin/bash
# Tests `whittle quiet` in a throwaway virtual machine, because a mistake in it could
# leave a real one frozen. The machine is made from this system's own packages, so this
# needs an Arch-based host with qemu, fakeroot, socat and kbd. Takes about two minutes.
set -euo pipefail
cd "$(dirname "$0")/../.."
lab=target/lab/quiet-vm
rm -rf "$lab"
mkdir -p "$lab"
cargo build --release --quiet

add=$lab/add
install -Dm755 tests/vm/quiet/inside.sh "$add/usr/lib/whittle-test"
install -Dm644 tests/vm/quiet/desktop.py "$add/usr/lib/desktop.py"
units=$add/etc/systemd/system
mkdir -p "$units/getty.target.wants" "$units/getty@tty1.service.d" "$add/root"
ln -s /usr/lib/systemd/system/getty@.service "$units/getty.target.wants/getty@tty1.service"
printf '[Service]\nExecStart=\nExecStart=-/usr/bin/agetty --autologin root --noclear %%I linux\n' \
    >"$units/getty@tty1.service.d/login.conf"
echo '[ "$(tty)" = /dev/tty1 ] && mkdir -p /run/count && exec python3 /usr/lib/desktop.py 2>/run/desktop.log' >"$add/root/.bash_profile"
tests/vm/image.sh "$lab/disk" 2G "$add"
truncate -s 1G "$lab/swap"
mkswap -q "$lab/swap"

accel=(-cpu max)
[ -w /dev/kvm ] && accel=(-enable-kvm -cpu host)

# Boot one machine on a throwaway view of the disk, and run one half of the tests.
machine() {
    local log=$lab/log-$1 monitor=$lab/monitor-$1 pid
    : >"$log"
    timeout 240 qemu-system-x86_64 "${accel[@]}" -m 1024 -smp 2 -no-reboot -nic none -display none -vga std \
        -kernel "/usr/lib/modules/$(uname -r)/vmlinuz" \
        -append "root=/dev/vda rw init=/usr/lib/systemd/systemd console=tty0 console=ttyS0 loglevel=4 panic=-1 systemd.show_status=0 systemd.mask=serial-getty@ttyS0.service tests=$1" \
        -drive "file=$lab/disk,format=raw,if=virtio,snapshot=on" \
        -drive "file=$lab/swap,format=raw,if=virtio,snapshot=on" \
        -serial "file:$log" -monitor "unix:$monitor,server,nowait" &
    pid=$!
    trap "kill $pid 2>/dev/null || true" EXIT
    (sleep 45; grep -q '=== before' "$log" || { echo "Did not start. See $log" >&2; kill $pid; }) &
    # Press the keys the machine asks for.
    tail -n +1 -f --pid=$pid "$log" | while IFS= read -r line; do
        line=${line%$'\r'}
        [[ $line == KEYS* ]] || continue
        for key in ${line#KEYS }; do
            echo "sendkey $key" | socat - "unix-connect:$monitor" >/dev/null; sleep 0.2
        done
    done
    grep -q '^=== all passed' "$log"
}
machine 1 & first=$!
machine 2 & second=$!
failed=0
wait $first || failed=1
wait $second || failed=1
for log in "$lab"/log-{1,2}; do
    tr -d '\r' <"$log" | sed -n '/=== before/,$p' | grep -v '^KEYS'
done
[ $failed = 0 ] || { echo "Failed. See $lab" >&2; exit 1; }
