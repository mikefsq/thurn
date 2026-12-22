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
case "${1:-}" in
    ""|--blitz-tests) exec_test="sh scripts/test-blitz.sh" ;;
    --gtk-tests|--gtk-smoke) exec_test="/usr/bin/python3 -I -u scripts/e2e_background.py $1" ;;
    --gtk-case)
        # The Debian image receives a single prebuilt test executable.
        THURN_HOME=$(mktemp -d "$XDG_RUNTIME_DIR/profile.XXXXXXXX")
        export THURN_HOME
        exec_test="/gtk-test --ignored --exact ${2:?missing GTK test name}" ;;
    --soak) export THURN_SOAK_CYCLES="${THURN_SOAK_CYCLES:-100}"
        exec_test="sh scripts/test-performance.sh --soak" ;;
    --performance) exec_test="sh scripts/test-performance.sh" ;;
    *) exit 2 ;;
esac
if command -v weston >/dev/null; then
    # Headless Weston has no input seat for popup grabs or the clipboard.
    # Give Weston a virtual X display for the GTK suite. Thurn stays on Wayland.
    case "${1:-}" in
        # Leave room for the 1440×900 window tests and compositor decorations.
        --gtk-*) set -- xvfb-run -a -s "-screen 0 1920x1200x24 -nolisten tcp" ;;
        *) set -- ;;
    esac
    dbus-run-session --config-file="$XDG_RUNTIME_DIR/bus.conf" -- "$@" sh -ec '
        if [ -n "${DISPLAY:-}" ]; then
            weston --backend=x11 --width=1800 --height=1120 --renderer=pixman --socket=thurn-test --idle-time=0 &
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
        if [ "$1" = /gtk-test ]; then export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"; fi
        "$@"
    ' sh $exec_test
else
    # KWin does not forward the session exit code.
    cat >"$XDG_RUNTIME_DIR/run" <<EOF
#!/bin/sh
$exec_test && touch "$XDG_RUNTIME_DIR/passed"
EOF
    chmod 700 "$XDG_RUNTIME_DIR/run"
    dbus-run-session --config-file="$XDG_RUNTIME_DIR/bus.conf" -- kwin_wayland --virtual --width 1920 --height 1200 --no-lockscreen --socket thurn-test --exit-with-session "$XDG_RUNTIME_DIR/run"
    test -e "$XDG_RUNTIME_DIR/passed"
fi
