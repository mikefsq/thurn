#!/bin/sh
# Build and test Debian 13 or Ubuntu 26.04 packages in a container. Check them with
# lintian and write the packages to dist/.
#
#   scripts/build-deb.sh            build from the committed tree (HEAD)
#   scripts/build-deb.sh --package-only      run package checks and skip host service tests
#   scripts/build-deb.sh --ubuntu --package-only   build for Ubuntu 26.04 LTS
#   THURN_DEB_DIRTY=1 scripts/build-deb.sh   include uncommitted changes
set -eu
run_e2e=yes
target=debian-13
base_image=debian:trixie
revision=1
target_volume=thurn-deb-target
OUT=dist
for arg in "$@"; do
    case "$arg" in
        --package-only) run_e2e=no ;;
        --ubuntu)
            target=ubuntu-26.04
            base_image=ubuntu:26.04
            revision=1+ubuntu26.04
            target_volume=thurn-deb-target-ubuntu-26.04
            OUT=dist/ubuntu-26.04
            ;;
        *) echo "Usage: $0 [--ubuntu] [--package-only]" >&2; exit 2 ;;
    esac
done
cd "$(dirname "$0")/.."
# CI preloads the build image with BuildKit. Local builds reuse their own image.
IMAGE=${THURN_DEB_IMAGE:-}
if [ -z "$IMAGE" ]; then
    IMAGE=thurn-deb-build:$target-$(sha256sum packaging/Dockerfile.debian | cut -c1-12)
    docker image inspect "$IMAGE" >/dev/null 2>&1 || docker build --build-arg BASE_IMAGE="$base_image" -t "$IMAGE" -f packaging/Dockerfile.debian packaging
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
        shutil.copy2(path, dest, follow_symlinks=False)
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
DATE=$(date -u '+%Y-%m-%d %H:%M UTC')
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
# Debian sorts a ~git snapshot before the corresponding release.
DEBVER="$VERSION~git$(git log -1 --format=%cd --date=format:%Y%m%d%H%M).$(git rev-parse --short=7 HEAD)-$revision"
# Hosted runners restore these directories on the host. Keep named volumes locally.
registry_volume=thurn-deb-registry
cache_deps=no
if [ -n "${THURN_DEB_CACHE:-}" ]; then
    mkdir -p "$THURN_DEB_CACHE/registry" "$THURN_DEB_CACHE/target"
    registry_volume="$THURN_DEB_CACHE/registry"
    target_volume="$THURN_DEB_CACHE/target"
    cache_deps=yes
fi
docker run --rm \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
    -e THURN_GIT_HASH="$HASH" -e THURN_GIT_TAG="$TAG" -e THURN_GIT_BRANCH="$BRANCH" -e THURN_BUILD_DATE="$DATE" \
    -e DEBVER="$DEBVER" \
    -v "$SRC":/src \
    -v "$WORK/packages":/out \
    -v "$registry_volume":/opt/cargo/registry \
    -v "$target_volume":/target \
    -e CARGO_TARGET_DIR=/target -e CACHE_DEPS="$cache_deps" \
    "$IMAGE" sh -euc '
        ln -sfn /target /src/target
        cargo build --release --locked --workspace
        cargo test --release --locked --workspace --quiet
        mkdir -p /target/man
        sh packaging/manpages.sh /target/release /target/man
        # Match the changelog version to the generated snapshot package.
        printf "thurn (%s) unstable; urgency=medium\n\n  * Built from %s (branch %s, tag %s).\n\n -- Thurn contributors <thurn@users.invalid>  %s\n" \
            "$DEBVER" "$THURN_GIT_HASH" "$THURN_GIT_BRANCH" "$THURN_GIT_TAG" "$(date -R)" > packaging/debian/changelog
        cargo deb --no-build --locked -p thurn-gui --deb-version "$DEBVER" -o /out
        cargo deb --no-build --locked -p thurn --deb-version "$DEBVER" -o /out
        lintian --fail-on error --no-tag-display-limit --suppress-tags appstream-metadata-validation-failed /out/*.deb
        chown "$HOST_UID:$HOST_GID" /out/*.deb
        ls -l /out
        if [ "$CACHE_DEPS" = yes ]; then
            cargo clean --locked --workspace --release
            chown -R "$HOST_UID:$HOST_GID" /target/release /opt/cargo/registry/cache /opt/cargo/registry/index
        fi
    '
# Test the same source snapshot with the host's mail and crypto services.
if [ "$run_e2e" = yes ]; then
    CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}" "$SRC/scripts/e2e.sh" --release
fi
cp "$WORK/packages/"*.deb "$OUT/"
