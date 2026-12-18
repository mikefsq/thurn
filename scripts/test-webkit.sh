#!/bin/sh
# Never run the security test in the user's desktop session.
set -eu
cd "$(dirname "$0")/.."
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
exec_test='python3 -I -u scripts/e2e_webkit_sandbox.py'
if command -v weston >/dev/null; then
    dbus-run-session --config-file="$XDG_RUNTIME_DIR/bus.conf" -- sh -ec '
        weston --backend=headless --socket=thurn-test --idle-time=0 &
        pid=$!
        trap "kill $pid || true" EXIT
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
