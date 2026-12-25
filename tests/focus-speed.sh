#!/bin/bash
# What does `whittle focus` gain, and what does it cost? Does a job in the background,
# beside a window that draws 60 frames a second, with focus off and on in turns. The job:
#
#   compile    checks whittle's own code, which keeps some of the cores busy
#   compress   runs as many zstd at once as fit, which keeps all of them busy
#
# The programs are its own, in a slice of their own, and the desktop is a stand-in.
#
# Usage: tests/focus-speed.sh [compile|compress] [rounds]     Each takes about half a minute.
set -euo pipefail
cd "$(dirname "$0")/.."
job=${1:-compress}
rounds=${2:-3}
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

one() {
    rm -rf "$out" "$lab/frames"
    if [ "$1" = on ]; then
        systemd-run --user --quiet --collect --unit=wt-watch --setenv=NIRI_SOCKET="$lab/niri.sock" \
            --property=ExecStopPost="$whittle --state $lab focus undo" \
            -- "$whittle" --state "$lab" focus watch --slice "$slice"
    fi
    local begun build
    begun=$(date +%s%N)
    start wt-build --working-directory="$PWD" --setenv=PATH="$PATH" "${work[@]}"
    build=$(pid wt-build)
    start wt-window --property=StandardOutput="file:$lab/frames" "$whittle" bench frames "$build"
    pid wt-window >"$lab/focused.new"; mv "$lab/focused.new" "$lab/focused"
    while [ -d "/proc/$build" ]; do sleep 0.05; done
    local took=$((($(date +%s%N) - begun) / 10000000))
    sleep 0.3
    echo "$1 $(cat "$lab/frames") ${took%??}.${took: -2}" | tee -a "$lab/results"
    echo 0 >"$lab/focused"
    if [ "$1" = on ]; then systemctl --user stop wt-watch; fi
}
case $job in
    compile) work=(cargo check --offline --quiet --target-dir "$out") ;;
    compress)
        # Programs, since that is what fills a disk image or a backup.
        { find /usr/lib -maxdepth 1 -name '*.so*' -type f -readable -print0 | sort -z |
            xargs -0 cat 2>/dev/null || true; } | head -c 24M >"$lab/data"
        work=(sh -c "seq $(($(nproc) * 3)) | xargs -P$(nproc) -I{} zstd -q -9 -f '$lab/data' -o /dev/null") ;;
    *) echo "No such job: $job" >&2; exit 1 ;;
esac
echo "focus, typical frame (ms), 95% under (ms), late frames (%), job (s)"
for ((round = 0; round < rounds; round++)); do
    if ((round % 2)); then one on; one off; else one off; one on; fi
done
echo
python3 - "$lab/results" <<'PY'
import statistics, sys
rows = [l.split() for l in open(sys.argv[1])]
for side in ("off", "on"):
    mine = [[float(n) for n in r[1:]] for r in rows if r[0] == side]
    middle = [statistics.median(c) for c in zip(*mine)]
    print("focus {:<3}  frame {:5.1f} ms   95% under {:5.1f} ms   late {:5.1f}%   job {:5.1f} s".format(side, *middle))
PY
