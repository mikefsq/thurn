#!/bin/sh
# Run a command in a local copy of the GitHub ubuntu-24.04 test runner.
#   scripts/ci-local.sh                 make test
#   scripts/ci-local.sh make e2e        any command, run as user runner
# Image rebuilt when missing or when this recipe or the Rust pin change.
# Runs on its own Podman machine "thurn", created and started when needed.
# Delete the image any time: podman --connection thurn-root rmi thurn-ci-ubuntu24
# Build output volume: podman --connection thurn-root volume rm thurn-ci-target
set -eu
cd "$(dirname "$0")/.."
rust=$(scripts/rust-version.sh pin)
if ! podman machine inspect thurn >/dev/null 2>&1; then
    # Rootful: make e2e runs nested Podman in a privileged container.
    podman machine init thurn --rootful --cpus 12 --memory 32768 --disk-size 300
fi
if [ "$(podman machine inspect thurn --format '{{.State}}')" != running ]; then
    podman machine start thurn
fi
engine="podman --connection thurn-root"

recipe=$(cat <<EOF
FROM docker.io/library/ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
COPY build-deps.txt /tmp/
# Same packages as the ci.yml and debian.yml Linux jobs, plus nested Podman
# networking (netavark, aardvark-dns, iptables) and storage (fuse-overlayfs).
RUN apt-get update && grep -v '^#' /tmp/build-deps.txt | xargs apt-get install -y --no-install-recommends \\
      gnupg gpgsm xvfb xauth libx11-6 libx11-xcb1 libxcursor1 libxi6 libxkbcommon-x11-0 \\
      dbus-daemon dbus fonts-dejavu-core \\
      python3-dbus python3-gi gir1.2-glib-2.0 sqlite3 tzdata curl ca-certificates git \\
      podman uidmap slirp4netns passt netavark aardvark-dns iptables fuse-overlayfs \\
    && rm -rf /var/lib/apt/lists/*
RUN useradd -m -s /bin/bash runner
USER runner
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain $rust \\
    && mkdir -p ~/.config/containers \\
    && printf '[storage]\ndriver = "overlay"\n[storage.options.overlay]\nmount_program = "/usr/bin/fuse-overlayfs"\n' > ~/.config/containers/storage.conf \\
    && printf '[network]\nnetwork_backend = "netavark"\n' > ~/.config/containers/containers.conf
USER root
EOF
)
tag=thurn-ci-ubuntu24:$(printf '%s\n' "$recipe" | cat - packaging/debian/build-deps.txt | shasum -a 256 | cut -c1-12)

if ! $engine image exists "$tag" 2>/dev/null; then
    ctx=$(mktemp -d)
    trap 'rm -rf "$ctx"' EXIT
    cp packaging/debian/build-deps.txt "$ctx/"
    printf '%s\n' "$recipe" > "$ctx/Containerfile"
    $engine build -t "$tag" "$ctx"
fi

[ "$#" -gt 0 ] || set -- make test
# Fresh copy per run, like a checkout. Build output persists in the volume,
# at the same place as CI: target/ci inside the checkout (tests find
# packaging/ from there).
# --privileged and /dev/fuse: make e2e starts its services with nested Podman.
exec $engine run --rm -i --privileged --device /dev/fuse \
    -v "$PWD":/src:ro -v thurn-ci-target:/work/target "$tag" sh -ec '
        tar -C /src --exclude=./target -cf - . | tar -C /work -xf -
        chown -R runner /work
        cd /work
        exec runuser -u runner -- env HOME=/home/runner PATH=/home/runner/.cargo/bin:$PATH \
            CARGO_TARGET_DIR=target/ci "$@"
    ' sh "$@"
