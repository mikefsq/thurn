#!/bin/sh
# Resolve the same exact releases for CI, local prerequisites and packaging.
set -eu
cd "$(dirname "$0")/.."
case "$1" in
    pin) version=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml) ;;
    minimum)
        version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^rust-version = "\(.*\)"$/\1/p' Cargo.toml)
        case "$version" in *.*.*) ;; *) version=$version.0 ;; esac ;;
    *) echo "Usage: $0 pin|minimum" >&2; exit 2 ;;
esac
if ! printf '%s\n' "$version" | grep -Ex '[0-9]+\.[0-9]+\.[0-9]+'; then
    echo "Cannot determine Rust $1 version" >&2
    exit 1
fi
