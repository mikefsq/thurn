#!/bin/sh
# Measure initial IMAP sync through a latency proxy using the local test server.
# Usage: scripts/bench_sync.sh [MESSAGES] [DELAY_MS] [ATTACH_KB] [MBIT]   (defaults 20000 20 30, no cap)
set -eu
cd "$(dirname "$0")/.."
N=${1:-20000}; DELAY=${2:-20}; KB=${3:-30}; MBIT=${4:-}
DIR=${THURN_TESTSERVER_DIR:-$HOME/.cache/thurn-testserver}
cargo build -q --release --locked -p thurn --bin thurn-cli
target_dir=$(cargo metadata --locked --no-deps --format-version 1 | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
export THURN_TEST_CLI="$target_dir/release/thurn-cli"
scripts/testserver.sh up
if [ ! -d "$DIR/vmail/bench/mail" ] || [ "$(cat "$DIR/bench.seeded" 2>/dev/null || :)" != "$N $KB" ]; then
    rm -f "$DIR/bench.seeded"
    python3 -I - "$N" "$KB" <<'PY'
import sys
sys.path.insert(0, "scripts")
from e2e_lib import seed_dovecot
seed_dovecot("bench", int(sys.argv[1]), int(sys.argv[2]))
PY
    echo "$N $KB" > "$DIR/bench.seeded"
fi
# Use a fresh private profile. Let the OS choose an available loopback port.
H=$(mktemp -d "$DIR/home-bench.XXXXXXXX")
python3 -I scripts/latency_proxy.py 0 31143 "$DELAY" ${MBIT:+"$MBIT"} >"$H/port" & PROXY=$!
trap 'kill "$PROXY" 2>/dev/null || :; wait "$PROXY" 2>/dev/null || :; rm -rf "$H"' EXIT
until [ -s "$H/port" ]; do
    kill -0 "$PROXY" 2>/dev/null || { echo "Latency proxy failed to start" >&2; exit 1; }
    sleep 0.05
done
umask 077
cat > "$H/config.toml" <<TOML
[[account]]
name = "bench"
[[account.identity]]
address = "bench@example.com"
[account.imap]
host = "127.0.0.1"
port = $(cat "$H/port")
security = "plain"
user = "bench"
[account.auth]
method = "password"
password = "pass"
[account.sync]
bodies = "all"
TOML
THURN_KEYRING=0 THURN_HOME="$H" python3 -I - "$N" "$DELAY" "$MBIT" <<'PY'
import os, subprocess, sys, time
from pathlib import Path

start = time.monotonic()
sync = subprocess.run([os.environ["THURN_TEST_CLI"], "sync", "--once"], stdout=subprocess.DEVNULL)
if sync.returncode:
    sys.exit(f"Benchmark sync failed (exit {sync.returncode})")
elapsed = time.monotonic() - start
count = size = 0
for folder, _, files in os.walk(Path(os.environ["THURN_HOME"]) / "data/mail"):
    if Path(folder).name in ("cur", "new"):
        for name in files:
            count += 1
            size += (Path(folder) / name).stat().st_size
expected = int(sys.argv[1]) + 3  # seed_maildir also adds an invite and two alias tests.
if count != expected:
    sys.exit(f"Incomplete benchmark sync: got {count} of {expected} messages. Check THURN_TESTSERVER_DIR.")
mib = size / 1024**2
print(f"{count} messages, {mib:.2f} MiB, {sys.argv[2]} ms one-way delay, "
      f"{sys.argv[3] or 'uncapped'} Mbit/s: {elapsed:.2f} s  ({count/elapsed:.0f} msg/s, {mib/elapsed:.2f} MiB/s)")
PY
