#!/bin/bash
# What does `whittle focus` itself cost? Runs it on this desktop, with everything it starts
# counted, while little is going on and while every core is busy. Give more than one whittle to
# compare them in turns. Whatever window is in front gets favoured meanwhile.
#
# Usage: tests/focus-cost.sh [whittle...]     Takes about half a minute for each. ROUNDS=2
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || { cargo build --release --quiet; set -- "$PWD/target/release/whittle"; }
lab=$(mktemp -d)
own=$(systemctl --user is-active whittle-focus || true)
cleanup() {
    systemctl --user stop wt-cost wt-load 2>/dev/null || true
    [ "$own" != active ] || systemctl --user start whittle-focus
    rm -rf "$lab"
}
trap cleanup EXIT
[ "$own" != active ] || systemctl --user stop whittle-focus
used() { awk '/^usage_usec/ { print $2 }' "/sys/fs/cgroup$group/cpu.stat"; }
share() { # seconds
    local before after; before=$(used); sleep "$1"; after=$(used)
    awk -v u=$((after - before)) -v s="$1" 'BEGIN { printf "%5.2f%%", u / s / 1e4 }'
}
echo "share of one core: calm, and with every core busy"
for ((round = 0; round < ${ROUNDS:-1}; round++)); do
    for whittle in "$@"; do
        systemd-run --user --quiet --collect --unit=wt-cost --property=ExecStopPost="$whittle --state $lab focus undo" \
            -- "$whittle" --state "$lab" focus watch
        group=$(systemctl --user show --property=ControlGroup --value wt-cost)
        sleep 3
        calm=$(share 8)
        systemd-run --user --quiet --collect --slice=app.slice --unit=wt-load \
            sh -c 'for i in $(seq $(nproc)); do while :; do :; done & done; wait'
        sleep 3
        echo "$calm  $(share 12)  $whittle"
        systemctl --user stop wt-load wt-cost
    done
done
