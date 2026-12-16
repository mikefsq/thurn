#!/usr/bin/env bash
# Restore dependencies at their original paths, or snapshot a fresh CI build.
# Keep the live Thurn binaries intact for the tests and packaging steps.
set -euo pipefail
output=${CARGO_TARGET_DIR:?Expected a dedicated CI target directory}
snapshot=${2:-target/ci-deps}

if [[ $1 == true ]]; then
    test ! -e "$output"
    mv "$snapshot" "$output"
    exit 0
fi

# Copy the whole target directory, including Cargo's CACHEDIR.TAG guard.
test ! -e "$snapshot"
if [[ $OSTYPE == darwin* ]]; then
    cp -cR "$output" "$snapshot"  # APFS clone
else
    cp -al "$output" "$snapshot"  # hard links on the same volume
fi
if [[ -d $snapshot/debug ]]; then
    cargo clean --locked --workspace --target-dir "$snapshot"
fi
cargo clean --locked --workspace --release --target-dir "$snapshot"
