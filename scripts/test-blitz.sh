#!/bin/sh
# Run through test-gui.sh for an isolated desktop.
set -eu
: "${XDG_RUNTIME_DIR:?}" "${DBUS_SESSION_BUS_ADDRESS:?}"
export GTK_A11Y=none THURN_KEYRING=0
export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
target=$(cargo metadata --locked --no-deps --format-version 1 | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
export THURN_TEST_BLITZ_BIN="$target/debug/thurn"
# --bin without -p keeps workspace feature set, so CI dependency cache matches.
set -- --locked --features thurn-app/test-support --bin thurn
export THURN_HOME="$(mktemp -d "$XDG_RUNTIME_DIR/blitz.XXXXXXXX")"
cargo build "$@"
log="$XDG_RUNTIME_DIR/blitz-test.log"
cargo test "$@" blitz::tests:: -- --ignored --test-threads=1 >"$log" || { cat "$log"; exit 1; }
cat "$log"
grep -q 'test result: ok. 2 passed' "$log"
