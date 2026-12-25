#!/bin/bash
# Does `whittle focus` know which window is in use on real desktops? Starts each of them
# without a screen, in a sandbox, and opens and closes windows there. Nothing is installed:
# the first time it downloads about 200 MB of packages and unpacks 3 GB in target/lab.
# Needs an Arch-based host with fakeroot and bwrap. Takes about a minute after that.
#
# Usage: tests/desktops.sh [desktop...]
set -euo pipefail
cd "$(dirname "$0")/.."
lab=$PWD/target/lab/desktops
all=(sway labwc wayfire hyprland cosmic kwin gnome openbox xfwm4 marco muffin i3 no-systemd)
packages=(sway labwc wayfire hyprland cosmic-comp kwin gnome-shell openbox xfwm4 marco muffin i3-wm
    xorg-server-xvfb xorg-xwayland foot xterm python bash coreutils procps-ng dbus mesa ttf-dejavu)
if [ ! -e "$lab/ready" ]; then
    mkdir -p "$lab"/{root/var/lib/pacman,cache,nohooks}
    printf '[options]\nArchitecture = x86_64\n[core]\nInclude = /etc/pacman.d/mirrorlist\n[extra]\nInclude = /etc/pacman.d/mirrorlist\n' >"$lab/pacman.conf"
    fakeroot pacman --config "$lab/pacman.conf" --root "$lab/root" --dbpath "$lab/root/var/lib/pacman" \
        --cachedir "$lab/cache" --cachedir /var/cache/pacman/pkg --gpgdir /etc/pacman.d/gnupg \
        --logfile "$lab/log" --hookdir "$lab/nohooks" --noconfirm --noscriptlet -Sy --needed "${packages[@]}"
    bwrap --bind "$lab/root" / --dev /dev --proc /proc glib-compile-schemas /usr/share/glib-2.0/schemas
    # A program that is another one, for desktops that only tell a name.
    cp "$lab/root/usr/bin/foot" "$lab/root/usr/bin/otherterm"
    touch "$lab/ready"
fi
cargo build --release --quiet
[ $# -gt 0 ] || set -- "${all[@]}"
[ -e "$lab/file" ] || head -c 64M /dev/urandom >"$lab/file"
echo "me:x:$(id -u):$(id -g)::/home/me:/bin/bash" >"$lab/passwd"
one() {
    local desktop=$1 script=inside
    [ "$desktop" != no-systemd ] || script=no-systemd
    if timeout 60 bwrap --unshare-all --die-with-parent --ro-bind "$lab/root" / --dev /dev --proc /proc --ro-bind /sys /sys --ro-bind "$lab/passwd" /etc/passwd \
        --dev-bind-try /dev/dri /dev/dri --tmpfs /tmp --tmpfs /run --tmpfs /home --dir /home/me --dir /run/user --perms 0700 --dir /run/user/1 \
        --ro-bind target/release/whittle /tmp/whittle --ro-bind tests/desktops /tmp/desktops --ro-bind tests/focus/reader.py /tmp/reader.py --ro-bind "$lab/file" /tmp/file \
        --ro-bind data /tmp/data --clearenv --setenv PATH /usr/bin --setenv HOME /home/me \
        --setenv XDG_RUNTIME_DIR /run/user/1 --setenv LANG C.UTF-8 \
        dbus-run-session -- bash "/tmp/desktops/$script.sh" "$desktop" >"$lab/log-$desktop" 2>&1
    then grep -a '^RESULT' "$lab/log-$desktop" | sed 's/^RESULT/  ok   /'
    else grep -a '^RESULT' "$lab/log-$desktop" | sed 's/^RESULT/  FAIL /' || true
        echo "  FAIL  $desktop. See $lab/log-$desktop"; return 1; fi
}
failed=0 running=()
for desktop; do
    one "$desktop" & running+=($!)
    # Four at a time.
    [ ${#running[@]} -lt 4 ] || { wait "${running[0]}" || failed=1; running=("${running[@]:1}"); }
done
for pid in "${running[@]}"; do wait "$pid" || failed=1; done
exit $failed
