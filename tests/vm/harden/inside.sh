#!/bin/bash
# Runs in the machine of tests/vm/harden.sh, once for each start.
exec >/dev/ttyS0 2>&1
export HOME=/root
now=$(grep -o 'start=[a-z]*' /proc/cmdline); now=${now#start=}
failed=0
check() { # description, then a command that must succeed
    local what=$1; shift
    if "$@"; then echo "  ok    $what"; else echo "  FAIL  $what"; failed=1; fi
}
no() { ! "$@"; }
loaded() { [ -d "/sys/module/$1" ]; }
# Asks for a rare kind of socket as a user with no rights, as an attacker would.
ask() { setpriv --reuid=65534 --regid=65534 --clear-groups python3 -c "import socket; socket.socket($1)" 2>/dev/null; }
rds="21, socket.SOCK_SEQPACKET" sctp="2, socket.SOCK_STREAM, 132" can="29, socket.SOCK_RAW, 1"
within() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 0.1; done; }
said() { whittle harden status | grep -qE "$1"; }
plug() { echo "PLUG in a sound card"; }

echo "=== $now"
while [ "$(systemctl is-system-running)" = starting ]; do sleep 0.1; done
echo "      $(systemd-analyze | head -1); $(systemctl --failed --no-legend | wc -l) services failed"
case $now in
before)
    mkdir -p ~/.config/whittle
    whittle record >/dev/null
    check "nothing is blocked unless configured" no whittle harden on --now
    check "so any user can load a rare protocol" ask "$rds"
    check "which stays loaded" loaded rds
    modprobe -r rds
    echo 'harden = "software"' >~/.config/whittle/config.toml
    check "blocking can be turned on" whittle harden on --now
    check "it works at once" no ask "$rds"
    check "and the refusal is shown" said 'rds +1 time'
    ;;
on)
    check "the refusal holds after a restart" no ask "$rds"
    check "nothing was loaded" no loaded rds
    check "root is refused by name as well" no modprobe rds
    check "both are shown" said 'rds +2 times'
    check "nothing else was refused on the way" [ "$(whittle harden status | grep -cE 'times?$')" = 1 ]
    plug
    check "new hardware still works" within 10 loaded snd_usb_audio
    whittle harden allow net-pf-21 >/dev/null
    check "what is allowed loads at once" ask "$rds"
    ;;
bypassed)
    check "whittle=off lets anything load" ask "$sctp"
    check "which status tells" said 'Not this time'
    echo 'harden = "all"' >~/.config/whittle/config.toml
    check "the stricter level can be turned on" whittle harden on --now
    ;;
all)
    check "a rare protocol is refused again" no ask "$can"
    check "what was allowed still is" ask "$rds"
    plug
    check "new hardware is refused" within 10 said 'whose driver is blocked: snd_usb_audio$'
    check "and the log tells what it was a part of" said 'time, part of snd_usb_audio$'
    check "and has no driver" no loaded snd_usb_audio
    whittle harden status
    whittle harden off >/dev/null
    check "turning it off lets it load again" modprobe snd_usb_audio
    check "and leaves no file" [ ! -e /etc/modprobe.d/whittle.conf ]
    ;;
esac
[ $failed = 0 ] || { whittle harden status; lsmod; }
[ $failed != 0 ] || echo "=== passed"
sync
echo o >/proc/sysrq-trigger
sleep 60
