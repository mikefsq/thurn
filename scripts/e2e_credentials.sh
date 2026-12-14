#!/bin/sh
# Optional desktop integration test. Always use a private home, bus and keyring.
set -eu
cd "$(dirname "$0")/.."
cli=${THURN_TEST_CLI:-"$PWD/target/debug/thurn-cli"}
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
mkdir -m 700 "$home/run" "$home/run/keyring" "$home/.config" "$home/.config/thurn"
env -i PATH="$PATH" HOME="$home" XDG_RUNTIME_DIR="$home/run" CLI="$cli" \
    dbus-run-session -- sh -eu <<'TEST'
printf %s fixture | gnome-keyring-daemon --unlock --components=secrets --control-directory="$HOME/run/keyring" >/dev/null
put() {
    printf %s fixture | secret-tool store --label=Fixture application thurn kind "$1" name "$2"
}
has() {
    secret-tool lookup application thurn kind "$1" name "$2" >/dev/null
}
cat > "$HOME/.config/thurn/config.toml" <<'CONFIG'
[[account]]
name = "work"
identity = [{address="me@example.org"}]
imap = {host="imap.example.org", user="me"}
auth = {method="password"}
[[dav]]
name = "work.graph-c"
kind = "caldav"
enabled = false
user = "me"
url = "https://example.org/"
CONFIG
put password work
put dav work
put cal work
put oauth work.json
put oauth work.graph-s.json
put oauth work.graph-c.json
put cal work.graph-c
put password gone
put oauth gone.graph-m.json
put unknown other
has password work
"$CLI" account remove work --force
for kind in password dav cal; do
    if has "$kind" work; then exit 1; fi
done
if has oauth work.json || has oauth work.graph-s.json; then exit 1; fi
has oauth work.graph-c.json
has cal work.graph-c
has password gone
"$CLI" db check | grep -F 'Orphaned saved sign-ins: 2'
printf 'no\n' | "$CLI" db clean >/dev/null
has password gone
has oauth gone.graph-m.json
printf 'yes\n' | "$CLI" db clean | grep -F 'Deleted saved sign-ins: 2'
if has password gone || has oauth gone.graph-m.json; then exit 1; fi
has oauth work.graph-c.json
has cal work.graph-c
has unknown other
echo 'Isolated keyring cleanup passed'
TEST
