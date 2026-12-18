#!/bin/sh
# Never run the security test in the user's desktop session.
set -eu
cd "$(dirname "$0")/.."
# The network probe listens on WebKit's proxy port 9. Without root or a lowered
# net.ipv4.ip_unprivileged_port_start, run in a private network namespace where
# that port is unprivileged, then map back to the calling user.
if [ -z "${1:-}" ] && [ "$(id -u)" != 0 ] && [ "$(cat /proc/sys/net/ipv4/ip_unprivileged_port_start)" -gt 9 ]; then
    exec unshare --user --map-root-user --net sh -ec '
        ip link set lo up
        echo 9 >/proc/sys/net/ipv4/ip_unprivileged_port_start
        exec unshare --user --map-user="$1" --map-group="$2" -- env CARGO_NET_OFFLINE=true "$3"
    ' sh "$(id -u)" "$(id -g)" "$(pwd)/scripts/test-webkit.sh"
fi
XDG_RUNTIME_DIR=$(mktemp -d)
export XDG_RUNTIME_DIR GDK_BACKEND=wayland GSK_RENDERER=cairo
trap 'rm -rf "$XDG_RUNTIME_DIR"' EXIT
unset WAYLAND_DISPLAY DISPLAY SESSION_MANAGER DBUS_SESSION_BUS_ADDRESS
export XDG_CONFIG_HOME="$XDG_RUNTIME_DIR/config" XDG_CACHE_HOME="$XDG_RUNTIME_DIR/cache" XDG_STATE_HOME="$XDG_RUNTIME_DIR/state"
# No service activation on this bus (in particular no desktop portals).
cat >"$XDG_RUNTIME_DIR/bus.conf" <<'EOF'
<busconfig>
  <type>session</type><listen>unix:tmpdir=/tmp</listen>
  <policy context="default">
    <allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/>
  </policy>
</busconfig>
EOF
case "${1:-}" in
    "") exec_test='python3 -I -u scripts/e2e_webkit_sandbox.py' ;;
    --gtk-tests) exec_test='/usr/bin/python3 -I -u scripts/e2e_background.py --gtk-tests' ;;
    --blitz-tests) exec_test="sh scripts/test-blitz.sh" ;;
    *) exit 2 ;;
esac
if command -v weston >/dev/null; then
    # Headless Weston has no input seat for popup grabs or the clipboard.
    # Give Weston a virtual X display for the GTK suite. Thurn stays on Wayland.
    if [ "${1:-}" = --gtk-tests ]; then
        set -- xvfb-run -a
    else
        set --
    fi
    dbus-run-session --config-file="$XDG_RUNTIME_DIR/bus.conf" -- "$@" sh -ec '
        if [ -n "${DISPLAY:-}" ]; then
            weston --backend=x11 --renderer=pixman --socket=thurn-test --idle-time=0 &
        else
            weston --backend=headless --socket=thurn-test --idle-time=0 &
        fi
        pid=$!
        trap "kill $pid || true" EXIT
        unset DISPLAY XAUTHORITY
        export WAYLAND_DISPLAY=thurn-test
        for n in $(seq 100); do
            kill -0 "$pid"
            [ ! -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ] || break
            sleep .1
        done
        test -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
        "$@"
    ' sh $exec_test
else
    # KWin does not forward the session exit code.
    cat >"$XDG_RUNTIME_DIR/run" <<EOF
#!/bin/sh
$exec_test && touch "$XDG_RUNTIME_DIR/passed"
EOF
    chmod 700 "$XDG_RUNTIME_DIR/run"
    dbus-run-session --config-file="$XDG_RUNTIME_DIR/bus.conf" -- kwin_wayland --virtual --socket thurn-test --exit-with-session "$XDG_RUNTIME_DIR/run"
    test -e "$XDG_RUNTIME_DIR/passed"
fi
