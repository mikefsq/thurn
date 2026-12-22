#!/usr/bin/env bash
# Run the entire desktop harness in Debian, including its private Wayland and D-Bus sessions.
set -euo pipefail
cd "$(dirname "$0")/.."
root=${RUNNER_TEMP:?}/thurn-desktop
# Image exports can omit empty mount points. The root is read-only during tests.
mkdir -p target "$root"/{dev,proc,tmp,run}
sysroot=$(rustc --print sysroot)
# Keep only loopback for the fixtures. The runner fetches crates before the tests.
exec bwrap --unshare-all --die-with-parent --new-session --clearenv \
    --ro-bind "$root" / --dev /dev --proc /proc --tmpfs /tmp --tmpfs /run \
    --tmpfs /home/tester --setenv HOME /home/tester --setenv LANG C.UTF-8 \
    --ro-bind "$sysroot" /opt/rust --setenv PATH /opt/rust/bin:/usr/bin:/bin \
    --ro-bind "$PWD" /src --bind "$PWD/target" /src/target --chdir /src \
    --setenv CARGO_HOME /src/target/ci-cargo --setenv CARGO_NET_OFFLINE true \
    --setenv CARGO_TARGET_DIR "${CARGO_TARGET_DIR:?}" --setenv CARGO_INCREMENTAL "${CARGO_INCREMENTAL:?}" \
    --setenv CARGO_PROFILE_DEV_DEBUG "${CARGO_PROFILE_DEV_DEBUG:?}" \
    "$@"
