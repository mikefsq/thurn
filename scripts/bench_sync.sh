#!/bin/sh
# Measure initial IMAP sync through a latency proxy.
# Usage: scripts/bench_sync.sh [MESSAGES] [DELAY_MS] [ATTACH_KB] [MBIT]   (defaults 20000 20 30, no cap)
set -eu
cd "$(dirname "$0")/.."
N=${1:-20000}; DELAY=${2:-20}; KB=${3:-30}; MBIT=${4:-}
DIR=$HOME/.cache/thurn-testserver
H=$DIR/home-bench
cargo build -q --release
scripts/testserver.sh up
if [ ! -f "$DIR/bench.seeded" ] || [ "$(cat "$DIR/bench.seeded")" != "$N $KB" ]; then
    rm -rf "$DIR/vmail/bench"
    python3 -I scripts/seed_maildir.py "$DIR/vmail/bench/mail" "$N" "$KB" >/dev/null
    echo "$N $KB" > "$DIR/bench.seeded"
fi
mkdir -p "$H"
install -m 600 /dev/null "$H/config.toml"
cat > "$H/config.toml" <<TOML
[[account]]
name = "bench"
[[account.identity]]
address = "bench@example.com"
[account.imap]
host = "127.0.0.1"
port = 31199
security = "plain"
user = "bench"
[account.auth]
method = "password"
password = "pass"
[account.sync]
bodies = "all"
TOML
python3 -I scripts/latency_proxy.py 31199 31143 "$DELAY" $MBIT & PROXY=$!
trap 'kill $PROXY 2>/dev/null' EXIT
sleep 0.5
rm -rf "$H/data"
s=$(date +%s.%N)
THURN_HOME=$H target/release/thurn-cli sync --once >/dev/null 2>&1
t=$(echo "$(date +%s.%N) - $s" | bc)
msgs=$(find "$H/data/mail" -type f | wc -l)
mb=$(du -sm "$H/data/mail" | cut -f1)
printf "%d messages, %d MB, %d ms one-way delay, %s Mbit/s: %.1f s  (%.0f msg/s, %.1f MB/s)\n" "$msgs" "$mb" "$DELAY" "${MBIT:-uncapped}" "$t" "$(echo "$msgs / $t" | bc -l)" "$(echo "$mb / $t" | bc -l)"
