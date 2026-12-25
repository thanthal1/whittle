#!/bin/bash
# What keeps the program in use quick while another fills the disk or the memory? Boots
# three throwaway virtual machines side by side, with 1 GB of memory and storage as slow as
# cheap eMMC. In each, a stand-in for a program with 44 tabs turns to one of them three times a
# second, which takes its memory and a few reads, beside a job, with every setup in turns. The job:
#
#   disk        copies and reads large files
#   zram        needs more memory than there is, and swap is zram
#   swap        the same, and swap is on the slow disk
#
# The setup:
#
#   plain       nothing
#   idle        the job is marked idle for the disk. Needs no root
#   reclaim     while memory is short, the job gives up its own first. Needs no root
#   high        the job is slowed once it uses half of the memory. Needs no root
#   share       the program in use has 100 times the share of the disk, by iocost
#   bfq         the same share, by the BFQ scheduler
#   share-auto  the same, with the kernel guessing how fast the disk is
#   low, min    the memory of the program in use is protected, softly or strictly
#   low-share, min-share, share-idle and so on    both
#   none-plain, none-idle, bfq-idle, adios-idle   the same with another disk scheduler
#                                                 than mq-deadline
#
# Usage: tests/vm/focus-disk.sh [rounds] [seconds for each] [job...]
# DISK_SETUPS="plain idle" and MEMORY_SETUPS pick others. Needs qemu, cpio, zstd and a readable kernel.
set -euo pipefail
rounds=${1:-2}
seconds=${2:-8}
jobs=("${@:3}")
[ ${#jobs[@]} -gt 0 ] || jobs=(disk zram swap)
cd "$(dirname "$0")/../.."
modules=/usr/lib/modules/$(uname -r)
lab=$PWD/target/lab/focus-disk
: "${lab:?}"
rm -rf "$lab"
mkdir -p "$lab"/root/{bin,proc,sys,dev,tmp,modules,data} "$lab/files"

cargo build --release --quiet
tools=(target/release/whittle)
for name in sh mount insmod mkswap swapon cat sleep ionice dd rm rmdir sync mkdir setsid; do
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
install -m755 tests/vm/focus-disk/init "$lab/root/init"
cp tests/vm/focus-disk/job "$lab/root/job"
cat >"$lab/root/settings" <<SETTINGS
rounds=$rounds seconds=$seconds
disk_setups="${DISK_SETUPS:-plain idle share share-auto bfq}"
memory_setups="${MEMORY_SETUPS:-plain idle reclaim high min}"
SETTINGS
(cd "$lab/root" && find . | cpio --quiet -o -H newc) >"$lab/initramfs"

for f in a b c; do head -c 400M /dev/urandom >"$lab/files/$f"; done
head -c 150M /dev/urandom >"$lab/files/program"
truncate -s 2500M "$lab/data"
mkfs.ext4 -qF -d "$lab/files" "$lab/data"
rm -r "$lab/files"

slow=throttling.iops-total=1500,throttling.bps-total=100000000,throttling.group=one
boot() {
    cp --reflink=auto --sparse=always "$lab/data" "$lab/data-$1"
    truncate -s 1500M "$lab/swap-$1"
    # Files and swap share the one slow device, as in a laptop. The queue is as long as SATA's.
    exec timeout $((60 + rounds * 9 * (seconds + 6))) qemu-system-x86_64 -enable-kvm -cpu host -m 1024 -smp 2 \
        -nographic -no-reboot -nic none -kernel "$modules/vmlinuz" -initrd "$lab/initramfs" \
        -append "console=ttyS0 loglevel=4 panic=-1 zswap.enabled=0 job=$1" \
        -drive "id=d0,file=$lab/data-$1,format=raw,if=none,cache=none,$slow" \
        -device virtio-blk-pci,drive=d0,queue-size=32,num-queues=1 \
        -drive "id=d1,file=$lab/swap-$1,format=raw,if=none,cache=none,$slow" \
        -device virtio-blk-pci,drive=d1,queue-size=32,num-queues=1 \
        </dev/null >"$lab/log-$1" 2>&1
}
[ "$(awk '/MemAvailable/ {print $2}' /proc/meminfo)" -gt $((${#jobs[@]} * 1300000)) ] ||
    { echo "Needs 1.3 GB of free memory for each machine" >&2; exit 1; }
trap 'kill $(jobs -p) 2>/dev/null || true; rm -f "${lab:?}"/data* "${lab:?}"/swap-*' EXIT
for job in "${jobs[@]}"; do boot "$job" & done
wait
failed=0
for job in "${jobs[@]}"; do
    grep -aq '=== end' "$lab/log-$job" || { echo "$job stopped early. See $lab/log-$job" >&2; failed=1; }
done
python3 - "$lab" "${jobs[@]}" <<'PY'
import statistics, sys
lab, jobs = sys.argv[1], sys.argv[2:]
for job in jobs:
    rows = [l.split()[2:] for l in open(f"{lab}/log-{job}", errors="replace") if l.startswith("result ")]
    print(f"\n{job:<13} typical      95%    worst (ms)   job did (MiB)")
    for setup in dict.fromkeys(r[0] for r in rows):
        mine = [[float(n) for n in r[1:]] for r in rows if r[0] == setup and len(r) == 5]
        if mine:
            print("{:<12}{:8.1f}{:9.1f}{:9.1f}{:16.0f}".format(setup, *(statistics.median(c) for c in zip(*mine))))
PY
exit $failed
