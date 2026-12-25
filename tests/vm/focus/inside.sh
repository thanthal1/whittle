#!/bin/bash
# Runs in the machines of tests/vm/focus.sh.
exec >/dev/ttyS0 2>&1
job=$(grep -o 'job=[a-z]*' /proc/cmdline); job=${job#job=}
failed=0
check() { # description, then a command that must succeed
    local what=$1; shift
    if "$@"; then echo "  ok    $what"; else echo "  FAIL  $what"; failed=1; fi
}
systemctl start user@0.service
# Some kernels end a program rather than let it thrash, and that is not the question here.
echo 0 >/sys/kernel/mm/lru_gen/min_ttl_ms
export HOME=/root XDG_RUNTIME_DIR=/run/user/0 NIRI_SOCKET=/run/lab/niri.sock
sc() { systemctl --user "$@"; }
start() { local unit=$1; shift; systemd-run --user --quiet --collect --slice=app.slice --unit="$unit" "$@"; }
pid() { sc show --property=MainPID --value "$1"; }
group=/sys/fs/cgroup/user.slice/user-0.slice/user@0.service/app.slice
protected() { [ "$(cat "$1/memory.min")" -gt 200000000 ]; }
# Whether any process of a unit waits its turn.
waits() { ionice -p $(cat "$group/$1.service/cgroup.procs") 2>/dev/null | grep -q idle; }
moved() { local n; read -ra n </sys/block/vda/stat; echo $(((n[2] + n[6]) / 2048)); }
use() { echo "$1" >/run/lab/focused.new; mv /run/lab/focused.new /run/lab/focused; }

mkdir /run/lab; use 0
python3 /usr/lib/desktop.py /run/lab & until [ -S $NIRI_SOCKET ]; do sleep 0.1; done
if [ $job = idle ] || [ $job = guards ] || [ $job = schedulers ]; then
    if [ $job = schedulers ]; then . /usr/lib/schedulers.sh; else . /usr/lib/idle.sh; fi
    [ $failed != 0 ] || echo "=== all passed"
    echo o >/proc/sysrq-trigger; sleep 60
fi
start wt-idle sleep 1000
echo "      typical, 95% and worst wait in ms; and what the job got done, in MiB"
for setup in off on on off off on; do
    sync; echo 3 >/proc/sys/vm/drop_caches
    use "$(pid wt-idle)"
    if [ $setup = on ]; then whittle focus on >/dev/null || failed=1; fi
    echo 0 >/run/lab/visited
    if [ $job = disk ]; then start wt-job --property=WorkingDirectory=/data bash /usr/lib/disk-job
    else start wt-job whittle bench fill 800 /run/lab/visited; fi
    sleep 2
    before=$(moved)
    start wt-front --property=StandardOutput=truncate:/run/lab/out whittle bench used 10 256 /data/program
    use "$(pid wt-front)"
    begun=${EPOCHREALTIME/./}
    if [ $setup = on ]; then
        until protected $group/wt-front.service || [ $((${EPOCHREALTIME/./} - begun)) -gt 5000000 ]; do sleep 0.02; done
        echo "      protected after $(((${EPOCHREALTIME/./} - begun) / 1000)) ms, with $(($(cat $group/wt-front.service/memory.swap.current) >> 20)) MiB of it swapped out by then"
    fi
    while [ $((${EPOCHREALTIME/./} - begun)) -lt 6000000 ]; do sleep 0.1; done
    [ $setup = off ] || echo "      after 6 s $(($(cat $group/wt-front.service/memory.swap.current) >> 20)) MiB is swapped out; the job is $(ionice -p "$(pid wt-job)")"
    if [ $setup = on ]; then
        check "the program in use has its memory protected" protected $group/wt-front.service
        [ $job != disk ] || check "the job waits for the disk" waits wt-job
    fi
    while sc is-active --quiet wt-front; do sleep 0.2; done
    did=$(cat /run/lab/visited)
    [ $job != disk ] || did=$(($(moved) - before))
    echo "focus $setup: $(cat /run/lab/out); $did"
    if [ $setup = on ]; then
        whittle focus off >/dev/null || failed=1
        check "nothing is protected after it" [ "$(cat $group/memory.min)" = 0 ]
        [ $job != disk ] || check "and nobody waits" eval '! waits wt-job'
    fi
    check "the job was not ended" sc is-active --quiet wt-job
    sc kill --signal=KILL wt-job
    while sc is-active --quiet wt-job; do sleep 0.2; done
    rm -f /data/copy
done
[ $failed != 0 ] || echo "=== all passed"
echo o >/proc/sysrq-trigger
sleep 60
