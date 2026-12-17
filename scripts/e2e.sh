#!/bin/sh
# Run end-to-end tests against local servers, reseeding mailboxes as needed.
set -e
cd "$(dirname "$0")/.."
case "$#" in
    0) profile=dev; output_dir=debug ;;
    1) [ "$1" = --release ] || { echo "Usage: $0 [--release]" >&2; exit 2; }
       profile=release; output_dir=release ;;
    *) echo "Usage: $0 [--release]" >&2; exit 2 ;;
esac
if [ "$profile" = release ] || [ -z "${THURN_TEST_CLI:-}" ]; then
    cargo build --locked -p thurn --profile "$profile"
    target_dir=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
    export THURN_TEST_CLI="$target_dir/$output_dir/thurn-cli"
fi
python3 -I -u scripts/e2e_attachment_scan.py
python3 -I -u scripts/e2e_local_archive.py
python3 -I -u scripts/e2e_local_pim.py
python3 -I -u scripts/e2e_db.py
if command -v dbus-run-session >/dev/null && command -v gnome-keyring-daemon >/dev/null && command -v secret-tool >/dev/null; then
    sh scripts/e2e_credentials.sh
fi
scripts/testserver.sh seed 5000 >/dev/null
cargo test --locked -p thurn-dav --test radicale -- --ignored
cargo test --locked -p thurn-core final_sync_from_radicale_before_conversion -- --ignored
python3 -I -u scripts/e2e_maildir.py
scripts/testserver.sh seed 2000 >/dev/null
python3 -I -u scripts/e2e_send.py
python3 -I -u scripts/e2e_accounts.py
scripts/testserver.sh seed 2000 >/dev/null
python3 -I -u scripts/e2e_jmap.py
scripts/testserver.sh seed 2000 >/dev/null
python3 -I -u scripts/e2e_actions.py
python3 -I -u scripts/e2e_folders.py
python3 -I -u scripts/e2e_subscriptions.py
scripts/testserver.sh seed 2000 >/dev/null
python3 -I -u scripts/e2e_tags.py
python3 -I -u scripts/e2e_partial.py
scripts/testserver.sh seed 2000 >/dev/null
python3 -I -u scripts/e2e_search.py
python3 -I -u scripts/e2e_crypto.py
python3 -I -u scripts/e2e_quirks.py
python3 -I -u scripts/e2e_render.py
python3 -I -u scripts/e2e_checks.py
python3 -I -u scripts/e2e_contacts.py
python3 -I -u scripts/e2e_calendar.py
python3 -I -u scripts/e2e_jmap_contacts.py
python3 -I -u scripts/e2e_jmap_calendars.py
python3 -I -u scripts/e2e_invites.py
python3 -I -u scripts/e2e_graph_mail.py
python3 -I -u scripts/e2e_graph.py
python3 -I -u scripts/e2e_dav_accounts.py
python3 -I -u scripts/e2e_rules.py
