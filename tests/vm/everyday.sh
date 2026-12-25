#!/bin/bash
# Does any of this help an ordinary computer with 4 GB of memory? Boots a throwaway one,
# with a Plasma desktop, two browsers, an ordinary kernel and slow storage, and times
# someone using it, with swap set up in different ways:
#
#   disk         a swap partition, as on many distros
#   disk-zswap   the same with zswap in front, as on Arch
#   zram-zswap   zram without turning zswap off
#   zram         zram alone, as manifest now sets it up
#   zram-150     the same, swapping sooner (vm.swappiness)
#
# The programs are copied from this computer's own packages, so it needs Arch or a relative
# with plasma-desktop, dolphin, chromium and firefox, besides qemu. Nothing is downloaded.
#
# Each boot takes two to three minutes, or more in the quiet state, where turbo is off.
# For numbers worth trusting, take five rounds with everything else frozen:
#   whittle quiet --as-me --limit 90 -- tests/vm/everyday.sh 5
#
# Usage: tests/vm/everyday.sh [rounds] [setup...]
set -euo pipefail

rounds=${1:-1}
shift || true
[ $# -gt 0 ] || set -- disk disk-zswap zram-zswap zram
cd "$(dirname "$0")/../.."
here=tests/vm/everyday
lab=$PWD/target/lab/everyday
mkdir -p "$lab"
exec 9>"$lab/lock"
flock -n 9 || { echo "Already running" >&2; exit 1; }
packages=(plasma-desktop kwin dolphin chromium firefox python systemd util-linux iproute2 bash gawk grep kmod)

# An ordinary kernel if there is one, since tuned ones change what is measured.
kernel=${KERNEL:-}
[ -n "$kernel" ] || for dir in /usr/lib/modules/*/; do
    dir=${dir%/}
    [ -r "$dir/vmlinuz" ] || continue
    case $dir in *-arch*) kernel=$dir ;; *) kernel=${kernel:-$dir} ;; esac
done

image() {
    local root=$lab/root
    # A half-made one is never reused.
    rm -rf "$root" "$lab/base.img"
    mkdir -p "$root"
    python3 "$here/files.py" "${packages[@]}" >"$lab/files"
    # In a namespace where we look like root, so root owns everything in the image.
    unshare -r bash -euo pipefail -s "$root" "$lab" <<'IN'
root=$1 lab=$2
tar -C / --no-recursion -cf - -T "$lab/files" | tar -C "$root" --no-same-owner -xf -
mkdir -p "$root"/{proc,sys,dev,run,tmp,test,home,var/tmp,root}
ln -sfn /run "$root/var/run"
printf 'root:x:0:0::/root:/bin/bash\nuser:x:1000:1000::/home/user:/bin/bash\ndbus:x:81:81::/:/bin/false\n' >"$root/etc/passwd"
printf 'root:x:0:\nuser:x:1000:\ndbus:x:81:\n' >"$root/etc/group"
echo 0123456789abcdef0123456789abcdef >"$root/etc/machine-id"
echo '127.0.0.1 localhost lab' >"$root/etc/hosts"
echo >"$root/etc/fstab"
printf '#!/bin/bash\nmount -t ext4 -o ro /dev/vdc /test\nexec /test/init\n' >"$root/start"
chmod +x "$root/start"
truncate -s 6G "$lab/base.part"
mkfs.ext4 -q -F -d "$root" -E lazy_itable_init=0 "$lab/base.part"
chmod -R u+w "$root"
IN
    rm -rf "$root"
    mv "$lab/base.part" "$lab/base.img"
}
stamp=$(cat "$here/files.py" <(declare -f image) <(echo "${packages[@]}") | sha256sum)
if [ ! -e "$lab/base.img" ] || [ "$stamp" != "$(cat "$lab/stamp" 2>/dev/null)" ]; then
    echo "Building the machine's disk from this computer's packages."
    image
    echo "$stamp" >"$lab/stamp"
fi

# What runs in it goes on a small disk of its own, so changing that is quick.
rm -rf "$lab/test"
mkdir "$lab/test"
cp "$here"/{init,use.py,page.html} "$lab/test/"
# zram, and the graphics card without which the desktop draws nothing.
order=10
for name in zram virtio-gpu; do
    while read -r _ module; do
        order=$((order + 1))
        zstd -dqf "${module%% *}" -o "$lab/test/$order.ko"
    done < <(modprobe -S "$(basename "$kernel")" --show-depends "$name" | grep ^insmod)
done
rm -f "$lab/test.img"
truncate -s 16M "$lab/test.img"
mkfs.ext4 -q -F -d "$lab/test" "$lab/test.img"

boot() {
    local setup=$1 log=$2 limit="throttling.iops-total=1500,throttling.bps-total=100000000"
    rm -f "$lab/run.qcow2" "$lab/swap"
    qemu-img create -q -f qcow2 -b base.img -F raw "$lab/run.qcow2"
    truncate -s 4G "$lab/swap"
    mkswap -q "$lab/swap"
    # On one kind of core, since the host would otherwise move it between fast and slow.
    local cores
    cores=$(cat /sys/devices/cpu_core/cpus 2>/dev/null || cat /sys/devices/system/cpu/online)
    # Both disks share one limit, as they would share one real disk.
    timeout 600 taskset -c "$cores" qemu-system-x86_64 -enable-kvm -cpu host -m 4096 -smp 2 -nographic -vga none -device virtio-gpu-pci \
        -no-reboot -nic none \
        -kernel "$kernel/vmlinuz" \
        -append "console=ttyS0 loglevel=4 panic=-1 root=/dev/vda rw init=/start setup=$setup" \
        -drive "file=$lab/run.qcow2,if=virtio,cache=none,$limit,throttling.group=disk" \
        -drive "file=$lab/swap,format=raw,if=virtio,cache=none,$limit,throttling.group=disk" \
        -drive "file=$lab/test.img,format=raw,if=virtio,readonly=on" \
        </dev/null >"$log" 2>&1 || true
}
free=$(awk '/MemAvailable/ {print int($2 / 1024)}' /proc/meminfo)
[ "$free" -gt 5000 ] || { echo "Needs 5 GB of free memory, and there is $free MB" >&2; exit 1; }
results=$lab/results-$(date +%Y%m%d-%H%M%S).jsonl
trap 'rm -f "$lab/run.qcow2" "$lab/swap"' EXIT
setups=("$@")
for ((round = 0; round < rounds; round++)); do
    for ((i = 0; i < $#; i++)); do
        # Each round starts one further on, so no setup always goes first.
        setup=${setups[(i + round) % $#]}
        log=$lab/log-$setup-$round
        begun=$SECONDS
        boot "$setup" "$log"
        if line=$(grep -a -o 'RESULT {.*}' "$log"); then
            echo "{\"round\": $round, ${line#RESULT \{}" >>"$results"
            echo "round $((round + 1)) of $rounds: $setup, $((SECONDS - begun)) seconds"
        else
            echo "round $((round + 1)) of $rounds: $setup did not finish. See $log"
        fi
    done
done
[ -e "$results" ] || exit 1
echo
python3 "$here/compare.py" "$results" "${setups[@]}"
echo
echo "Saved in ${results#"$PWD/"}"
