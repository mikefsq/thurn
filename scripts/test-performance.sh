#!/bin/sh
# Speed and memory of the Slint app on Linux. No desktop needed, frames go to memory.
#   scripts/test-performance.sh          large mailbox, reader and windows
#   scripts/test-performance.sh --soak   open and close windows THURN_SOAK_CYCLES times (100)
set -eu
cd "$(dirname "$0")/.."
export THURN_KEYRING=0
target=$(cargo metadata --locked --no-deps --format-version 1 | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
export THURN_TEST_BLITZ_BIN="$target/release/thurn-slint"
tests="mail::list::performance::large_mailbox mail::reader::performance::reader_and_windows"
case "${1:-}" in
    "") ;;
    --soak) tests=mail::reader::performance::reader_and_windows
        export THURN_SOAK_CYCLES="${THURN_SOAK_CYCLES:-100}" ;;
    *) exit 2 ;;
esac
log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo build --locked --release --bin thurn-slint
for test in $tests; do
    cargo test --locked --release --workspace --features thurn-app/test-support --bin thurn-slint "$test" \
        -- --exact --ignored --nocapture >"$log" 2>&1 || { cat "$log"; exit 1; }
    cat "$log"
    grep -q 'test result: ok. 1 passed' "$log"
done
