#!/bin/sh
# Each process reads its local time zone at startup.
set -eu
cd "$(dirname "$0")/.."
export THURN_KEYRING=0
for TZ in UTC America/New_York Europe/Berlin; do
    export TZ
    echo "Calendar tests in $TZ"
    if [ "${1:-}" = --binaries ]; then
        # MSYS2 already has the exact core and CLI test executables.
        "$2" calendar --quiet
        "$3" calendar --quiet
    else
        # Match the workspace feature set and profile to reuse compiled tests.
        cargo test --locked --workspace --features thurn-app/test-support --lib --bin thurn-cli "$@" calendar --quiet
    fi
done
