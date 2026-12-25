#!/bin/bash
# What does `whittle focus` gain, what does it cost, and do other tools do better? Does a job
# in the background, beside a window that draws 60 frames a second, with each setup in turns.
# The job:
#
#   compile    checks whittle's own code, which keeps some of the cores busy
#   compress   runs as many zstd at once as fit, which keeps all of them busy
#
# The setup:
#
#   off             the kernel alone
#   whittle         `whittle focus`
#   kde             what KDE's foreground booster sets: 100 times the usual share for the window
#   uresourced      what its AppBoost sets: three times the usual share
#   system76        what System76 Scheduler 2.0.2 sets by default: background work gets a lower
#                   priority, and compilers a much lower one
#   system76-cores  the same, and the job stays off the cores that whittle would keep free
#   idle-cores      marked idle and off those cores, as the first `whittle focus` did
#
# The other tools are not run, only their settings, and those from the first moment. Real ones
# would need root and would change the rest of the desktop too. The programs here are the
# test's own, in a slice of their own, and the desktop is a stand-in.
#
# Usage: tests/focus-speed.sh [compile|compress] [rounds] [setup...]
# Each setup takes about a quarter of a minute a round. With ONE=1 both are in one unit, as on
# desktops that start everything in one, and with ONE=session both are in a login session of
# their own, as on desktops that leave systemd out of it, which takes sudo. Only for the setups
# `off` and `whittle`.
set -euo pipefail
cd "$(dirname "$0")/.."
job=${1:-compress}
rounds=${2:-3}
setups=("${@:3}")
[ ${#setups[@]} -gt 0 ] || setups=(off whittle)
cargo build --release --quiet
whittle=$PWD/target/release/whittle
lab=$(mktemp -d)
out=$PWD/target/lab/focus-speed
slice=whittletest.slice
cleanup() {
    systemctl --user stop "wt-*" "$slice" 2>/dev/null || true
    kill "$desktop" 2>/dev/null || true
    rm -rf "$lab" "$out"
}
trap cleanup EXIT
start() { local unit=$1; shift; systemd-run --user --quiet --collect --slice="$slice" --unit="$unit" "$@"; }
pid() { systemctl --user show --property=MainPID --value "$1"; }

echo 0 >"$lab/focused"
python3 tests/focus/desktop.py "$lab" 2>/dev/null & desktop=$!
until [ -S "$lab/niri.sock" ]; do sleep 0.05; done

case $job in
    compile)
        work=(cargo check --offline --quiet --target-dir "$out")
        # Its list of compilers and the like, which it treats the same in front or behind.
        lower=(--property=Nice=19 --property=CPUSchedulingPolicy=idle) ;;
    compress)
        # Programs, since that is what fills a disk image or a backup.
        { find /usr/lib -maxdepth 1 -name '*.so*' -type f -readable -print0 | sort -z |
            xargs -0 cat 2>/dev/null || true; } | head -c 24M >"$lab/data"
        work=(sh -c "seq $(($(nproc) * ${EACH:-3})) | xargs -P$(nproc) -I{} zstd -q -9 -f '$lab/data' -o /dev/null")
        lower=(--property=Nice=6) ;;
    *) echo "No such job: $job" >&2; exit 1 ;;
esac
lower+=(--property=IOSchedulingClass=idle)

# The same cores as `keep_free` in src/focus.rs picks, given as the ones left over.
{ read -r rest; read -r rest1; read -r fast; } < <(python3 - <<'PY'
import glob, re
cores = {}
for folder in glob.glob("/sys/devices/system/cpu/cpu[0-9]*"):
    cpu = int(re.search(r"\d+$", folder)[0])
    core = open(f"{folder}/topology/thread_siblings_list").read().strip()
    try: speed = int(open(f"{folder}/cpufreq/cpuinfo_max_freq").read())
    except OSError: speed = 0
    cores.setdefault(core, []).append((-speed, cpu))
order = sorted(cores.values(), key=min)
free = min(2, max(1, len(order) // 6)) if len(order) > 1 else 0
for left in (order[free:], order[1:], [c for c in order if min(c)[0] == min(order[0])[0]]):
    print(*sorted(cpu for core in left for _, cpu in core))
PY
)

one() {
    local behind=() front=() alone=() begun build
    rm -rf "$out" "$lab/frames"
    case $1 in
        off) ;;
        whittle)
            systemd-run --user --quiet --collect --unit=wt-watch --setenv=NIRI_SOCKET="$lab/niri.sock" \
                --property=ExecStopPost="$whittle --state $lab focus undo" \
                -- "$whittle" --state "$lab" focus watch --slice "$slice" ;;
        idle-cores) behind=(--property=CPUWeight=idle --property=CPUAffinity="$rest") ;;
        # The share of `kde`, and: nothing beside it on its core, or on fast cores only, or
        # both, or the job kept off two cores or one.
        share-alone) front=(--property=CPUWeight=10000); alone=(--alone) ;;
        share-fast) front=(--property=CPUWeight=10000 --property=CPUAffinity="$fast") ;;
        share-alone-fast) front=(--property=CPUWeight=10000 --property=CPUAffinity="$fast"); alone=(--alone) ;;
        share-cores) front=(--property=CPUWeight=10000); behind=(--property=CPUAffinity="$rest") ;;
        share-core) front=(--property=CPUWeight=10000); behind=(--property=CPUAffinity="$rest1") ;;
        kde) front=(--property=CPUWeight=10000) ;;
        uresourced) front=(--property=CPUWeight=300 --property=IOWeight=300) ;;
        system76*)
            behind=("${lower[@]}")
            # It also turns off the kernel's grouping by session, so that each program counts
            # for itself. A share for the slice, and none within it, does that for these two.
            systemctl --user start "$slice"
            systemctl --user set-property --runtime "$slice" CPUWeight=100
            if [ "$1" = system76-cores ]; then behind+=(--property=CPUAffinity="$rest"); fi ;;
        *) echo "No such setup: $1" >&2; exit 1 ;;
    esac
    begun=$(date +%s%N)
    if [ -n "${ONE:-}" ]; then
        rm -f "$lab/build" "$lab/window"
        local all=(--working-directory="$PWD" --setenv=PATH="$PATH" bash -c 'lab=$1 whittle=$2; shift 2
            "$@" & echo $! >"$lab/build"
            "$whittle" bench frames $! >"$lab/frames" & echo $! >"$lab/window"; wait' all "$lab" "$whittle" "${work[@]}")
        if [ "$ONE" = session ]; then
            sudo systemd-run --quiet --collect --unit=wt-session --uid="$(id -u)" --property=PAMName=login "${all[@]}"
        else start wt-all "${all[@]}"; fi
        until [ -s "$lab/window" ]; do sleep 0.02; done
        build=$(cat "$lab/build")
        cp "$lab/window" "$lab/focused.new"
    else
        start wt-build --working-directory="$PWD" --setenv=PATH="$PATH" "${behind[@]}" "${work[@]}"
        build=$(pid wt-build)
        start wt-window --property=StandardOutput="file:$lab/frames" "${front[@]}" "$whittle" bench frames "${alone[@]}" "$build"
        pid wt-window >"$lab/focused.new"
    fi
    mv "$lab/focused.new" "$lab/focused"
    if [ -n "${SHOW:-}" ] && [ -n "${ONE:-}" ]; then sleep 3; cat "/proc/$(cat "$lab/window")/cgroup" "/proc/$build/cgroup"; fi
    if [ -n "${SHOW:-}" ] && [ -z "${ONE:-}" ]; then sleep 3.5; show; systemctl --user stop wt-build; fi
    while [ -d "/proc/$build" ]; do sleep 0.05; done
    local took=$((($(date +%s%N) - begun) / 10000000))
    sleep 0.3
    echo "$1 $(cat "$lab/frames") ${took%??}.${took: -2}" | tee -a "$lab/results"
    echo 0 >"$lab/focused"
    case $1 in
        whittle) systemctl --user stop wt-watch ;;
        system76*) systemctl --user set-property --runtime "$slice" CPUWeight= ;;
    esac
    systemctl --user stop "$slice" 2>/dev/null || true
}
# With SHOW=1: is each setup in force? Stops the job after that, so its numbers mean nothing.
show() {
    local root folder unit thread
    root=$(systemctl --user show --property=ControlGroup --value "$slice")
    for unit in wt-window wt-build; do
        folder=/sys/fs/cgroup$root/$unit.service
        thread=$(sort -n "$folder/cgroup.procs" | tail -n1)
        echo "  $unit: share $(cat "$folder/cpu.weight" 2>/dev/null || echo none)," \
            "idle $(cat "$folder/cpu.idle" 2>/dev/null || echo none)," \
            "$(ps -o comm=,ni=,cls= -p "$thread" | xargs), cores $(taskset -cp "$thread" | sed 's/.*: //')"
    done
}

echo "setup, typical frame (ms), 95% under (ms), late frames (%), late after 3 s (%), job (s)"
for ((round = 0; round < rounds; round++)); do
    # Each round starts with the next one, so that none always runs first.
    for ((i = 0; i < ${#setups[@]}; i++)); do one "${setups[(i + round) % ${#setups[@]}]}"; done
done
echo
python3 - "$lab/results" "${setups[@]}" <<'PY'
import statistics, sys
rows = [l.split() for l in open(sys.argv[1])]
for setup in sys.argv[2:]:
    mine = [[float(n) for n in r[1:]] for r in rows if r[0] == setup]
    middle = [statistics.median(c) for c in zip(*mine)]
    print("{:<14}  frame {:5.1f} ms   95% under {:5.1f} ms   late {:5.1f}%   after 3 s {:5.1f}%   job {:5.1f} s".format(setup, *middle))
PY
