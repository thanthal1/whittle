#!/bin/bash
# Runs in the test machine. Named whittle-* there, so it is never frozen itself.
# "KEYS ..." asks the host to press keys.
exec >/dev/ttyS0 2>&1
frozen_kinds="desktop docker-box machine-box app"
failed=0

screen() { cat /sys/class/tty/tty0/active; }
count() { cat "/run/count/$1" 2>/dev/null || echo 0; }
check() { # description, then a command that must succeed
    local what=$1; shift
    if "$@"; then echo "  ok    $what"; else echo "  FAIL  $what"; failed=1; fi
}
moving() { local a; a=$(count "$1"); sleep 0.5; [ "$(count "$1")" != "$a" ]; }
still() { ! moving "$1"; }
wait_for() { # seconds, then a command
    local end=$((SECONDS + $1)); shift
    until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 0.1; done
}
entered() { grep -qs 'frozen 1' /sys/fs/cgroup/user.slice/cgroup.events; }
finished() { [ -e /run/status ]; }
begin() { rm -f /run/status; echo "$1" >/run/command.new; mv /run/command.new /run/command; }
# The user's systemd has its name on the message bus. Without it nothing can start a program
# that way, such as a file picker, and nothing says why.
on_the_bus() { [ "$(busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus NameHasOwner s org.freedesktop.systemd1)" = "b true" ]; }
normal() { # expected exit status
    check "it finished" wait_for "${2:-30}" finished
    for kind in $frozen_kinds; do check "$kind runs again" moving "$kind"; done
    check "the desktop has the screen back" [ "$(screen)" = tty1 ]
    check "exit status is $1" [ "$(cat /run/status)" = "$1" ]
    check "nothing is left in /run" [ ! -e /run/whittle-quiet ]
    check "programs can still be started over the message bus" wait_for 5 on_the_bus
}

mkdir -p /run/count
counter() { echo "i=0; while :; do i=\$((i+1)); echo \$i >/run/count/$1; sleep 0.02; done"; }
systemd-run -q --scope --unit=docker-box sh -c "$(counter docker-box)" &
systemd-run -q --scope --slice=machine.slice --unit=machine-box sh -c "$(counter machine-box)" &
systemd-run -q --unit=app sh -c "$(counter app)"
systemd-run -q --unit=thermald sh -c "$(counter thermald)"
export XDG_RUNTIME_DIR=/run/user/0
systemctl start user@0.service
echo; echo "=== before"
check "the message bus knows the user's systemd" wait_for 10 on_the_bus
check "the desktop is up" wait_for 30 moving desktop
for kind in $frozen_kinds thermald; do check "$kind runs" moving "$kind"; done

if grep -q tests=1 /proc/cmdline; then
echo "=== a command that works"
begin "whittle quiet -- sh -c 'echo hello; sleep 6'"
check "it entered" wait_for 20 entered; sleep 1
for kind in $frozen_kinds; do check "$kind is frozen" still "$kind"; done
check "fan control still runs" moving thermald
check "a text screen shows" [ "$(screen)" = tty8 ]
normal 0
check "output reached the terminal" grep -q hello /run/output

echo "=== a change of settings, compared"
before=$(cat /proc/sys/vm/page-cluster)
cat >/run/command.new <<END
whittle quiet -- whittle bench ab start --rounds 2 --a 'v=$before; sysctl -q vm.page-cluster=\$v' --b 'sysctl -q vm.page-cluster=1; cat /proc/sys/vm/page-cluster >>/run/tried'
END
rm -f /run/status; mv /run/command.new /run/command
normal 0 60
check "the other setting was tried" grep -qx 1 /run/tried
check "the first setting is back" [ "$(cat /proc/sys/vm/page-cluster)" = "$before" ]

echo "=== a command run as whoever asked"
begin "cd /usr/share && SUDO_UID=65534 SUDO_GID=65534 whittle quiet --as-me -- sh -c 'id -u; pwd; echo x >/run/mine'"
normal 1
check "it ran as them" grep -qx 65534 /run/output
check "it ran in their folder" grep -qx /usr/share /run/output
check "it could not write where only root may" [ ! -e /run/mine ]

echo "=== a command that fails"
begin "whittle quiet -- false"; normal 1

echo "=== whittle itself is killed"
begin "whittle quiet -- sleep 100"; wait_for 20 entered; sleep 1
systemctl kill --signal=KILL whittle-quiet; normal 1

echo "=== the benchmark"
begin "whittle quiet -- whittle bench check --rounds 3 memory start"; normal 0 90
grep -v ' round ' /run/output
else
echo "=== Ctrl-C"
begin "whittle quiet -- sleep 100"; wait_for 20 entered; sleep 4
echo "KEYS ctrl-c"; normal 1

echo "=== a shell, left with exit"
begin "whittle quiet --shell"; wait_for 20 entered; sleep 4
echo "KEYS t o u c h spc slash r u n slash t y p e d ret e x i t ret"; normal 0
check "the typed command ran" [ -e /run/typed ]

echo "=== a desktop that keeps the screen"
touch /run/stubborn; begin "whittle quiet -- true"; normal 1
rm /run/stubborn

echo "=== the time limit"
begin "whittle quiet --limit 1 -- sleep 300"; wait_for 20 entered
normal 1 90
check "it says so" grep -q 'time limit of 1 minutes' /run/output
fi

[ $failed = 0 ] && echo "=== all passed" || { echo "=== FAILED"; cat /run/output; journalctl -b -u whittle-quiet --no-pager | tail -30; }
systemctl poweroff
