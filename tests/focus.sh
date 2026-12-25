#!/bin/bash
# Checks `whittle focus` with real systemd units, a stand-in for the desktop, and programs
# of its own in a slice of their own, so nothing of yours is touched. Keeps a third of the
# processor busy for about half a minute. Needs a systemd user session and python.
# A `whittle focus` of yours is stopped meanwhile.
set -uo pipefail
cd "$(dirname "$0")/.."
cargo build --release --quiet || exit 1
whittle=$PWD/target/release/whittle
lab=$(mktemp -d)
slice=whittletest.slice
big=$PWD/target/whittle-focus-file # Not in /tmp, which is often memory.
failed=0
sc() { systemctl --user "$@"; }
cleanup() {
    sc stop "wt-*" "$slice" 2>/dev/null
    kill "$desktop" 2>/dev/null
    rm -rf "$lab" "$big"
    [ -z "$paused" ] || sc start whittle-focus
}
# Your own would take the programs here for background work, and mark them as well.
paused=
if sc is-active --quiet whittle-focus; then paused=1; fi
trap cleanup EXIT
[ -z "$paused" ] || sc stop whittle-focus

check() { # description, then a command that must succeed
    local what=$1; shift
    if "$@"; then echo "  ok    $what"; else echo "  FAIL  $what"; failed=1; fi
}
share() { sc show --property=CPUWeight --value "$1"; }
is() { [ "$(share "$1")" = "$2" ]; }
within() { # seconds, then a command
    # Not SECONDS, which counts whole ones: a wait of one could end right away.
    local end=$((${EPOCHREALTIME/[.,]/} + $1 * 1000000)); shift
    until "$@"; do [ ${EPOCHREALTIME/[.,]/} -lt $end ] || return 1; sleep 0.05; done
}
places() { taskset -cp "$1" 2>/dev/null | sed 's/.*: //'; }
placed() { [ "$(places "$1")" = "$2" ]; }
all=$(places $$)
forgotten() { [ ! -e "$lab/whittle-focus.json" ]; }
on() { sc is-active --quiet wt-watch; }
off() { ! on; }
use() { echo "$1" >"$lab/focused.new"; mv "$lab/focused.new" "$lab/focused"; }

threads=$(($(nproc) / 3 + 1))
echo 'for i in $(seq '$threads'); do while :; do :; done & done; wait' >"$lab/busy.sh"
start() { local unit=$1; shift; systemd-run --user --quiet --collect --slice="$slice" --unit="$unit" --nice=5 "$@"; }
pid() { sc show --property=MainPID --value "$1"; }
watch() {
    systemd-run --user --quiet --collect --unit=wt-watch --setenv=NIRI_SOCKET="$lab/niri.sock" \
        --property=ExecStopPost="$whittle --state $lab focus undo" \
        -- "$whittle" --state "$lab" focus watch --slice "$slice" --own-core "${1:-always}"
}

threads_of() { cat "/sys/fs/cgroup$(sc show --property=ControlGroup --value "$1")/cgroup.threads"; }
# Whether every thread in a unit may use every core, or only the fast ones.
free() { for t in $(threads_of "$1"); do placed "$t" "$all" || return 1; done; }
fast=$(python3 - <<'PY'
import glob, os, re
speed = {}
for f in glob.glob("/sys/devices/system/cpu/cpu[0-9]*/cpufreq/cpuinfo_max_freq"):
    speed[int(re.search(r"cpu(\d+)/", f)[1])] = int(open(f).read())
mine = os.sched_getaffinity(0)
print(*sorted(c for c in speed if c in mine and speed[c] >= 0.85 * max(speed.values())) or sorted(mine))
PY
)
on_fast() { for t in $(threads_of "$1"); do
    python3 -c "import os,sys; sys.exit(os.sched_getaffinity($t) != set(map(int, '$fast'.split())))" || return 1; done; }
# Whether every process in a unit carries a mark, or none does.
marks() {
    python3 - "$(threads_of "$1" | xargs)" <<'PY'
import ctypes, sys
libc, marks = ctypes.CDLL(None), set()
for thread in map(int, sys.argv[1].split()):
    mark = ctypes.c_ulong(0)
    if libc.prctl(62, 0, thread, 0, ctypes.byref(mark)) == 0: marks.add(mark.value)
print(*marks)
PY
}
unmarked() { [ "$(marks "$1")" = 0 ]; }
marked() { local m; m=$(marks "$1"); [ -n "$m" ] && [[ " $m " != *" 0 "* ]] && [[ $m != *" "* ]]; }
if python3 -c 'import ctypes,sys; sys.exit(ctypes.CDLL(None).prctl(62, 1, 0, 0, 0))'; then can_mark=1; else can_mark=; echo "No core scheduling here, so the marks are not checked."; fi
mark_check() { if [ $can_mark ]; then check "$@"; fi; }

# Whether every process in a unit has this place in line for the disk.
in_line() { for p in $(threads_of "$1"); do [ "$(ionice -p "$p")" = "$2" ] || return 1; done; }
usual="none: prio 0"
head -c 64M /dev/urandom >"$big"; sync "$big"

start wt-window bash -c 'sleep 300 & wait'
start wt-calm --property=CPUWeight=300 sleep 300
use "$(pid wt-window)"
python3 tests/focus/desktop.py "$lab" 2>"$lab/errors" & desktop=$!
within 5 test -S "$lab/niri.sock"
watch

echo "=== nothing else to do"
check "the program in use goes first" within 1 is wt-window.service 10000
sleep 1.2
mark_check "and shares its core, since nobody is in its way" unmarked wt-window.service

echo "=== work in the background"
start wt-other bash "$lab/busy.sh"
mark_check "now it shares its core with nobody" within 3 marked wt-window.service
check "and stays on the fast ones" within 2 on_fast wt-window.service
check "the work is not held back" is wt-other.service "[not set]"
mark_check "or marked" unmarked wt-other.service
check "and may use every core" free wt-other.service
use 0; sleep 0.6
check "opening a menu changes nothing" is wt-window.service 10000

echo "=== turning to another"
use "$(pid wt-calm)"
check "it goes first at once" within 1 is wt-calm.service 10000
mark_check "and is marked at once" within 1 marked wt-calm.service
check "the one before has its old share" within 1 is wt-window.service "[not set]"
mark_check "and no mark" within 1 unmarked wt-window.service
check "and may use every core" free wt-window.service
use "$(pid wt-other)"
check "a share of its own comes back" within 1 is wt-calm.service 300
mark_check "one that is busy itself is marked" within 2 marked wt-other.service
check "but may use every core" within 2 free wt-other.service
sc stop wt-other
use "$(pid wt-window)"

echo "=== others use the disk a lot"
start wt-reader python3 $PWD/tests/focus/reader.py "$big"
start wt-polite ionice -c2 -n6 python3 $PWD/tests/focus/reader.py "$big"
check "they wait their turn" within 5 in_line wt-reader.service idle
check "one with a place in line of its own keeps that" in_line wt-polite.service "best-effort: prio 6"
check "the program in use does not wait" in_line wt-window.service "$usual"
use "$(pid wt-reader)"
check "one you turn to stops waiting at once" within 1 in_line wt-reader.service "$usual"
sleep 2.5
check "and does not start again" in_line wt-reader.service "$usual"
use "$(pid wt-window)"
check "until you turn away" within 5 in_line wt-reader.service idle

echo "=== a program that ends while in use"
start wt-brief sleep 300; use "$(pid wt-brief)"
within 1 is wt-brief.service 10000
sc stop wt-brief; use "$(pid wt-window)"
check "it is forgotten" within 2 bash -c "! grep -q wt-brief '$lab/whittle-focus.json'"
check "watching goes on" on

echo "=== whittle is killed"
start wt-other bash "$lab/busy.sh"
use "$(pid wt-calm)"
if [ $can_mark ]; then within 3 marked wt-calm.service; fi
within 2 on_fast wt-calm.service
sc kill --signal=KILL wt-watch
check "the share of its own is back" within 5 is wt-calm.service 300
mark_check "the mark is gone" within 2 unmarked wt-calm.service
check "it may use every core" within 2 free wt-calm.service
check "nobody waits for the disk" within 2 in_line wt-reader.service "$usual"
sc stop wt-reader wt-polite
check "nothing is left behind" within 5 forgotten

echo "=== cores fast enough to share"
use "$(pid wt-window)"
watch never
check "the program in use goes first" within 3 is wt-window.service 10000
sleep 2.5
mark_check "but shares its core" unmarked wt-window.service
check "and may use every core" free wt-window.service
sc stop wt-watch
check "nothing is left behind" within 5 forgotten

echo "=== a shell in the terminal in use"
# The terminal starts a shell that is a program of its own, as kitty does. That starts
# something that is then cut loose from it.
start wt-terminal bash -c "systemd-run --user --quiet --scope --slice=$slice --unit=wt-shell bash -c 'sleep 4; setsid sleep 300 & sleep 300'"
use "$(pid wt-terminal)"
within 5 sc is-active --quiet wt-shell.scope
watch
check "the shell goes first too" within 2 is wt-shell.scope 10000
mark_check "and is marked too" within 3 marked wt-shell.scope
sleep 3
use "$(pid wt-window)"
mark_check "nothing it started keeps the mark" within 2 unmarked wt-shell.scope
check "or its place" within 2 free wt-shell.scope
sc stop wt-shell.scope wt-terminal 2>/dev/null

if command -v pw-cat pw-dump >/dev/null && pw-dump >/dev/null 2>&1; then
    echo "=== a program with sound"
    # Plays silence.
    start wt-call pw-cat -p --raw --format s16 --rate 48000 --channels 2 /dev/zero
    check "it goes first as well" within 7 is wt-call.service 10000
    mark_check "but has no mark" unmarked wt-call.service
    sc stop wt-call
fi

echo "=== the desktop ends"
within 3 on_fast wt-window.service
kill $desktop
check "whittle ends too" within 5 off
check "the share is back" within 5 is wt-window.service "[not set]"
mark_check "the mark is gone" unmarked wt-window.service
check "it may use every core" free wt-window.service
check "nothing is left behind" forgotten

if [ $failed = 0 ]; then echo "=== all passed"; else
    echo "=== FAILED"; cat "$lab/errors"; journalctl --user -u wt-watch --since -2min --no-pager | tail -30; fi
exit $failed
