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
put client_secret gone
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
"$CLI" db check | grep -F 'Orphaned saved sign-ins: 3'
printf 'no\n' | "$CLI" db clean >/dev/null
has password gone
has oauth gone.graph-m.json
printf 'yes\n' | "$CLI" db clean | grep -F 'Deleted saved sign-ins: 3'
if has password gone || has oauth gone.graph-m.json || has client_secret gone; then exit 1; fi
has oauth work.graph-c.json
has cal work.graph-c
has unknown other
# New credentials go directly to the keyring. Never stage them in TOML.
"$CLI" account add test@example.org --name secure --imap-host imap.example.org --password private-fixture --no-test
if grep -Fq private-fixture "$HOME/.config/thurn/config.toml"; then exit 1; fi
"$CLI" account list | grep -F 'password (secure storage)'
"$CLI" account remove secure --force
"$CLI" account add user@gmail.com --name gmail --provider google --client-id desktop-id --client-secret private-fixture --no-test
config="$HOME/.config/thurn/config.toml"
if grep -Fq private-fixture "$config"; then exit 1; fi
id=$(python3 -c 'import sys,tomllib;print(tomllib.load(open(sys.argv[1],"rb"))["account"][0]["id"])' "$config")
has client_secret "$id"
# Never send a test token to Google. A mock Microsoft grant exercises local
# sign-out including a derived Graph token, with no revocation endpoint.
if "$CLI" auth gmail --paste </dev/null >"$HOME/paste" 2>&1; then exit 1; fi
grep -F 'Omit --paste' "$HOME/paste"
"$CLI" account sign-out gmail --force
has client_secret "$id"
"$CLI" account remove gmail --force
if has client_secret "$id"; then exit 1; fi
"$CLI" account add user@outlook.com --name office --provider microsoft --client-id desktop-id --no-test
id=$(python3 -c 'import sys,tomllib;print(tomllib.load(open(sys.argv[1],"rb"))["account"][0]["id"])' "$config")
# Open a copy of a legacy profile twice. Exercise both old credential
# locations using the private keyring, without contacting any provider.
legacy="$HOME/legacy"
mkdir -p "$legacy/data/tokens"
cp "$config" "$legacy/config.toml"
printf '%s' '{"access_token":"fixture","refresh_token":"fixture-refresh","expires_at":0}' >"$legacy/data/tokens/$id.json"
chmod 600 "$legacy/data/tokens/$id.json"
printf '%s' '{"access_token":"derived","refresh_token":"derived-refresh","expires_at":0}' |
    secret-tool store --label=Fixture application thurn kind oauth name "$id.graph-m.json"
cp -R "$legacy" "$HOME/upgrade"
for pass in 1 2; do
    THURN_HOME="$HOME/upgrade" THURN_KEYRING=1 "$CLI" calendar list >/dev/null 2>"$HOME/warnings"
    # The intentionally malformed, ambiguous fixture above is left alone.
    grep -Fq 'Could not migrate sign-in for work.graph-c' "$HOME/warnings"
    has oauth work.graph-c.json
    cmp "$config" "$HOME/upgrade/config.toml"
    test -f "$legacy/data/tokens/$id.json"
    test ! -e "$HOME/upgrade/data/tokens/$id.json"
    if has oauth "$id.graph-m.json"; then exit 1; fi
    for purpose in primary graph-m; do
        secret-tool lookup application thurn kind oauth-v2 name "$id-$purpose" |
            python3 -c 'import json,sys
entry = json.load(sys.stdin)
owner, purpose = sys.argv[1:]
assert entry["v"] == 2 and entry["account"] == owner and entry["purpose"] == purpose
expected = "fixture" if purpose == "primary" else "derived"
assert entry["token"]["access_token"] == expected
assert entry["token"]["refresh_token"] == expected + "-refresh"' "$id" "$purpose"
    done
done
cp "$config" "$HOME/before"
"$CLI" account list | grep -F 'Microsoft, signed in'
"$CLI" account sign-out office --force
cmp "$config" "$HOME/before"
"$CLI" account list | grep -F 'Microsoft, NOT signed in'
if has oauth-v2 "$id-primary" || has oauth-v2 "$id-graph-m"; then exit 1; fi
echo 'Isolated keyring storage and cleanup passed'
TEST
