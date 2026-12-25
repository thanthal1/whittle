#!/bin/bash
# Runs in the machine of tests/vm/disks.sh.
exec >/dev/ttyS0 2>&1
failed=0
modprobe -a virtio_scsi sd_mod xhci_pci usb_storage; udevadm settle; sleep 3; udevadm settle
near() { # what a disk may hold, against what it should. The kernel rounds
    local has; has=$(cat "$1/bdi/max_bytes")
    [ "$has" -gt $(($2 * 8 / 10)) ] && [ "$has" -lt $(($2 * 12 / 10)) ] && [ "$(cat "$1/bdi/strict_limit")" = 1 ]
}
free() { [ "$(cat "$1/bdi/strict_limit")" = 0 ] && [ "$(cat "$1/bdi/max_bytes")" -gt 60000000 ]; }
for disk in /sys/block/sd*; do
    name=$(cat "$disk/device/model" | xargs)
    case $name in
        turning) want="near $disk 33554432" ;;
        ssd) want="free $disk" ;;
        *) want="near $disk 16777216"; name="USB stick ($name)" ;;
    esac
    if $want; then echo "  ok    $name"; else echo "  FAIL  $name"; failed=1; fi
    echo "      $(cat "$disk/bdi/max_bytes") bytes, strict $(cat "$disk/bdi/strict_limit"), rotational $(cat "$disk/queue/rotational"), removable $(cat "$disk/removable")"
done
[ "$(ls -d /sys/block/sd* | wc -l)" = 3 ] || { echo "  FAIL  not all three disks are there"; failed=1; }
[ $failed != 0 ] || echo "=== passed"
echo o >/proc/sysrq-trigger
sleep 30
