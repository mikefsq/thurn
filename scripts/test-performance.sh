#!/bin/sh
# Called by test-gui.sh --performance on a private desktop and bus.
set -eu
: "${XDG_RUNTIME_DIR:?}" "${DBUS_SESSION_BUS_ADDRESS:?}"
export GTK_A11Y=none THURN_KEYRING=0 DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
target=$(cargo metadata --locked --no-deps --format-version 1 | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
export THURN_TEST_BLITZ_BIN="$target/release/thurn"
tests="large_mailbox reader_and_windows"
if [ "${1:-}" = --soak ]; then tests=reader_and_windows; fi
set --
if [ -f .cargo/oauth.local.toml ]; then
    set -- --config .cargo/oauth.local.toml
fi
cargo "$@" build --locked --release -p thurn-gtk
for test in $tests; do
    THURN_HOME=$(mktemp -d "$XDG_RUNTIME_DIR/perf.XXXXXXXX")
    export THURN_HOME
    log="$THURN_HOME.test"
    cargo "$@" test --locked --release -p thurn-gtk --bin thurn "live::performance::$test" \
        -- --exact --ignored --nocapture >"$log" || { cat "$log"; exit 1; }
    cat "$log"
    grep -q 'test result: ok. 1 passed' "$log"
done
