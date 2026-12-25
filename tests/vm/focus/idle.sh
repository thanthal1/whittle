#!/bin/bash
# The jobs `idle` and `guards` of tests/vm/focus.sh. Read by inside.sh.
swapoff -a
for m in /usr/lib/zram/*.ko; do insmod $m; done
echo 1G >/sys/block/zram0/disksize; mkswap /dev/zram0 >/dev/null
echo 0 >/proc/sys/vm/page-cluster
swap_in() { echo $(($(cat $group/$1.service/memory.swap.current) >> 20)); }
said() { journalctl -b -o cat --no-pager | grep -q "$1"; }
within() { local end=$((SECONDS + $1 + 1)); shift; until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 0.2; done; }
watch_from() { start wt-watch --setenv=NIRI_SOCKET=$NIRI_SOCKET whittle focus watch --put-away-after 3; }
ends() { while sc is-active --quiet "$1"; do sleep 0.1; done; }
over() { [ "$(swap_in "$1")" -ge "$2" ]; }

if [ $job = idle ]; then
    swapon /dev/zram0
    for setup in off on on off; do
        sync; echo 3 >/proc/sys/vm/drop_caches; rm -f /run/lab/wake
        [ $setup = off ] || watch_from
        start wt-left --property=StandardOutput=truncate:/run/lab/left whittle bench idle 400 /run/lab/wake
        use "$(pid wt-left)"; sleep 2
        start wt-front --property=StandardOutput=truncate:/run/lab/out whittle bench used 18 150 /data/program
        use "$(pid wt-front)"; sleep 14
        away=$(swap_in wt-left) front=$(swap_in wt-front)
        if [ $setup = on ]; then
            check "the program left has given memory" [ "$away" -ge 50 ]
            check "but no more than three quarters of it" [ "$away" -le 310 ]
            check "and the one in use has kept its own" [ "$front" -le 15 ]
        fi
        opened=$(systemd-run --user --quiet --collect --slice=app.slice --unit=wt-new --pipe --wait whittle bench launch 350 /data/program)
        ends wt-front
        use "$(pid wt-left)"; echo >/run/lab/wake; ends wt-left
        echo "focus $setup: opening $opened, coming back $(cat /run/lab/left), in use $(cat /run/lab/out); put away before $away MiB"
        sc stop wt-watch 2>/dev/null
    done
else
    start wt-disk sleep 1000
    swapon /dev/vdb
    watch_from
    start wt-left whittle bench idle 500 /run/lab/wake; use "$(pid wt-left)"; sleep 2
    use "$(pid wt-disk)"
    start wt-more whittle bench idle 180 /run/lab/wake; sleep 12
    check "nothing is put away where swap is on a disk" [ "$(swap_in wt-left)" -le 100 ]
    ! said "put away" || check "and it does not say so" false
    swapon -p 100 /dev/zram0; sleep 8
    ! said "put away" || check "nor where some of it is" false
    sc stop wt-left wt-more; swapoff /dev/vdb
    echo "=== one that works on"
    start wt-works whittle bench used 100 300 /data/program; use "$(pid wt-works)"; sleep 4
    start wt-more whittle bench idle 250 /run/lab/wake; sleep 1
    use "$(pid wt-disk)"
    check "a program left is put away" within 15 said "put away .* of whittle"
    check "until it proves to be working" within 40 said "whittle still uses its memory"
    before=$(journalctl -b -o cat --no-pager | grep -c "of whittle"); sleep 9
    check "and is then left alone" [ "$(journalctl -b -o cat --no-pager | grep -c "of whittle")" = "$before" ]
    use "$(pid wt-works)"; sleep 1; use "$(pid wt-disk)"
    check "watching goes on" sc is-active --quiet wt-watch
fi
journalctl -b -o cat --no-pager | grep -E 'put away|still uses|Going on' | sed 's/^/      /' | tail -12
