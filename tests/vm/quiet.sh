#!/bin/bash
# Tests `whittle quiet` in a throwaway virtual machine, because a mistake in it could
# leave a real one frozen. The machine is made from this system's own packages, so this
# needs an Arch-based host with qemu, fakeroot, socat and kbd. Takes about two minutes.
set -euo pipefail
cd "$(dirname "$0")/../.."
lab=target/lab/quiet-vm
rm -rf "$lab"
mkdir -p "$lab/root"
cargo build --release --quiet

# Every file of these packages and what they depend on.
python3 -I - >"$lab/files" <<'PY'
import os, pathlib, re
packages, provides = {}, {}
for desc in pathlib.Path("/var/lib/pacman/local").glob("*/desc"):
    fields = dict(re.findall(r"%(\w+)%\n(.*?)(?:\n\n|\Z)", desc.read_text(), re.S))
    bare = lambda key: [re.split("[<>=]", d)[0] for d in fields.get(key, "").split("\n") if d]
    packages[fields["NAME"]] = (desc.with_name("files"), bare("DEPENDS"))
    for p in bare("PROVIDES"):
        provides.setdefault(p, fields["NAME"])
want = "filesystem systemd dbus-broker-units bash coreutils util-linux grep kbd shadow procps-ng python".split()
seen = set()
while want:
    p = want.pop()
    p = p if p in packages else provides.get(p)
    if p and p not in seen:
        seen.add(p)
        want += packages[p][1]
skip = re.compile(r"usr/(include|share/(doc|man|locale|info|gtk-doc|i18n))/|usr/lib/python[^/]*/test/")
skip_etc = {"etc/fstab", "etc/passwd", "etc/group", "etc/shadow", "etc/gshadow", "etc/crypttab"}
for p in sorted(seen):
    for f in packages[p][0].read_text().split("%BACKUP%")[0].split("\n")[1:]:
        if f and not skip.match(f) and f not in skip_etc and os.access("/" + f, os.R_OK):
            print(f)
PY

fakeroot bash -euo pipefail <<FAKE
tar -C / --no-recursion -T "$lab/files" -cf - 2>/dev/null | tar -C "$lab/root" -xf -
cd "$lab/root"
chmod 755 . && mkdir -p dev proc sys run tmp root && chmod 1777 tmp
echo 'root::0:0:root:/root:/bin/bash' >etc/passwd
echo 'root:x:0:' >etc/group
echo 'root::1::::::' >etc/shadow
systemd-sysusers --root="\$PWD" >/dev/null 2>&1 || true
systemd-id128 new >etc/machine-id
echo '/dev/vdb none swap defaults 0 0' >etc/fstab
install -Dm755 "$PWD/target/release/whittle" usr/bin/whittle
install -Dm755 "$PWD/tests/vm/quiet/inside.sh" usr/lib/whittle-test
install -Dm644 "$PWD/tests/vm/quiet/desktop.py" usr/lib/desktop.py
units=etc/systemd/system
mkdir -p \$units/multi-user.target.wants \$units/getty.target.wants \$units/getty@tty1.service.d
ln -sf /usr/lib/systemd/system/multi-user.target \$units/default.target
ln -sf /usr/lib/systemd/system/dbus-broker.service \$units/dbus.service
ln -sf /usr/lib/systemd/system/getty@.service \$units/getty.target.wants/getty@tty1.service
printf '[Service]\nExecStart=\nExecStart=-/usr/bin/agetty --autologin root --noclear %%I linux\n' \
    >\$units/getty@tty1.service.d/login.conf
echo '[ "\$(tty)" = /dev/tty1 ] && mkdir -p /run/count && exec python3 /usr/lib/desktop.py 2>/run/desktop.log' >root/.bash_profile
printf '[Unit]\nAfter=multi-user.target\n[Service]\nExecStart=/usr/lib/whittle-test\n' \
    >\$units/whittle-test.service
ln -sf ../whittle-test.service \$units/multi-user.target.wants/whittle-test.service
cd "$PWD"
truncate -s 2G "$lab/disk"
mkfs.ext4 -q -E lazy_itable_init=1 -d "$lab/root" "$lab/disk"
FAKE
rm -rf "$lab/root"
truncate -s 1G "$lab/swap"
mkswap -q "$lab/swap"

accel=(-cpu max)
[ -w /dev/kvm ] && accel=(-enable-kvm -cpu host)

# Boot one machine on a throwaway view of the disk, and run one half of the tests.
machine() {
    local log=$lab/log-$1 monitor=$lab/monitor-$1 pid
    : >"$log"
    timeout 240 qemu-system-x86_64 "${accel[@]}" -m 1024 -smp 2 -no-reboot -nic none -display none -vga std \
        -kernel "/usr/lib/modules/$(uname -r)/vmlinuz" \
        -append "root=/dev/vda rw init=/usr/lib/systemd/systemd console=tty0 console=ttyS0 loglevel=4 panic=-1 systemd.show_status=0 systemd.mask=serial-getty@ttyS0.service tests=$1" \
        -drive "file=$lab/disk,format=raw,if=virtio,snapshot=on" \
        -drive "file=$lab/swap,format=raw,if=virtio,snapshot=on" \
        -serial "file:$log" -monitor "unix:$monitor,server,nowait" &
    pid=$!
    trap "kill $pid 2>/dev/null || true" EXIT
    (sleep 45; grep -q '=== before' "$log" || { echo "Did not start. See $log" >&2; kill $pid; }) &
    # Press the keys the machine asks for.
    tail -n +1 -f --pid=$pid "$log" | while IFS= read -r line; do
        line=${line%$'\r'}
        [[ $line == KEYS* ]] || continue
        for key in ${line#KEYS }; do
            echo "sendkey $key" | socat - "unix-connect:$monitor" >/dev/null; sleep 0.2
        done
    done
    grep -q '^=== all passed' "$log"
}
machine 1 & first=$!
machine 2 & second=$!
failed=0
wait $first || failed=1
wait $second || failed=1
for log in "$lab"/log-{1,2}; do
    tr -d '\r' <"$log" | sed -n '/=== before/,$p' | grep -v '^KEYS'
done
[ $failed = 0 ] || { echo "Failed. See $lab" >&2; exit 1; }
