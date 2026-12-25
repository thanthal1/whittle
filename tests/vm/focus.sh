#!/bin/bash
# Does `whittle focus` keep the program in use quick on a machine with a slow disk and little
# memory? Boots two throwaway virtual machines with a whole systemd, 1 GB of memory, and
# files and swap on storage as slow as cheap eMMC. A stand-in for the program in use turns to
# one of its tabs three times a second, beside one that copies and reads large files, or one
# that needs more memory than there is. With focus off and on, in turns.
#
# tests/vm/focus-disk.sh compares the settings themselves. This tries whittle as it is used,
# with the permission in systemd/focus-memory-*.conf. Takes about two minutes. Needs an
# Arch-based host with qemu and fakeroot.
#
# `idle` is about programs that were left: a 400 MB one is, another is in use, and a third is
# opened, with swap on zram. `guards` checks when memory must not be put away.
#
# `schedulers` loads other processor schedulers while it runs. It needs them in $SCX, such as
# from the unpacked scx-scheds package of Arch, and is left out without.
#
# Usage: tests/vm/focus.sh [disk|memory|idle|guards|schedulers]...
set -euo pipefail
jobs=("$@")
cd "$(dirname "$0")/../.."
scx=${SCX:-target/lab/scx/x/usr/bin}
if [ $# = 0 ]; then
    jobs=(disk memory idle guards)
    if [ -x "$scx/scx_lavd" ]; then jobs+=(schedulers); else echo "Leaving out schedulers: none in $scx"; fi
fi
lab=$PWD/target/lab/focus-vm
rm -rf "${lab:?}"
add=$lab/add
mkdir -p "$add/data"
cargo build --release --quiet
install -Dm755 tests/vm/focus/inside.sh "$add/usr/lib/whittle-test"
install -Dm644 tests/focus/desktop.py "$add/usr/lib/desktop.py"
install -Dm644 tests/vm/focus-disk/job "$add/usr/lib/disk-job"
install -Dm644 tests/vm/focus/idle.sh "$add/usr/lib/idle.sh"
install -Dm644 tests/vm/focus/schedulers.sh "$add/usr/lib/schedulers.sh"
if [[ " ${jobs[*]} " = *" schedulers "* ]]; then
    mkdir -p "$add/usr/lib/scx/lib"
    cp "$scx"/scx_{flash,lavd} "$add/usr/lib/scx/"
    ldd "$scx"/scx_{flash,lavd} | grep -o '/usr/lib/[^ ]*\.so[^ ]*' | sort -u | xargs -I{} cp -L {} "$add/usr/lib/scx/lib/"
fi
modules=/usr/lib/modules/$(uname -r)
mkdir -p "$add/usr/lib/zram"
line=$(grep '/zram\.ko' "$modules/modules.dep")
order=0
for module in $(echo "${line#*:}" | tr ' ' '\n' | tac) "${line%%:*}"; do
    order=$((order + 1))
    case $module in
        *.zst) zstd -dqo "$add/usr/lib/zram/$order.ko" "$modules/$module" ;;
        *) xz -dcf "$modules/$module" >"$add/usr/lib/zram/$order.ko" ;;
    esac
done
units=$add/etc/systemd/system
for slice in user user-; do install -Dm644 systemd/focus-memory-slice.conf "$units/$slice.slice.d/whittle.conf"; done
install -Dm644 systemd/focus-memory-service.conf "$units/user@.service.d/whittle.conf"
for f in a b c; do head -c 400M /dev/urandom >"$add/data/$f"; done
head -c 100M /dev/urandom >"$add/data/program"
tests/vm/image.sh "$lab/disk" 4G "$add"
rm -r "$add"
truncate -s 1500M "$lab/swap"
mkswap -q "$lab/swap"

slow=throttling.iops-total=1500,throttling.bps-total=100000000,throttling.group=one
trap 'kill $(jobs -p) 2>/dev/null || true; rm -f "${lab:?}/disk" "${lab:?}/swap"' EXIT
for job in "${jobs[@]}"; do
    size=(-m 1024 -smp 2)
    # Core scheduling needs cores with two threads.
    [ "$job" != schedulers ] || size=(-m 2048 -smp "4,cores=2,threads=2")
    TMPDIR=$lab timeout 300 qemu-system-x86_64 -enable-kvm -cpu host "${size[@]}" -nographic -no-reboot -nic none \
        -kernel "/usr/lib/modules/$(uname -r)/vmlinuz" \
        -append "root=/dev/vda rw init=/usr/lib/systemd/systemd console=ttyS0 loglevel=4 panic=-1 zswap.enabled=0 systemd.show_status=0 systemd.mask=serial-getty@ttyS0.service systemd.mask=getty@tty1.service job=$job" \
        -drive "id=d0,file=$lab/disk,format=raw,if=none,snapshot=on,$slow" \
        -device virtio-blk-pci,drive=d0,queue-size=32,num-queues=1 \
        -drive "id=d1,file=$lab/swap,format=raw,if=none,snapshot=on,$slow" \
        -device virtio-blk-pci,drive=d1,queue-size=32,num-queues=1 \
        </dev/null >"$lab/log-$job" 2>&1 &
done
wait
failed=0
for job in "${jobs[@]}"; do
    echo; echo "=== $job"
    tr -d '\r' <"$lab/log-$job" | grep -aE '^(  (ok|FAIL)|focus |===|      )' || true
    grep -aq '^=== all passed' "$lab/log-$job" || { echo "Failed. See $lab/log-$job" >&2; failed=1; }
done
exit $failed
