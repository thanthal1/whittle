#!/bin/bash
# Checks `whittle focus` with real systemd units, a stand-in for the desktop, and programs
# of its own in a slice of their own, so nothing of yours is touched. Keeps a third of the
# processor busy for about 40 seconds. Needs a systemd user session and python.
set -uo pipefail
cd "$(dirname "$0")/.."
cargo build --release --quiet || exit 1
whittle=$PWD/target/release/whittle
lab=$(mktemp -d)
slice=whittletest.slice
failed=0
sc() { systemctl --user "$@"; }
cleanup() {
    sc stop "wt-*" "$slice" 2>/dev/null
    kill "$desktop" 2>/dev/null
    rm -rf "$lab"
}
trap cleanup EXIT

check() { # description, then a command that must succeed
    local what=$1; shift
    if "$@"; then echo "  ok    $what"; else echo "  FAIL  $what"; failed=1; fi
}
share() { sc show --property=CPUWeight --value "$1"; }
is() { [ "$(share "$1")" = "$2" ]; }
within() { # seconds, then a command
    local end=$((SECONDS + $1)); shift
    until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 0.05; done
}
places() { taskset -cp "$1" 2>/dev/null | sed 's/.*: //'; }
placed() { [ "$(places "$1")" = "$2" ]; }
not_placed() { ! placed "$@"; }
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
        -- "$whittle" --state "$lab" focus watch --slice "$slice"
}

start wt-window sleep 300
start wt-other bash "$lab/busy.sh"
start wt-weighted --property=CPUWeight=300 bash "$lab/busy.sh"
use "$(pid wt-window)"
python3 tests/focus/desktop.py "$lab" 2>"$lab/errors" & desktop=$!
within 5 test -S "$lab/niri.sock"
watch

echo "=== work in the background"
check "it is held back" within 6 is wt-other.service idle
check "so is one with a share of its own" within 6 is wt-weighted.service idle
check "the program in use is not" is wt-window.service "[not set]"
threads_of() { cat "/sys/fs/cgroup$(sc show --property=ControlGroup --value "$1")/cgroup.threads"; }
# Whether every thread in a unit may use every core, or none may.
free() { for t in $(threads_of "$1"); do placed "$t" "$all" || return 1; done; }
kept_off() { for t in $(threads_of "$1"); do not_placed "$t" "$all" || return 1; done; }
check "and leaves the fastest cores free" within 3 kept_off wt-other.service
check "the program in use may use every core" free wt-window.service
use 0; sleep 0.5
check "opening a menu changes nothing" is wt-other.service idle
use "$(pid wt-other)"
check "switching to it lets it go at once" within 1 is wt-other.service "[not set]"
sleep 3
check "and it may use every core again" within 1 free wt-other.service
check "it stays free while used" is wt-other.service "[not set]"
check "the other is still held back" is wt-weighted.service idle
use "$(pid wt-window)"
check "leaving it holds it back again" within 6 is wt-other.service idle

echo "=== a program that ends while held back"
sc stop wt-other
check "it is forgotten" within 4 bash -c "! grep -q wt-other '$lab/whittle-focus.json'"
check "watching goes on" on

echo "=== whittle is killed"
sc kill --signal=KILL wt-watch
check "what was held back may use every core" within 5 free wt-weighted.service
check "the share of its own is back" within 5 is wt-weighted.service 300
check "nothing is left behind" within 5 forgotten
sc stop wt-weighted

echo "=== a build in the terminal in use"
# The terminal starts a shell that is a program of its own, as kitty does.
start wt-terminal bash -c "systemd-run --user --quiet --scope --slice=$slice --unit=wt-shell nice bash '$lab/busy.sh'"
use "$(pid wt-terminal)"
within 5 sc is-active --quiet wt-shell.scope
watch
sleep 4
check "it is left alone" is wt-shell.scope "[not set]"
use "$(pid wt-window)"
check "until you turn to something else" within 6 is wt-shell.scope idle
sc stop wt-shell.scope wt-terminal 2>/dev/null

if command -v pw-cat pw-dump >/dev/null && pw-dump >/dev/null 2>&1; then
    echo "=== a program with sound"
    # Plays silence.
    start wt-call bash -c "bash '$lab/busy.sh' & exec pw-cat -p --raw --format s16 --rate 48000 --channels 2 /dev/zero"
    sleep 7
    check "it is left alone" is wt-call.service "[not set]"
    sc stop wt-call
fi

echo "=== the desktop ends"
start wt-last bash "$lab/busy.sh"
within 6 is wt-last.service idle
kill $desktop
check "whittle ends too" within 5 off
check "and lets go" within 5 is wt-last.service "[not set]"
check "nothing is left behind" forgotten

if [ $failed = 0 ]; then echo "=== all passed"; else
    echo "=== FAILED"; cat "$lab/errors"; journalctl --user -u wt-watch --since -2min --no-pager | tail -30; fi
exit $failed
