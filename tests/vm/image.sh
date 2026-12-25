#!/bin/bash
# Makes a disk with a small working system from this one's own packages, for the tests that
# need a whole systemd. Needs an Arch-based host with fakeroot.
#
# Usage: tests/vm/image.sh <disk to make> <size> <folder with files to add>
# It runs the file added as usr/lib/whittle-test once it has started.
set -euo pipefail
disk=$(realpath -m "$1") size=$2 add=$(realpath "$3")
cd "$(dirname "$0")/../.."
lab=$disk.parts
rm -rf "${lab:?}"
mkdir -p "$lab/root"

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
want = "filesystem systemd dbus-broker-units bash coreutils util-linux grep kmod kbd shadow procps-ng python".split()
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
units=etc/systemd/system
mkdir -p \$units/multi-user.target.wants
ln -sf /usr/lib/systemd/system/multi-user.target \$units/default.target
ln -sf /usr/lib/systemd/system/dbus-broker.service \$units/dbus.service
printf '[Unit]\nAfter=multi-user.target\n[Service]\nExecStart=/usr/lib/whittle-test\n' \
    >\$units/whittle-test.service
ln -sf ../whittle-test.service \$units/multi-user.target.wants/whittle-test.service
cp -r --preserve=mode,links --reflink=auto "$add/." .
cd "$PWD"
truncate -s "$size" "$disk"
mkfs.ext4 -qF -E lazy_itable_init=1 -d "$lab/root" "$disk"
FAKE
rm -rf "${lab:?}"
