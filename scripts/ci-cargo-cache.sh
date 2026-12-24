#!/usr/bin/env bash
# Restore dependencies at their original paths, or snapshot a fresh CI build.
# Keep the live Thurn binaries intact for the tests and packaging steps.
set -euo pipefail
if [[ $1 == id ]]; then
    # All platform-specific inputs are collected in the build environment.
    # stdout is only the digest so it can cross the container boundary.
    hasher=(sha256sum)
    if [[ $2 == macos ]]; then hasher=(shasum -a 256); fi
    versions=$(
        set -e
        rustc -vV
        cargo -V
        # UI/compiler controls that may be supplied outside workflow YAML.
        for name in RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_TARGET CARGO_INCREMENTAL SLINT_STYLE SLINT_EMIT_DEBUG_INFO SLINT_EMBED_RESOURCES SLINT_SCALE_FACTOR; do
            printf '%s=%s\n' "$name" "${!name-}"
        done
        case "$2" in
            (debian) cargo deb --version; dpkg-query -W ;;
            (ci) dpkg-query -W libfontconfig-dev libgpgme-dev libical-dev clang mold ;;
            (macos|windows)
                pkg-config --atleast-version=1.24.2 gpgme
                if [[ $2 == macos ]]; then
                    xcodebuild -version
                    brew list --versions libical gpgme libgpg-error librsvg
                else
                    read -r -a packages <<< "$UCRT64_BUILD_PACKAGES"
                    pacman -Q "${packages[@]}"
                fi ;;
            (*) exit 2 ;;
        esac
    )
    printf '%s\n' "$versions" >&2
    printf '%s\n' "$versions" | "${hasher[@]}" | cut -d' ' -f1
    exit 0
fi
if [[ $1 == pin ]]; then
    python3 scripts/ci-cache-inputs.py restore "${CARGO_TARGET_DIR:?}"
    exit 0
fi
if [[ $1 == record ]]; then
    python3 scripts/ci-cache-inputs.py save "${CARGO_TARGET_DIR:?}"
    exit 0
fi
output=${CARGO_TARGET_DIR:?Expected a dedicated CI target directory}
snapshot=${2:-target/ci-deps}

if [[ $1 == restore ]]; then
    test ! -e "$output"
    mv "$snapshot" "$output"
    python3 scripts/ci-cache-inputs.py restore "$output"
    exit 0
elif [[ $1 != snapshot ]]; then
    echo "Usage: $0 id PLATFORM | pin | restore|snapshot [snapshot-directory]" >&2
    exit 2
fi

python3 scripts/ci-cache-inputs.py save "$output"

# Copy the whole target directory, including Cargo's CACHEDIR.TAG guard.
test ! -e "$snapshot"
if [[ $OSTYPE == darwin* ]]; then
    cp -cR "$output" "$snapshot"  # APFS clone
else
    cp -al "$output" "$snapshot"  # hard links on the same volume
fi
# UI crates depend only on Slint and each other. Keep all their Cargo variants
# (including inspection) and clean the changing application crates individually.
package_names=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c '
import json, sys
m = json.load(sys.stdin)
ids = set(m["workspace_members"])
for p in m["packages"]:
    if p["id"] in ids and not p["name"].startswith("thurn-slint-ui"):
        print(p["name"])
')
test -n "$package_names"
args=()
while IFS= read -r package; do args+=(-p "$package"); done <<< "$package_names"
if [[ -d $snapshot/debug ]]; then
    cargo clean --locked "${args[@]}" --target-dir "$snapshot"
fi
cargo clean --locked "${args[@]}" --release --target-dir "$snapshot"
