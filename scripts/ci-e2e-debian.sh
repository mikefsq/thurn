#!/usr/bin/env bash
# Run Thurn and its integration drivers in Debian on a hosted Linux runner.
set -euo pipefail
cd "$(dirname "$0")/.."
engine=${THURN_CONTAINER_ENGINE:?Select podman or docker when building the image}
options=(--rm)
if [[ "$engine" == podman ]]; then
    # The tester account owns files in the bind-mounted workspace on both sides.
    options+=(--userns=keep-id)
fi

# The mail servers publish only to loopback. Only service management and
# mailbox seeding need a container socket, never compilation or Graph tests.
if [[ ${1:-} == --loopback ]]; then
    shift
    options+=(--network host)
elif [[ ${1:-} == --services ]]; then
    shift
    options+=(--network host)
    if [[ "$engine" == podman ]]; then
        # Use a private, short-lived rootless API socket without requiring systemd.
        runtime=$(mktemp -d)
        socket="$runtime/podman.sock"
        podman system service --time=0 "unix://$socket" &
        service=$!
        cleanup() {
            kill "$service" 2>/dev/null || true
            wait "$service" 2>/dev/null || true
            rm -rf "$runtime"
        }
        trap cleanup EXIT
        for _ in {1..100}; do
            [[ -S "$socket" ]] && break
            kill -0 "$service"
            sleep 0.1
        done
        [[ -S "$socket" ]] || { echo "Podman socket failed to start" >&2; exit 1; }
        options+=(-v "$socket:/run/thurn-podman.sock"
            -e CONTAINER_HOST=unix:///run/thurn-podman.sock
            -e THURN_CONTAINER_ENGINE=podman-remote)
    else
        options+=(--group-add "$(stat -c %g /var/run/docker.sock)"
            -v /var/run/docker.sock:/var/run/docker.sock
            -v "$(command -v docker):/usr/local/bin/docker:ro"
            -e THURN_CONTAINER_ENGINE=docker)
    fi
fi
"$engine" run "${options[@]}" \
    -v "$PWD:$PWD" -w "$PWD" -v "$(rustc --print sysroot):/opt/rust:ro" \
    -e CARGO_HOME -e CARGO_TARGET_DIR -e CARGO_INCREMENTAL \
    -e THURN_TESTSERVER_DIR -e THURN_TEST_GRAPH_STALL \
    localhost/thurn-e2e:debian13 "$@"
