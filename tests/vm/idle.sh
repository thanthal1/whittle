#!/bin/bash
# Does it help to put away the memory of idle programs before it is needed? Boots throwaway
# virtual machines side by side, with 1 GB of memory and storage as slow as cheap eMMC. In
# each, one program of 400 MB is left alone, another is in use, and then a third of 350 MB is
# opened. Swap is zram in some and the slow disk in others, or with zswap in front of that.
#
#   plain       nothing
#   early       most of the idle program's memory is swapped out in the seconds before
#   ...-150     the same, with vm.swappiness at 150
#
# Usage: tests/vm/idle.sh [rounds] [zram|zswap|disk]...     SETUPS="plain early" picks others
# Needs qemu, cpio, zstd and a readable kernel. Two machines are used for each kind of swap.
set -euo pipefail
rounds=${1:-2}
swaps=("${@:2}")
[ ${#swaps[@]} -gt 0 ] || swaps=(zram disk)
cd "$(dirname "$0")/../.."
modules=/usr/lib/modules/$(uname -r)
lab=$PWD/target/lab/idle-vm
: "${lab:?}"
rm -rf "$lab"
mkdir -p "$lab"/root/{bin,proc,sys,dev,tmp,modules,data} "$lab/files"
cargo build --release --quiet
tools=(target/release/whittle)
for name in sh mount insmod mkswap swapon cat sleep rm rmdir sync mkdir; do
    tools+=("$(PATH=/usr/bin:/usr/sbin:/bin:/sbin command -v $name)")
done
for tool in "${tools[@]}"; do cp -L "$tool" "$lab/root/bin/$(basename "$tool")"; done
ldd "${tools[@]}" | grep -o '/[^ ]*\.so[^ ]*' | sort -u |
    while read -r lib; do install -D "$lib" "$lab/root$lib"; done
line=$(grep '/zram\.ko' "$modules/modules.dep")
order=0
for module in $(echo "${line#*:}" | tr ' ' '\n' | tac) "${line%%:*}"; do
    order=$((order + 1))
    out=$lab/root/modules/$order.ko
    case $module in
        *.zst) zstd -dqo "$out" "$modules/$module" ;;
        *.xz) xz -dc "$modules/$module" >"$out" ;;
        *) cp "$modules/$module" "$out" ;;
    esac
done
install -m755 tests/vm/idle/init "$lab/root/init"
echo "rounds=$rounds setups=\"${SETUPS:-plain early}\"" >"$lab/root/settings"
(cd "$lab/root" && find . | cpio --quiet -o -H newc) >"$lab/initramfs"
head -c 150M /dev/urandom >"$lab/files/program"
truncate -s 300M "$lab/data"
mkfs.ext4 -qF -d "$lab/files" "$lab/data"
boot() { # swap, number
    truncate -s 1500M "$lab/swap-$1-$2"
    local slow=throttling.iops-total=1500,throttling.bps-total=100000000,throttling.group=one
    cp --reflink=auto "$lab/data" "$lab/data-$1-$2"
    exec timeout $((60 + rounds * 5 * 20)) qemu-system-x86_64 -enable-kvm -cpu host -m 1024 -smp 2 \
        -nographic -no-reboot -nic none -kernel "$modules/vmlinuz" -initrd "$lab/initramfs" \
        -append "console=ttyS0 loglevel=4 panic=-1 zswap.enabled=0 swap=$1" \
        -drive "id=d0,file=$lab/data-$1-$2,format=raw,if=none,cache=none,$slow" -device virtio-blk-pci,drive=d0 \
        -drive "id=d1,file=$lab/swap-$1-$2,format=raw,if=none,cache=none,$slow" -device virtio-blk-pci,drive=d1 \
        </dev/null >"$lab/log-$1-$2" 2>&1
}
[ "$(awk '/MemAvailable/ {print $2}' /proc/meminfo)" -gt $((${#swaps[@]} * 2500000)) ] ||
    { echo "Needs 1.25 GB of free memory for each machine" >&2; exit 1; }
trap 'kill $(jobs -p) 2>/dev/null || true; rm -f "${lab:?}"/data* "${lab:?}"/swap-*' EXIT
for swap in "${swaps[@]}"; do for n in 1 2; do boot "$swap" $n & done; done
wait
failed=0
for swap in "${swaps[@]}"; do for n in 1 2; do
    grep -aq '=== end' "$lab/log-$swap-$n" || { echo "$swap $n stopped early. See $lab/log-$swap-$n" >&2; failed=1; }
done; done
python3 - "$lab" "${swaps[@]}" <<'PY'
import glob, statistics, sys
for swap in sys.argv[2:]:
    rows = [l.split()[2:] for f in glob.glob(f"{sys.argv[1]}/log-{swap}-*") for l in open(f, errors="replace") if l.startswith("result ")]
    print(f"\n{swap:<11}  to open (each)                 in use: typical, 95%, worst    to come back   idle had (MiB)")
    for setup in dict.fromkeys(r[0] for r in rows):
        mine = [[float(n) for n in r[1:]] for r in rows if r[0] == setup and len(r) == 7]
        m = [statistics.median(c) for c in zip(*mine)]
        each = " ".join(f"{r[0]:.0f}" for r in sorted(mine))
        print(f"{setup:<11}{m[0]:7.0f}  ({each:<22}){m[1]:9.1f}{m[2]:8.1f}{m[3]:8.1f}{m[4]:18.0f}{m[5]:14.0f}")
PY
exit $failed
