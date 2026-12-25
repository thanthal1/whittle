#!/bin/bash
# Runs a test in a user session of its own, with its own service manager, so that it still
# works while `whittle quiet` has frozen yours:
#
#   sudo ~/.local/bin/whittle quiet --limit 15 -- "$PWD/tests/own-session.sh" tests/focus-speed.sh
#
# Without root it starts beside your session instead, to try it out.
#
# Usage: tests/own-session.sh <command> [argument...]
set -euo pipefail
cd "$(dirname "$0")/.."
who=$(stat -c %u .)
unit=whittletest-session
runtime=$(mktemp -d)
if [ "$(id -u)" = 0 ]; then
    chown "$who" "$runtime"
    manager=(--uid="$who" --slice=whittle.slice)
    # It must not outlive the quiet state.
    if systemctl is-active --quiet whittle-quiet; then manager+=(--property=BindsTo=whittle-quiet.service); fi
    as=(setpriv --reuid="$who" --regid="$(stat -c %g .)" --init-groups --)
else
    manager=(--user)
    as=()
fi
ctl=(systemctl); [ "$(id -u)" = 0 ] || ctl+=(--user)
cleanup() { "${ctl[@]}" stop "$unit" 2>/dev/null || true; chmod -R u+rwX "$runtime"; rm -rf "$runtime"; }
trap cleanup EXIT
home=$(getent passwd "$who" | cut -d: -f6)

# A second sound service would take the sound card from yours, and leave it silent.
mkdir -p "$runtime/systemd/user"
for sound in pipewire.service pipewire.socket pipewire-pulse.service pipewire-pulse.socket wireplumber.service pulseaudio.service pulseaudio.socket; do
    ln -s /dev/null "$runtime/systemd/user/$sound"
done
[ "$(id -u)" != 0 ] || chown -hR "$who" "$runtime"  # -h: the links, not what they point to

# Only the message bus is started, not what usually starts at login.
systemd-run --quiet --collect "${manager[@]}" --unit="$unit" --property=Delegate=yes \
    --setenv=XDG_RUNTIME_DIR="$runtime" --setenv=DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime/bus" \
    --setenv=HOME="$home" \
    -- /usr/lib/systemd/systemd --user --unit=dbus.socket
within=(env DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime/bus" XDG_RUNTIME_DIR="$runtime" HOME="$home" PATH="$home/.cargo/bin:$home/.local/bin:/usr/local/bin:/usr/bin")
for _ in $(seq 100); do [ -S "$runtime/bus" ] && break; sleep 0.1; done
[ -S "$runtime/bus" ] || { echo "The test's own session did not start." >&2; exit 1; }
"${as[@]}" "${within[@]}" systemd-run --user --quiet --collect --wait --pipe --working-directory="$PWD" \
    --setenv=PATH="$home/.cargo/bin:$home/.local/bin:/usr/local/bin:/usr/bin" --setenv=SHOW="${SHOW:-}" -- "$@"
