#!/bin/bash
# Checks the benchmark, and the advice in src/tune.rs, against each other. Boots small
# throwaway virtual machines side by side, each comparing two ways to swap while the
# memory job fills all memory:
#
#   zram          a slow disk, then zram     known to matter, so it must show
#   itself        the slow disk, twice       must show nothing
#   zswap         zram with zswap in front, then without
#   page-cluster  zram reading 8 pages at a time, then 1
#
# The host's own swap is never touched. Takes about two minutes.
#
# Needs qemu, cpio, zstd and a readable kernel in /usr/lib/modules.
# Usage: tests/vm/swap.sh [rounds] [comparison...]
set -euo pipefail

rounds=${1:-5}
shift || true
[ $# -gt 0 ] || set -- zram itself zswap page-cluster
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
zswap=/sys/module/zswap/parameters/enabled
near=/proc/sys/vm/page-cluster
echo 0 >\$near
against=\$(cat /proc/cmdline); against=\${against##*against=}
case \$against in
    zram) a=\$disk b=\$zram ;;
    itself) a=\$disk b=\$disk ;;
    zswap) a="\$zram; echo Y >\$zswap" b="\$zram; echo N >\$zswap" ;;
    page-cluster) a="\$zram; echo 3 >\$near" b="\$zram; echo 0 >\$near" ;;
esac
echo "=== \$against"
whittle --state /tmp bench ab --rounds $rounds --fill-ram --a "\$a" --b "\$b" memory 2>&1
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
# Starved machines would only measure the host's own shortage.
[ "$(awk '/MemAvailable/ {print $2}' /proc/meminfo)" -gt $(($# * 900000)) ] || { echo "Needs 0.9 GB of free memory for each" >&2; exit 1; }
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
for against; do boot "$against" & done
wait
for against; do
    log=$lab/log-$against
    sed -n "/=== $against/,/=== end/p" "$log" | grep -a -v -e ' round ' -e '=== end' -e '^\[ *[0-9]' || true
    grep -q '=== end' "$log" || { echo "This machine stopped early. See $log" >&2; failed=1; }
done
exit "${failed:-0}"
