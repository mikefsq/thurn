#!/bin/sh
# Build and test Debian 13 or Ubuntu 26.04 packages in a container. Check them with
# lintian and write the packages to dist/.
#
#   scripts/build-deb.sh            build from the committed tree (HEAD)
#   scripts/build-deb.sh --clippy-only       lint the workspace in the build container
#   scripts/build-deb.sh --package-only      run package checks and skip host service tests
#   scripts/build-deb.sh --ubuntu --package-only   build for Ubuntu 26.04 LTS
#   THURN_DEB_DIRTY=1 scripts/build-deb.sh   include uncommitted changes
# CI uses --compile-only on cold or partial cache hits before --package-only.
# Both invocations use the same commit timestamp unless SOURCE_DATE_EPOCH is set.
set -eu
run_e2e=yes
mode=package
target=debian-13
base_image=debian:trixie
revision=1
target_volume=thurn-deb-target
OUT=dist
for arg in "$@"; do
    case "$arg" in
        --compile-only) mode=compile ;;
        --clippy-only) mode=clippy ;;
        --package-only) run_e2e=no ;;
        --ubuntu)
            target=ubuntu-26.04
            base_image=ubuntu:26.04
            revision=1+ubuntu26.04
            target_volume=thurn-deb-target-ubuntu-26.04
            OUT=dist/ubuntu-26.04
            ;;
        *) echo "Usage: $0 [--ubuntu] [--package-only | --compile-only | --clippy-only]" >&2; exit 2 ;;
    esac
done
if [ "$mode" = compile ] && [ -z "${THURN_DEB_CACHE:-}" ]; then
    echo "--compile-only requires a dedicated THURN_DEB_CACHE directory" >&2
    exit 2
fi
cd "$(dirname "$0")/.."
# CI preloads the build image with BuildKit. Local builds reuse their own image.
IMAGE=${THURN_DEB_IMAGE:-}
if [ -z "$IMAGE" ]; then
    toolchain=$(scripts/rust-version.sh pin)
    IMAGE=thurn-deb-build:$target-$(cat rust-toolchain.toml packaging/Dockerfile.debian packaging/debian/build-deps.txt | sha256sum | cut -c1-12)
    docker image inspect "$IMAGE" >/dev/null 2>&1 || docker build \
        --build-arg BASE_IMAGE="$base_image" --build-arg RUST_TOOLCHAIN="$toolchain" \
        -t "$IMAGE" -f packaging/Dockerfile.debian packaging
fi
WORK=$(mktemp -d)
WORK=$(cd "$WORK" && pwd)
SRC="$WORK/src"
mkdir "$SRC" "$WORK/packages"
trap 'rm -rf "$WORK"' EXIT
if [ -n "${THURN_DEB_DIRTY:-}" ]; then
    python3 - "$SRC" <<'PYTHON'
import os
import shutil
import subprocess
import sys
from pathlib import Path

files = subprocess.check_output(["git", "ls-files", "-coz", "--exclude-standard"])
for name in files.split(b"\0"):
    if name and os.path.lexists(name):
        path = Path(os.fsdecode(name))
        dest = Path(sys.argv[1]) / path
        dest.parent.mkdir(parents=True, exist_ok=True)
        # Cargo may have compiled an older snapshot after the source was edited.
        # A fresh mtime keeps that cached binary out of this package.
        shutil.copy(path, dest, follow_symlinks=False)
PYTHON
else
    git archive HEAD | tar -xf - -C "$SRC"
fi
mkdir -p "$OUT"
# Record version metadata before building from the Git export.
HASH=$(git rev-parse --short=12 HEAD)
[ -n "${THURN_DEB_DIRTY:-}" ] && [ -n "$(git status --porcelain --untracked-files=no)" ] && HASH="$HASH+changes"
TAG=$(git describe --tags --abbrev=0 2>/dev/null || echo none)
BRANCH=$(git rev-parse --abbrev-ref HEAD)
ROOT=$PWD
. "$ROOT/packaging/version.sh"
DATE=${THURN_BUILD_DATE:-$(date -u -d "@$SOURCE_DATE_EPOCH" '+%Y-%m-%d %H:%M UTC')}
# Debian sorts a ~git snapshot before the corresponding release.
DEBVER="$VERSION~git$(date -u -d "@$SOURCE_DATE_EPOCH" +%Y%m%d%H%M).$(git rev-parse --short=7 HEAD)-$revision"
# Hosted runners restore these directories on the host. Keep named volumes locally.
registry_volume=thurn-deb-registry
build_dir=/target
if [ -n "${THURN_DEB_CACHE:-}" ]; then
    mkdir -p "$THURN_DEB_CACHE/registry" "$THURN_DEB_CACHE/target"
    registry_volume="$THURN_DEB_CACHE/registry"
    target_volume="$THURN_DEB_CACHE/target"
    build_dir=/target/build
fi
docker run --rm \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
    -e THURN_GIT_HASH="$HASH" -e THURN_GIT_TAG="$TAG" -e THURN_GIT_BRANCH="$BRANCH" -e THURN_BUILD_DATE="$DATE" \
    -e THURN_GOOGLE_CLIENT_ID -e THURN_GOOGLE_CLIENT_SECRET -e THURN_MICROSOFT_CLIENT_ID \
    -e SOURCE_DATE_EPOCH -e DEBVER="$DEBVER" \
    -v "$SRC":/src \
    -v "$WORK/packages":/out \
    -v "$registry_volume":/opt/cargo/registry \
    -v "$target_volume":/target \
    -e CARGO_TARGET_DIR="$build_dir" -e BUILD_MODE="$mode" \
    "$IMAGE" sh -euc '
        ln -sfn "$CARGO_TARGET_DIR" /src/target
        # A fresh runner has only the dependency snapshot. In the same job
        # the original build also exists and is ready for testing.
        if [ -d /target/ci-deps ] && [ ! -d "$CARGO_TARGET_DIR" ]; then
            bash scripts/ci-cargo-cache.sh restore /target/ci-deps
        fi
        if [ "$BUILD_MODE" = clippy ]; then
            cargo clippy --release --locked --workspace --all-targets -- -D warnings
            exit 0
        fi
        cargo build --release --locked --workspace
        if [ "$BUILD_MODE" = compile ]; then
            cargo test --release --locked --workspace --features thurn-app/test-support --no-run
            bash scripts/ci-cargo-cache.sh snapshot /target/ci-deps
            chown -R "$HOST_UID:$HOST_GID" /target/ci-deps
            exit 0
        fi
        cargo test --release --locked --workspace --features thurn-app/test-support --quiet
        sh scripts/test-calendar-zones.sh --release
        sh scripts/test-crypto.sh --release
        # Tests replace thurn-cli with a test-support build. Put release one back.
        cargo build --release --locked --workspace
        mkdir -p "$CARGO_TARGET_DIR/man"
        sh packaging/manpages.sh "$CARGO_TARGET_DIR/release" "$CARGO_TARGET_DIR/man"
        # Match the changelog version to the generated snapshot package.
        printf "thurn (%s) unstable; urgency=medium\n\n  * Built from %s (branch %s, tag %s).\n\n -- Thurn contributors <thurn@users.invalid>  %s\n" \
            "$DEBVER" "$THURN_GIT_HASH" "$THURN_GIT_BRANCH" "$THURN_GIT_TAG" "$(date -u -R -d "@$SOURCE_DATE_EPOCH")" > packaging/debian/changelog
        cargo deb --no-build --locked -p thurn-slint --deb-version "$DEBVER" -o /out
        cargo deb --no-build --locked -p thurn-cli --deb-version "$DEBVER" -o /out
        # cargo-deb strips its own copies. Verify the actual package contents.
        stage=$(mktemp -d)
        dpkg-deb -x /out/thurn_*.deb "$stage/gui"
        dpkg-deb -x /out/thurn-cli_*.deb "$stage/cli"
        appstreamcli validate --no-net "$stage/gui/usr/share/metainfo/dev.thurn.Mail.metainfo.xml"
        desktop-file-validate "$stage/gui/usr/share/applications/dev.thurn.Mail.desktop"
        rm -rf "$stage"
        lintian --fail-on error --no-tag-display-limit --suppress-tags appstream-metadata-validation-failed /out/*.deb
        chown "$HOST_UID:$HOST_GID" /out/*.deb
        ls -l /out
    '
if [ "$mode" != package ]; then
    exit 0
fi
# Test the same source snapshot with the host's mail and crypto services.
if [ "$run_e2e" = yes ]; then
    # The container's /target link does not resolve on the host.
    if [ -L "$SRC/target" ]; then unlink "$SRC/target"; fi
    unset THURN_TEST_CLI
    CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}" "$SRC/scripts/e2e.sh" --release
fi
cp "$WORK/packages/"*.deb "$OUT/"
