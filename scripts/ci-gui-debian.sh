#!/usr/bin/env bash
# Run the entire desktop harness in Debian, including its private Wayland and D-Bus sessions.
set -euo pipefail
cd "$(dirname "$0")/.."
root=${RUNNER_TEMP:?}/thurn-desktop
mkdir -p target
sysroot=$(rustc --print sysroot)
uid=$(id -u)
gid=$(id -g)
# Ubuntu's Bubblewrap profile restricts its children, so reserve Bubblewrap for
# Blitz. The system manager mounts Debian and starts the command as the runner.
exec sudo systemd-run --quiet --wait --pipe --collect --service-type=exec \
    --expand-environment=no --uid="$uid" --gid="$gid" \
    -p RootDirectory="$root" -p MountAPIVFS=yes -p ProtectSystem=strict \
    -p PrivateNetwork=yes -p PrivateDevices=yes \
    -p TemporaryFileSystem=/tmp:mode=1777 \
    -p TemporaryFileSystem="/home/tester:mode=700,uid=$uid,gid=$gid" \
    -p BindReadOnlyPaths="$sysroot:/opt/rust" -p BindReadOnlyPaths="$PWD:/src" \
    -p BindPaths="$PWD/target:/src/target" -p ReadWritePaths=/src/target \
    -p WorkingDirectory=/src \
    /usr/bin/env -i HOME=/home/tester LANG=C.UTF-8 PATH=/opt/rust/bin:/usr/bin:/bin \
    CARGO_HOME=/src/target/ci-cargo CARGO_NET_OFFLINE=true \
    CARGO_TARGET_DIR="${CARGO_TARGET_DIR:?}" CARGO_INCREMENTAL="${CARGO_INCREMENTAL:?}" \
    CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:?}" "$@"
