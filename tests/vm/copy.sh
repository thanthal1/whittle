#!/bin/bash
# Does it help to limit how much unwritten data may pile up for a slow disk? Boots two
# throwaway virtual machines with 2 GB of memory, a disk as slow as cheap eMMC, and one as slow
# as a cheap USB stick. A large file is copied to each, while a small one is saved on the first
# three times a second. Each setup is tried in both, in opposite order:
#
#   plain      the kernel's own limits: a fifth of memory
#   bytes256   vm.dirty_bytes at 256 MiB, for everything
#   cap256     256 MiB for the slow disk alone, and 16 MiB for the stick, as in CachyOS
#
# Usage: tests/vm/copy.sh [setup...]     Needs qemu, cpio, zstd and a readable kernel.
set -euo pipefail
[ $# -gt 0 ] || set -- plain bytes256 cap256 cap64
cd "$(dirname "$0")/../.."
modules=/usr/lib/modules/$(uname -r)
lab=$PWD/target/lab/copy-vm
rm -rf "${lab:?}"; mkdir -p "$lab"
cargo build --release --quiet
. tests/vm/small.sh
fill_root sh mount cat sleep rm sync mkdir dd
install -m755 tests/vm/copy/init "$lab/root/init"
echo "setups=\"$*\"" >"$lab/root/settings"
pack
trap 'kill $(jobs -p) 2>/dev/null || true; rm -f "${lab:?}"/*.disk' EXIT
for n in 0 1; do
    truncate -s 1500M "$lab/$n-a.disk"; truncate -s 400M "$lab/$n-b.disk"
    mkfs.ext4 -qF "$lab/$n-a.disk"; mkfs.ext4 -qF "$lab/$n-b.disk"
    timeout $((60 + $# * 60)) qemu-system-x86_64 -enable-kvm -cpu host -m 2048 -smp 2 -nographic -no-reboot -nic none \
        -kernel "$modules/vmlinuz" -initrd "$lab/initramfs" -append "console=ttyS0 loglevel=4 panic=-1 backwards=$n" \
        -drive "id=d0,file=$lab/$n-a.disk,format=raw,if=none,cache=none,throttling.iops-total=1500,throttling.bps-total=100000000" -device virtio-blk-pci,drive=d0 \
        -drive "id=d1,file=$lab/$n-b.disk,format=raw,if=none,cache=none,throttling.iops-total=300,throttling.bps-total=15000000" -device virtio-blk-pci,drive=d1 \
        </dev/null >"$lab/log-$n" 2>&1 &
done
wait
python3 - "$lab" <<'PY'
import sys
rows = [l.split()[1:] for n in "01" for l in open(f"{sys.argv[1]}/log-{n}", errors="replace") if l.startswith("result ")]
print("Both machines, one after the other. Saves: typical, 95% and worst, in ms. Copies: seconds")
for title, at in (("a copy on the same disk", 1), ("a copy to the stick", 6)):
    print(f"\n{title:<26}{'saving meanwhile':<40}{'looks done':<16}is done")
    for setup in dict.fromkeys(r[0] for r in rows):
        for r in (r for r in rows if r[0] == setup and len(r) == 11):
            v = [float(x) for x in r[at:at + 5]]
            print(f"  {setup:<24}{v[0]:9.1f}{v[1]:9.1f}{v[2]:9.1f}{v[3] / 100:20.1f}{v[4] / 100:16.1f}")
PY
for n in 0 1; do grep -aq '=== end' "$lab/log-$n" || { echo "Stopped early. See $lab/log-$n" >&2; exit 1; }; done
