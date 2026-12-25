# Read by inside.sh. Loads other processor schedulers beneath a running `whittle focus`.
# Without the file nothing has a share of its own there, which is the usual 100.
weight() { cat $group/wt-front.service/cpu.weight 2>/dev/null || echo 100; }
mark() { python3 -c 'import ctypes, sys
mark = ctypes.c_ulong()
failed = ctypes.CDLL(None).prctl(62, 0, int(sys.argv[1]), 0, ctypes.byref(mark))
print("none" if failed else mark.value)' "$(pid wt-front)"; }
settled() { # share, and marked or 0. Gives it some seconds
    local begun=${EPOCHREALTIME/./}
    until [ "$(weight)" = $1 ] && { [ $2 = 0 ] && [ "$(mark)" = 0 ] || { [ $2 = marked ] && [ "$(mark)" -gt 0 ]; }; }; do
        [ $((${EPOCHREALTIME/./} - begun)) -lt 6000000 ] || { echo "      share $(weight), mark $(mark)"; return 1; }
        sleep 0.2
    done
    # And it stays that way.
    sleep 1; [ "$(weight)" = $1 ]
}
load() {
    LD_LIBRARY_PATH=/usr/lib/scx/lib /usr/lib/scx/$1 >/run/lab/said 2>&1 & scheduler=$!
    for i in $(seq 300); do [ "$(cat /sys/kernel/sched_ext/state)" != enabled ] || break; sleep 0.1; done
    check "$1 is loaded" [ "$(cat /sys/kernel/sched_ext/state)" = enabled ]
}
unload() { kill -INT $scheduler; wait $scheduler 2>/dev/null; }
says() { whittle focus status | tee /run/lab/status | grep -q "$1" || { cat /run/lab/status; return 1; }; }

# So that it does not depend on how fast this machine is.
mkdir -p /root/.config/whittle; echo 'own_core = "always"' >/root/.config/whittle/config.toml
start wt-job sh -c 'for i in 1 2 3 4; do while :; do :; done & done; wait'
start wt-front sleep 1000
whittle focus on >/dev/null || failed=1
use "$(pid wt-front)"
check "with the kernel's own: the share, and a core to itself" settled 10000 marked
load scx_flash
check "with scx_flash: only the share" settled 10000 0
check "and it says so" says "flash is loaded, so only the share"
unload
check "without it: both again" settled 10000 marked
load scx_lavd
check "with scx_lavd: neither" settled 100 0
check "and it says so" says "lavd is loaded, so the processor is left to it"
check "its memory is still protected" protected $group/wt-front.service
whittle focus off >/dev/null || failed=1
whittle focus on >/dev/null || failed=1
check "the same when it was loaded first" settled 100 0
unload
check "without it: both again" settled 10000 marked
whittle focus off >/dev/null || failed=1
check "nothing is left after it" settled 100 0
