#!/bin/bash
# Can whittle's benchmark detect a change that is known to matter? Boots two throwaway
# virtual machines with 640 MiB of memory each. Much less, and zram has no room to work. One compares swap on a slow disk with
# swap in compressed memory (zram). The other compares the disk with itself, which
# should show nothing. The host's own swap is never touched. Takes about two minutes.
#
# Needs qemu, cpio, zstd and a readable kernel in /usr/lib/modules.
# Usage: tests/vm/zram.sh [rounds]
set -euo pipefail

rounds=${1:-4}
cd "$(dirname "$0")/../.."
release=$(uname -r)
modules=/usr/lib/modules/$release
# Everything the machine runs, copied from here. Some busybox builds lack mkswap or
# mount, so use the ordinary tools.
tools=(target/release/whittle)
for name in sh mount insmod mkswap swapon swapoff cat grep sleep; do
    tools+=("$(command -v $name)")
done
# Not /tmp, which is often in memory and would make the "slow disk" fast.
lab=target/lab/zram-vm
rm -rf "$lab"
mkdir -p "$lab"/root/{bin,proc,sys,dev,tmp,modules}

cargo build --release --quiet
# -L because some, such as sh and insmod, are links to a program of another name.
for tool in "${tools[@]}"; do cp -L "$tool" "$lab/root/bin/$(basename "$tool")"; done
# Their shared libraries, at the paths they expect.
ldd "${tools[@]}" | grep -o '/[^ ]*\.so[^ ]*' | sort -u |
    while read -r lib; do install -D "$lib" "$lab/root$lib"; done

# zram and what it needs, dependencies first.
line=$(grep '/zram\.ko' "$modules/modules.dep")
order=0
for module in $(echo "${line#*:}" | tr ' ' '\n' | tac) "${line%%:*}"; do
    order=$((order + 1))
    out=$lab/root/modules/$order.ko
    case $module in
        *.zst) zstd -dqo "$out" "$modules/$module" ;;
        *.xz) xz -dc "$modules/$module" >"$out" ;;
        *.gz) gzip -dc "$modules/$module" >"$out" ;;
        *) cp "$modules/$module" "$out" ;;
    esac
done

cat >"$lab/root/init" <<EOF
#!/bin/sh
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev 2>/dev/null
for m in /modules/*.ko; do insmod \$m || echo "could not load \$m"; done
echo 512M >/sys/block/zram0/disksize
# Some kernels kill a program rather than let it thrash, and thrashing is the point here.
echo "min_ttl_ms was \$(cat /sys/kernel/mm/lru_gen/min_ttl_ms)"
echo 0 >/sys/kernel/mm/lru_gen/min_ttl_ms
mkswap /dev/zram0 >/dev/null
disk='swapoff /dev/zram0 2>/dev/null; grep -q vda /proc/swaps || swapon /dev/vda'
zram='swapoff /dev/vda 2>/dev/null; grep -q zram0 /proc/swaps || swapon /dev/zram0'
if grep -q against=zram /proc/cmdline; then
    echo "=== A: slow disk, B: zram"
    b=\$zram
else
    echo "=== A and B: slow disk"
    b=\$disk
fi
whittle --state /tmp bench ab --rounds $rounds --fill-ram --a "\$disk" --b "\$b" memory 2>&1
echo "=== end"
swapoff /dev/vda /dev/zram0 2>/dev/null
echo o >/proc/sysrq-trigger
sleep 60
EOF
chmod +x "$lab/root/init"
(cd "$lab/root" && find . | cpio --quiet -o -H newc) >"$lab/initramfs"

accel=(-cpu max)
[ -w /dev/kvm ] && accel=(-enable-kvm -cpu host)
boot() {
    local swap=$lab/swap-$1
    truncate -s 1G "$swap"
    mkswap -q "$swap"
    # About what cheap eMMC storage manages.
    exec timeout 270 qemu-system-x86_64 "${accel[@]}" -m 640 -smp 2 -nographic -no-reboot -nic none \
        -kernel "$modules/vmlinuz" -initrd "$lab/initramfs" \
        -append "console=ttyS0 loglevel=5 panic=-1 zswap.enabled=0 against=$1" \
        -drive "file=$swap,format=raw,if=virtio,cache=none,throttling.iops-total=1500,throttling.bps-total=100000000" \
        </dev/null >"$lab/log-$1" 2>&1
}
# Two starved machines would only measure the host's own shortage.
[ "$(awk '/MemAvailable/ {print $2}' /proc/meminfo)" -gt 2000000 ] || { echo "Needs 2 GB of free memory" >&2; exit 1; }
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
boot zram &
boot itself &
wait
for log in "$lab"/log-{zram,itself}; do
    sed -n '/=== A/,/=== end/p' "$log" | grep -a -v -e ' round ' -e '=== end' -e '^\[ *[0-9]' || true
    grep -q '=== end' "$log" || { echo "This machine stopped early. See $log" >&2; failed=1; }
done
exit "${failed:-0}"
