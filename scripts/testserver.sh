#!/bin/sh
# Manage local Dovecot, Mailpit, Stalwart, and Radicale test services.
#   scripts/testserver.sh run [groups...]   run isolated scenarios and tear down
#   scripts/testserver.sh up            start it (no-op if already running)
#   scripts/testserver.sh seed [N]      replace mailbox contents with N test messages
#   scripts/testserver.sh down          remove the container (data dir kept)
# Login: test / pass (and other / pass) on 127.0.0.1:31143 (plain IMAP, local only).
# Outgoing mail goes to Mailpit: SMTP 127.0.0.1:31025, API http://127.0.0.1:31080
# JMAP test server: Stalwart 0.11 (test / pass), JMAP http://127.0.0.1:31880,
#   IMAP 127.0.0.1:31243, SMTP submission 127.0.0.1:31587, admin / adminpass
# CalDAV/CardDAV test server: Radicale (test / pass), http://127.0.0.1:31232
# Use it with:  THURN_HOME=~/.cache/thurn-testserver/home thurn ...
set -eu
NAME=thurn-dovecot
DIR=${THURN_TESTSERVER_DIR:-$HOME/.cache/thurn-testserver}
HERE=$(cd "$(dirname "$0")" && pwd)

# CI supplies the same engine for setup, reseeding and cleanup. For local
# use, prefer a running Podman engine unless explicitly overridden.
engine=${THURN_CONTAINER_ENGINE:-}
if [ -z "$engine" ]; then
    if command -v podman >/dev/null && podman info >/dev/null 2>&1; then
        engine=podman
    else
        engine=docker
    fi
fi

# Multi-architecture indexes (amd64 and arm64). Run scripts/e2e.sh on updates.
DOVECOT_IMAGE=docker.io/dovecot/dovecot@sha256:8cc0936537b2e52b97963ce99665ca77f695871f389b7f6decc2e84399b81a2c
MAILPIT_IMAGE=docker.io/axllent/mailpit@sha256:e8e223dffcee725fc0e54371980e4c640a8994bcc38426a381f71988ef0749ec
RADICALE_IMAGE=docker.io/tomsquest/docker-radicale@sha256:e489999eac540f28aa22ffcac8efc629fcae9e678063ed6d8f1515d5a553331f
STALWART_IMAGE=docker.io/stalwartlabs/mail-server@sha256:a5ce0615640b29a01c0a55b9fff6dd2c9dfa261ec87862c22e4db7e0254cdb1f

# Poll up to 60s for slow runners, then fail loudly.
wait_for() {
    what=$1; shift
    for _ in $(seq 300); do
        "$@" >/dev/null 2>&1 && return
        sleep 0.2
    done
    echo "$what did not come up within 60s" >&2
    exit 1
}

# Subscribe fixture folders so the default sync includes them.
subscribe_all() {
    for u in test other; do
        boxes=$("$engine" exec $NAME doveadm mailbox list -u $u) || return 1
        while read -r box; do
            "$engine" exec $NAME doveadm mailbox subscribe -u $u "$box" || return 1
        done <<EOF
$boxes
EOF
    done
}

running() {
    [ "$("$engine" inspect -f '{{.State.Running}}' "$1" 2>/dev/null)" = true ] || return 1
    case "${engine##*/}" in
        podman*) field='{{.ID}}' ;;
        *) field='{{.Id}}' ;;
    esac
    image=$("$engine" image inspect -f "$field" "$2" 2>/dev/null) || return 1
    [ "$("$engine" inspect -f '{{.Image}}' "$1")" = "$image" ]
}

write_files() {
    mkdir -p "$DIR/vmail" "$DIR/home"
    # Maildir++ layout so the seeder can write folders as plain directories.
    cat > "$DIR/zz-test.conf" <<'CONF'
auth_allow_cleartext = yes
mailbox_list_layout = maildir++
CONF
    # Regenerate the fixture config so reruns pick up setting changes.
    install -m 600 /dev/null "$DIR/home/config.toml"
    cat > "$DIR/home/config.toml" <<'TOML'
[[account]]
name = "test"
[[account.identity]]
address = "test@example.com"
name = "Test User"
[[account.identity]]
address = "*@alias.example"
[account.imap]
host = "127.0.0.1"
port = 31143
security = "plain"
user = "test"
[account.smtp]
host = "127.0.0.1"
port = 31025
security = "plain"
save_sent = "client"
[account.auth]
method = "password"
password = "pass"
[account.sync]
poll_interval = "1m"

[[account]]
name = "second"
[[account.identity]]
address = "boss@second.example"
name = "The Boss"
[account.imap]
host = "127.0.0.1"
port = 31143
security = "plain"
user = "other"
[account.smtp]
host = "127.0.0.1"
port = 31025
security = "plain"
save_sent = "client"
[account.auth]
method = "password"
password = "pass"
[account.sync]
poll_interval = "1m"
TOML
}

stalwart_config() {
    mkdir -p "$DIR/stalwart/etc"
    [ -f "$DIR/stalwart/etc/config.toml" ] && return
    cat > "$DIR/stalwart/etc/config.toml" <<'CONF'
# thurn test server (local only, no TLS). Stalwart rewrites this file on start.
[server]
hostname = "localhost"
[server.http]
url = "'http://127.0.0.1:31880'"
[server.listener.imap]
bind = "[::]:143"
protocol = "imap"
[server.listener.submission]
bind = "[::]:587"
protocol = "smtp"
[server.listener.http]
protocol = "http"
# The importer follows the advertised JMAP URL inside the container.
bind = "[::]:31880"
[server.auto-ban.auth]
rate = "100000/1s"
[storage]
data = "rocksdb"
fts = "rocksdb"
blob = "rocksdb"
lookup = "rocksdb"
directory = "internal"
[store.rocksdb]
type = "rocksdb"
path = "/opt/stalwart-mail/data"
compression = "lz4"
[directory.internal]
type = "internal"
store = "rocksdb"
[tracer.log]
type = "log"
level = "warn"
path = "/opt/stalwart-mail/logs"
prefix = "stalwart.log"
rotate = "daily"
ansi = false
enable = true
[authentication.fallback-admin]
user = "admin"
secret = "adminpass"
# Disable spam filtering to avoid fetching rules during test server startup.
[spam-filter]
enable = false
CONF
}

stalwart_api() { curl -s -u admin:adminpass -H 'Content-Type: application/json' "$@"; }

stalwart_settings() {
    # Test-only server settings, stored in Stalwart's database: no rate
    # limits, outgoing mail relayed to Mailpit, any sender allowed.
    stalwart_api -d '[{"type":"insert","prefix":null,"assert_empty":false,"values":[
        ["jmap.rate-limit.account","1000000/1s"],["jmap.rate-limit.anonymous","1000000/1s"],
        ["session.auth.must-match-sender","false"],["imap.auth.allow-plain-text","true"],
        ["queue.outbound.next-hop","'"'"'mailpit'"'"'"],["queue.outbound.tls.starttls","false"],
        ["queue.outbound.tls.mta-sts","disable"],["queue.outbound.tls.dane","disable"],
        ["remote.mailpit.address","thurn-smtp"],["remote.mailpit.port","1025"],
        ["remote.mailpit.protocol","smtp"],["remote.mailpit.concurrency","10"],
        ["remote.mailpit.timeout","1m"],["remote.mailpit.tls.implicit","false"],
        ["remote.mailpit.tls.allow-invalid-certs","true"],
        ["server.allowed-ip.172.17.0.1",""]]}]' http://127.0.0.1:31880/api/settings >/dev/null
    stalwart_api http://127.0.0.1:31880/api/reload >/dev/null
}

stalwart_user() {
    # Recreating the test user clears its mailbox.
    stalwart_api -d '{"type":"domain","name":"example.com"}' http://127.0.0.1:31880/api/principal >/dev/null
    stalwart_api -X DELETE http://127.0.0.1:31880/api/principal/test >/dev/null
    stalwart_api -d '{"type":"individual","name":"test","secrets":["pass"],"emails":["test@example.com"],"roles":["user"]}' \
        http://127.0.0.1:31880/api/principal >/dev/null
}

stalwart_up() {
    stalwart_config
    if ! running "thurn-stalwart" "$STALWART_IMAGE"; then
        "$engine" rm -f thurn-stalwart >/dev/null 2>&1 || true
        # Rootless Podman needs the host UID mapped to write the fixture directory.
        set --
        if [ "$("$engine" info --format '{{.Host.Security.Rootless}}' 2>/dev/null)" = true ]; then
            set -- --userns=keep-id
        fi
        "$engine" run -d --name thurn-stalwart --network thurn-net --restart unless-stopped "$@" --user "$(id -u):$(id -g)" \
            --sysctl net.ipv4.ip_unprivileged_port_start=143 \
            -p 127.0.0.1:31880:31880 -p 127.0.0.1:31243:143 -p 127.0.0.1:31587:587 \
            -v "$DIR/stalwart:/opt/stalwart-mail" "$STALWART_IMAGE" >/dev/null
        wait_for stalwart curl -s -o /dev/null http://127.0.0.1:31880/.well-known/jmap
        stalwart_user
    fi
    # Reapply settings to recover from interrupted setup and update existing containers.
    ensure_relay_network thurn-stalwart
    stalwart_settings
}

# Run the Linux importer inside the server even on a macOS host. The seed
# directory is already mounted at /opt/stalwart-mail/seed.
import_maildir() {
    "$engine" exec thurn-stalwart /usr/local/bin/stalwart-cli -u http://127.0.0.1:31880 \
        -c admin:adminpass import messages -f maildir "$1" "/opt/stalwart-mail/seed/$2"
}

write_jmap_home() {
    mkdir -p "$DIR/home-jmap"
    install -m 600 /dev/null "$DIR/home-jmap/config.toml"
    cat > "$DIR/home-jmap/config.toml" <<'TOML'
[[account]]
name = "jtest"
[[account.identity]]
address = "test@example.com"
name = "Test User"
[account.jmap]
url = "http://127.0.0.1:31880"
user = "test"
[account.auth]
method = "password"
password = "pass"
[account.sync]
poll_interval = "1m"
TOML
}

radicale_up() {
    running "thurn-radicale" "$RADICALE_IMAGE" && { radicale_books; return; }
    mkdir -p "$DIR/radicale/config" "$DIR/radicale/data"
    printf 'test:pass\nother:pass\n' > "$DIR/radicale/users"
    cat > "$DIR/radicale/config/config" <<'CONF'
[server]
hosts = 0.0.0.0:5232
[auth]
type = htpasswd
htpasswd_filename = /config/users
htpasswd_encryption = plain
[storage]
filesystem_folder = /data/collections
[rights]
type = owner_only
CONF
    cp "$DIR/radicale/users" "$DIR/radicale/config/users"
    "$engine" rm -f thurn-radicale >/dev/null 2>&1 || true
    "$engine" run -d --name thurn-radicale --restart unless-stopped \
        -p 127.0.0.1:31232:5232 \
        -v "$DIR/radicale/config:/config:ro" -v "$DIR/radicale/data:/data" \
        "$RADICALE_IMAGE" >/dev/null
    wait_for radicale curl -s -o /dev/null http://127.0.0.1:31232/
    radicale_books
}

# An address book and a calendar for test (MKCOL is refused if they exist).
radicale_books() {
    local r=http://127.0.0.1:31232
    curl -s -o /dev/null -u test:pass -X MKCOL "$r/test/contacts/" -H 'Content-Type: application/xml' --data \
        '<?xml version="1.0"?><mkcol xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav"><set><prop><resourcetype><collection/><C:addressbook/></resourcetype><displayname>Contacts</displayname></prop></set></mkcol>'
    curl -s -o /dev/null -u test:pass -X MKCOL "$r/test/calendar/" -H 'Content-Type: application/xml' --data \
        '<?xml version="1.0"?><mkcol xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><set><prop><resourcetype><collection/><C:calendar/></resourcetype><displayname>Calendar</displayname><C:supported-calendar-component-set><C:comp name="VEVENT"/><C:comp name="VTODO"/></C:supported-calendar-component-set></prop></set></mkcol>'
}

ensure_relay_network() {
    if [ "$("$engine" inspect -f '{{if index .NetworkSettings.Networks "thurn-net"}}joined{{end}}' "$1")" != joined ]; then
        "$engine" network connect thurn-net "$1" || {
            echo "Cannot attach $1 to thurn-net. Recreate the fixtures with scripts/testserver.sh down and up." >&2
            return 1
        }
    fi
}

up() {
    "$engine" network inspect thurn-net >/dev/null 2>&1 || "$engine" network create thurn-net >/dev/null
    radicale_up
    write_jmap_home
    write_files
    if ! running "thurn-smtp" "$MAILPIT_IMAGE"; then
        "$engine" rm -f thurn-smtp >/dev/null 2>&1 || true
        "$engine" run -d --name thurn-smtp --network thurn-net --restart unless-stopped \
            -p 127.0.0.1:31025:1025 -p 127.0.0.1:31080:8025 "$MAILPIT_IMAGE" >/dev/null
    fi
    ensure_relay_network thurn-smtp
    stalwart_up
    if running "$NAME" "$DOVECOT_IMAGE"; then
        return
    fi
    "$engine" rm -f $NAME >/dev/null 2>&1 || true
    # Seeded Maildirs belong to the host user. Map that user to Dovecot's
    # vmail account so it can create indexes and subscriptions under Podman.
    set --
    rootless=$("$engine" info --format '{{.Host.Security.Rootless}}' 2>/dev/null || true)
    if [ "$rootless" = true ]; then
        set -- --userns=keep-id:uid=1000,gid=1000 --user vmail
    elif [ "$rootless" = false ] && [ "${engine##*/}" = podman ] && [ "$(uname -s)" = Darwin ]; then
        # Rootful Podman on macOS preserves host ownership on shared folders.
        # Map vmail to the seeder and keep other container IDs in the VM's high range.
        set -- --uidmap 0:100000:1000 --uidmap "1000:$(id -u):1" --uidmap 1001:101001:64535 \
               --gidmap 0:100000:1000 --gidmap "1000:$(id -g):1" --gidmap 1001:101001:64535
    fi
    "$engine" run -d --name $NAME --restart unless-stopped "$@" \
        -e USER_PASSWORD=pass \
        -p 127.0.0.1:31143:31143 \
        -v "$DIR/zz-test.conf:/etc/dovecot/conf.d/zz-test.conf:ro" \
        -v "$DIR/vmail:/srv/vmail" \
        "$DOVECOT_IMAGE" >/dev/null
    wait_for dovecot python3 -I -c "import socket; socket.create_connection(('127.0.0.1', 31143), 1).recv(10)"
}

case "${1:-up}" in
    run)
        shift
        # Keep an existing manual fixture session intact, even if stopped.
        existing=$("$engine" ps -a --format '{{.Names}}')
        if printf '%s\n' "$existing" | grep -Eq '^thurn-(dovecot|smtp|stalwart|radicale)$'; then
            echo "Thurn test containers already exist. Stop them with scripts/testserver.sh down first." >&2
            exit 1
        fi
        existing_network=no
        if "$engine" network inspect thurn-net >/dev/null 2>&1; then existing_network=yes; fi
        export THURN_CONTAINER_ENGINE="$engine"
        mkdir -p "$HOME/.cache"
        DIR=$(mktemp -d "$HOME/.cache/thurn-e2e.XXXXXXXX")
        export THURN_TESTSERVER_DIR="$DIR" THURN_TEST_GNUPG="$DIR/gnupg"
        cleanup() {
            status=$?
            # Radicale writes its data as the container's user. Only the
            # container can delete those files.
            "$engine" exec thurn-radicale rm -rf /data/collections 2>/dev/null || true
            "$HERE/testserver.sh" down || status=1
            if [ "$existing_network" = no ] && "$engine" network inspect thurn-net >/dev/null 2>&1; then
                "$engine" network rm thurn-net || status=1
            fi
            if [ -d "$DIR/gnupg" ]; then GNUPGHOME="$DIR/gnupg" gpgconf --kill all || true; fi
            rm -rf "$DIR" || status=1
            exit "$status"
        }
        trap cleanup EXIT
        trap 'exit 130' INT
        trap 'exit 143' TERM
        up
        if [ "$#" -eq 0 ]; then set -- all; fi
        # Run every group like CI, then report all failures.
        failed=
        for group in "$@"; do
            "$HERE/e2e.sh" "$group" || failed="$failed $group"
        done
        if [ -n "$failed" ]; then echo "Failed e2e groups:$failed" >&2; exit 1; fi
        ;;
    up) up ;;
    import-attachments) import_maildir "$2" att ;;
    mailbox) shift; "$engine" exec "$NAME" doveadm mailbox "$@" ;;
    seed)
        up
        rm -rf "$DIR/vmail/test" "$DIR/vmail/other" "$DIR/home/data" "$DIR/home-jmap/data"
        python3 -I "$HERE/seed_maildir.py" "$DIR/vmail/test/mail" "${2:-5000}"
        python3 -I "$HERE/seed_maildir.py" "$DIR/vmail/other/mail" 20
        # Retry: Podman machine file sharing can briefly show the replaced tree as missing.
        wait_for "dovecot subscriptions" subscribe_all
        curl -s -X DELETE http://127.0.0.1:31080/api/v1/messages >/dev/null || true
        stalwart_user
        # Stalwart caches logins by account; a recreated user needs a restart.
        "$engine" restart thurn-stalwart >/dev/null
        wait_for "stalwart restart" curl -s -o /dev/null -u test:pass http://127.0.0.1:31880/.well-known/jmap
        rm -rf "$DIR/stalwart/seed"
        python3 -I "$HERE/seed_maildir.py" "$DIR/stalwart/seed/test" "${2:-5000}" >/dev/null
        import_maildir test test >/dev/null
        # Imported JMAP mailboxes also require an explicit subscription.
        python3 -I - <<'PY'
import base64, json, urllib.request
def call(calls):
    req = urllib.request.Request("http://127.0.0.1:31880/jmap", data=json.dumps({"using": ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"], "methodCalls": calls}).encode())
    req.add_header("Authorization", "Basic " + base64.b64encode(b"test:pass").decode())
    req.add_header("Content-Type", "application/json")
    return json.load(urllib.request.urlopen(req))["methodResponses"]
session = json.load(urllib.request.urlopen(urllib.request.Request("http://127.0.0.1:31880/.well-known/jmap", headers={"Authorization": "Basic " + base64.b64encode(b"test:pass").decode()})))
acct = session["primaryAccounts"]["urn:ietf:params:jmap:mail"]
boxes = call([["Mailbox/get", {"accountId": acct, "properties": ["isSubscribed"]}, "0"]])[0][1]["list"]
update = {b["id"]: {"isSubscribed": True} for b in boxes if not b.get("isSubscribed")}
if update:
    call([["Mailbox/set", {"accountId": acct, "update": update}, "0"]])
PY
        ;;
    down) "$engine" rm -f $NAME thurn-smtp thurn-stalwart thurn-radicale ;;
    *) sed -n '2,8p' "$0"; exit 1 ;;
esac
