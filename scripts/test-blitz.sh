#!/bin/sh
# Run through test-webkit.sh --blitz-tests for an isolated desktop.
set -eu
: "${XDG_RUNTIME_DIR:?}" "${DBUS_SESSION_BUS_ADDRESS:?}"
export GTK_A11Y=none THURN_KEYRING=0 WEBKIT_DISABLE_DMABUF_RENDERER=1
export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
target=$(cargo metadata --locked --no-deps --format-version 1 | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
export THURN_TEST_BLITZ_BIN="$target/debug/thurn"
for mode in both blitz; do
    set -- -p thurn-gui --locked --features blitz
    if [ "$mode" = blitz ]; then set -- "$@" --no-default-features; fi
    export THURN_HOME="$(mktemp -d "$XDG_RUNTIME_DIR/blitz.XXXXXXXX")"
    cargo build "$@"
    log="$XDG_RUNTIME_DIR/blitz-test.log"
    cargo test "$@" --bin thurn blitz::tests::live_reader_switch -- --exact --ignored >"$log" || { cat "$log"; exit 1; }
    cat "$log"
    grep -q 'test result: ok. 1 passed' "$log"
done
