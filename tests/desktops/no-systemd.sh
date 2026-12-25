#!/bin/bash
# `whittle focus` where there is no systemd. Runs in the sandbox of tests/desktops.sh.
within() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 0.1; done; }
failed=0
check() { local what=$1; shift; if "$@"; then echo "RESULT without systemd: $what"; else echo "RESULT without systemd: NOT $what"; failed=1; fi; }
usual() { [ "$(ionice -p "$1")" = "none: prio 0" ]; }
waits() { [ "$(ionice -p "$1")" = idle ]; }
no() { ! "$@"; }
w=/tmp/whittle
WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 sway -c /dev/null &
within 10 test -S $XDG_RUNTIME_DIR/wayland-1; sleep 0.5
export WAYLAND_DISPLAY=wayland-1 SWAYSOCK=$(echo $XDG_RUNTIME_DIR/sway-ipc.*)
foot sleep 100 & window=$!
sleep 1
$w focus on; $w focus status
check "it knows what is in use" eval '$w focus status | while read -r l; do [[ $l == *"In use: foot"* ]] && exit 9; done; [ $? = 9 ]'
python3 /tmp/reader.py /tmp/file & reader=$!
check "one that uses the disk a lot waits its turn" within 5 waits $reader
check "and the program in use does not" usual $window
$w focus off
check "nothing is left after it is turned off" usual $reader
$w focus on
within 5 waits $reader
for p in /proc/[0-9]*; do [[ $(tr '\0' ' ' <$p/cmdline 2>/dev/null) == "$w focus watch " ]] && kill -KILL ${p#/proc/}; done
check "or after it is killed" within 5 usual $reader
check "and it is off then" eval '[[ $($w focus status) == Off* ]]'
kill $reader
exit $failed
