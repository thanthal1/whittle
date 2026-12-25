#!/bin/bash
# Would another CPU scheduler do what `whittle focus` does, or do it better? Tries those that
# can be loaded into the kernel (sched_ext), in a throwaway virtual machine: a window draws 60
# frames a second beside as many zstd as there are cores. Each setup runs for some seconds, and
# rounds go through them in opposite order. The setups:
#
#   off                  the kernel alone
#   focus                what `whittle focus` sets: 100 times the share, and a core to itself
#   scx_...              that scheduler
#   scx_...+focus        both, or only the half that is named: +share or +alone
#
# The schedulers come from a folder, such as the unpacked scx-scheds package of Arch, and are not
# installed. The machine gets the fastest cores of this one, each thread pinned to its own.
#
# Usage: SCX=folder ROUNDS=2 AMOUNT=24 tests/vm/schedulers.sh [setup...]
set -euo pipefail
[ $# -gt 0 ] || set -- off focus scx_lavd scx_bpfland scx_flash scx_cosmos scx_rusty
cd "$(dirname "$0")/../.."
scx=${SCX:-target/lab/scx/x/usr/bin}
modules=/usr/lib/modules/$(uname -r)
lab=$PWD/target/lab/schedulers-vm
rm -rf "${lab:?}"; mkdir -p "$lab"
cargo build --release --quiet
. tests/vm/small.sh
need=()
for s in "$@"; do s=${s%+*}; [[ $s != scx_* ]] || need+=("$s"); done
fill_root sh mount cat sleep mkdir seq xargs nproc zstd
for s in $(printf '%s\n' "${need[@]}" | sort -u); do
    cp "$scx/$s" "$lab/root/bin/"
    ldd "$scx/$s" | grep -o '/[^ ]*\.so[^ ]*' | while read -r lib; do install -D "$lib" "$lab/root$lib"; done
done
{ find /usr/lib -maxdepth 1 -name '*.so*' -type f -readable -print0 | sort -z | xargs -0 cat 2>/dev/null || true; } | head -c 24M >"$lab/root/data/file"
install -m755 tests/vm/schedulers/init "$lab/root/init"
order=("$@") all=()
for ((r = 0; r < ${ROUNDS:-2}; r++)); do
    if ((r % 2)); then for ((i = $# - 1; i >= 0; i--)); do all+=("${order[i]}"); done; else all+=("${order[@]}"); fi
done
echo "setups=\"${all[*]}\" amount=${AMOUNT:-24}" >"$lab/root/settings"
pack
# Up to four of the fastest cores, both threads of each.
read -r cpus threads < <(python3 - <<'PY'
import glob, re
cores = {}
for f in glob.glob("/sys/devices/system/cpu/cpu[0-9]*"):
    try: speed = int(open(f + "/cpufreq/cpuinfo_max_freq").read())
    except OSError: speed = 0
    cores.setdefault(open(f + "/topology/thread_siblings_list").read(), []).append((-speed, int(re.search(r"\d+$", f)[0])))
best = sorted(cores.values(), key=lambda c: (-len(c), min(c)))
best = [c for c in best if len(c) == len(best[0])][:4]
print(",".join(str(t[1]) for c in best for t in sorted(c)), len(best[0]))
PY
)
IFS=, read -ra pins <<<"$cpus"
timeout $((60 + ${#all[@]} * 40)) qemu-system-x86_64 -enable-kvm -cpu host -m 2048 -nographic -no-reboot -nic none \
    -name whittle,debug-threads=on -smp "${#pins[@]},cores=$((${#pins[@]} / threads)),threads=$threads" \
    -kernel "$modules/vmlinuz" -initrd "$lab/initramfs" -append "console=ttyS0 loglevel=4 panic=-1" \
    </dev/null >"$lab/log" 2>&1 & vm=$!
trap 'kill $vm 2>/dev/null || true' EXIT
sleep 2
vm_pid=$(pgrep -P $vm -f qemu-system || echo $vm)
for task in /proc/"$vm_pid"/task/*; do
    name=$(cat "$task/comm")
    [[ $name != CPU\ *KVM ]] || { n=${name#CPU }; taskset -cp "${pins[${n%%/*}]}" "${task##*/}" >/dev/null; }
done
wait $vm || true
python3 - "$lab/log" "$@" <<'PY'
import sys
rows = [l.split()[1:] for l in open(sys.argv[1], errors="replace") if l.startswith("result ")]
print(f"{'':<20}{'typical':>9}{'95% under':>11}{'late':>8}{'after 3 s':>11}{'job':>9}")
for setup in dict.fromkeys(sys.argv[2:]):
    for r in (r for r in rows if r[0] == setup):
        v = [float(x) for x in r[1:6]]
        if setup.startswith("scx_") and not r[6].startswith("enabled/enabled/"):
            print(f"{setup:<20}did not stay loaded, so this does not count: {r[6]}")
            continue
        print(f"{setup:<20}{v[0]:7.1f}ms{v[1]:9.1f}ms{v[2]:7.1f}%{v[3]:10.1f}%{v[4] / 100:8.1f}s  {r[6]}")
PY
grep -aq '=== end' "$lab/log" || { echo "Stopped early. See $lab/log" >&2; exit 1; }
