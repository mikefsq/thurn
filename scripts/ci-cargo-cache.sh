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
        case "$2" in
            (debian) cargo deb --version; dpkg-query -W ;;
            (ci) dpkg-query -W libgtk-4-dev libglib2.0-dev libgpgme-dev libical-dev clang mold ;;
            (macos|windows)
                pkg-config --atleast-version=4.12 gtk4
                pkg-config --atleast-version=1.24.2 gpgme
                if [[ $2 == macos ]]; then
                    xcodebuild -version
                    brew list --versions gtk4 glib libical gpgme libgpg-error librsvg
                else
                    read -r -a packages <<< "$UCRT64_BUILD_PACKAGES"
                    pacman -Q "${packages[@]}" mingw-w64-ucrt-x86_64-glib2
                    pkg-config --modversion gio-2.0 cairo pango gdk-pixbuf-2.0 graphene-1.0
                fi ;;
            (*) exit 2 ;;
        esac
    )
    printf '%s\n' "$versions" >&2
    printf '%s\n' "$versions" | "${hasher[@]}" | cut -d' ' -f1
    exit 0
fi
if [[ $1 == pin ]]; then
    # Cargo compares mtimes. A fresh checkout looks newer than a cached build
    # of the same commit, so set tracked files to the commit time.
    t=$(git log -1 --format=%ct)
    git ls-files -z | xargs -0 touch -h -d "@$t"
    # thurn-version/build.rs watches these Git files.
    dir=$(git rev-parse --absolute-git-dir)
    for f in HEAD packed-refs refs/tags $(git symbolic-ref -q HEAD); do
        if [[ -e $dir/$f ]]; then touch -d "@$t" "$dir/$f"; fi
    done
    exit 0
fi
output=${CARGO_TARGET_DIR:?Expected a dedicated CI target directory}
snapshot=${2:-target/ci-deps}

if [[ $1 == restore ]]; then
    test ! -e "$output"
    mv "$snapshot" "$output"
    exit 0
elif [[ $1 != snapshot ]]; then
    echo "Usage: $0 id PLATFORM | pin | restore|snapshot [snapshot-directory]" >&2
    exit 2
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
