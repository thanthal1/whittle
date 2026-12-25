#!/bin/bash
# Runs one desktop in the sandbox of tests/desktops.sh.
desktop=$1
export XDG_CACHE_HOME=/tmp/cache
mkdir -p ~/.config
within() { local end=$((SECONDS + $1)); shift; until "$@"; do [ $SECONDS -lt $end ] || return 1; sleep 0.1; done; }
stop() { echo "$desktop: $*"
    if [ $desktop = gnome ]; then
        gsettings get org.gnome.shell enabled-extensions; gsettings get org.gnome.shell disable-user-extensions
        gdbus call --session -d org.gnome.Shell -o /org/gnome/Shell -m org.gnome.Shell.Extensions.GetExtensionInfo focus@whittle
        gdbus call --session -d org.gnome.Shell -o /org/gnome/Shell -m org.gnome.Shell.Extensions.GetExtensionErrors focus@whittle
    fi
    echo "--- who"; cat /tmp/who; ps axf; exit 1; }
outer=
socket() { for s in $XDG_RUNTIME_DIR/wayland-*; do [ -S "$s" ] && [ "${s##*/}" != "$outer" ] && export WAYLAND_DISPLAY=${s##*/} && return; done; return 1; }
export WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1
export XDG_CURRENT_DESKTOP=$desktop
# Some only run on a screen or in another desktop.
nest() {
    if [ "$1" = kwin ]; then kwin_wayland --virtual --no-lockscreen --width 1000 --height 800 &
    else echo 'output * resolution 1000x800' >/tmp/outer; WLR_RENDERER=gles2 sway -c /tmp/outer & fi
    within 10 socket || stop "nothing to run in"
    outer=$WAYLAND_DISPLAY; sleep 0.5
}
x=
case $desktop in
    sway) echo 'output * resolution 800x600' >/tmp/conf; sway -c /tmp/conf & ;;
    labwc) labwc & ;;
    wayfire) printf '[core]\nplugins = place foreign-toplevel\n' >/tmp/conf; WLR_RENDERER=gles2 wayfire -c /tmp/conf & ;;
    hyprland) nest kwin; printf 'monitor=,preferred,auto,1\n' >/tmp/conf; Hyprland -c /tmp/conf & ;;
    cosmic) nest sway; COSMIC_BACKEND=winit cosmic-comp & ;;
    kwin) kwin_wayland --virtual --no-lockscreen & ;;
    gnome) mkdir -p /run/dbus; dbus-daemon --session --nofork --address=unix:path=/run/dbus/system_bus_socket &
        within 5 test -S /run/dbus/system_bus_socket
        /tmp/whittle focus gnome || stop "the extension could not be added"
        XDG_CURRENT_DESKTOP=GNOME gnome-shell --headless --virtual-monitor 800x600 & ;;
    *) x=1; export XDG_SESSION_TYPE=x11; Xvfb :7 -screen 0 800x600x24 & export DISPLAY=:7; within 10 test -e /tmp/.X11-unix/X7 || stop "no X"
        case $desktop in i3) echo 'font pango:monospace 8' >/tmp/conf; i3 -c /tmp/conf & ;; *) "$desktop" & ;; esac
        sleep 1 ;;
esac
if [ -z "$x" ]; then
    [ -z "$outer" ] || sleep 1
    within 20 socket || stop "did not start"
    sleep 1.5
    [ $desktop != sway ] || export SWAYSOCK=$(echo $XDG_RUNTIME_DIR/sway-ipc.*)
    [ -z "$outer" ] || unset SWAYSOCK
    [ $desktop != hyprland ] || export HYPRLAND_INSTANCE_SIGNATURE=$(ls $XDG_RUNTIME_DIR/hypr | head -1)
    one() { exec foot --app-id=foot sleep 100; }
    other() { exec otherterm --app-id=otherterm sleep 100; }
else
    one() { exec xterm -e sleep 100; }
    other() { exec xterm -e sleep 101; }
fi
/tmp/whittle focus who >/tmp/who 2>&1 & who=$!
last() { [ "$(tail -n1 /tmp/who)" = "$1" ]; }
name() { cat /proc/$1/comm; }
(one) & a=$!
sleep 1; first="$(name $a) ($a)"
within 8 last "$first" || stop "the first window was not seen: $first"
(other) & b=$!
sleep 1; second="$(name $b) ($b)"
# GNOME does not turn to a window that nobody clicked for, so there the first one closes.
if [ $desktop = gnome ]; then left=$a; else left=$b; within 8 last "$second" || stop "the second window was not seen: $second"; fi
kill $left
[ $left = $b ] || first=$second
within 8 last "$first" || stop "turning to the other was not seen"
echo "RESULT $desktop, asked through $(head -n1 /tmp/who | cut -d' ' -f2-)"
kill $who
