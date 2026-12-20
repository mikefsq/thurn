#!/bin/sh
# Run end-to-end tests against local servers, reseeding mailboxes as needed.
# THURN_TEST_CLI is production. THURN_FIXTURE_CLI uses --features graph-fixture
# --target-dir target/fixture. Build missing slots and verify both before seeding.
set -eu
cd "$(dirname "$0")/.."
case "$#" in
    0) profile=dev ;;
    1) [ "$1" = --release ] || { echo "Usage: $0 [--release]" >&2; exit 2; }
       profile=release ;;
    *) echo "Usage: $0 [--release]" >&2; exit 2 ;;
esac
assignments=$(python3 -I scripts/fixture.py env --profile "$profile")
eval "$assignments"
export THURN_TEST_CLI THURN_FIXTURE_CLI
python3 -I scripts/test_fixture.py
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
python3 -I -u scripts/e2e_recovery.py
scripts/testserver.sh seed 2000 >/dev/null
python3 -I -u scripts/e2e_actions.py
python3 -I -u scripts/e2e_folders.py
python3 -I -u scripts/e2e_subscriptions.py
scripts/testserver.sh seed 2000 >/dev/null
python3 -I -u scripts/e2e_tags.py
python3 -I -u scripts/e2e_partial.py
scripts/testserver.sh seed 2000 >/dev/null
python3 -I -u scripts/e2e_search.py
GNUPGHOME=$(scripts/test_gnupg.sh) cargo test --locked -p thurn-core send::recovery::tests::protected_checkpoint -- --ignored --exact
python3 -I -u scripts/e2e_crypto.py
python3 -I -u scripts/e2e_quirks.py
python3 -I -u scripts/e2e_render.py
python3 -I -u scripts/e2e_checks.py
python3 -I -u scripts/e2e_contacts.py
cargo test --locked -p thurn-core --lib hybrid_calendar_sync_with_radicale -- --ignored
python3 -I -u scripts/e2e_calendar.py
python3 -I -u scripts/e2e_task_interop.py
python3 -I -u scripts/e2e_jmap_contacts.py
python3 -I -u scripts/e2e_jmap_calendars.py
python3 -I -u scripts/e2e_invites.py
python3 -I -u scripts/e2e_graph_mail.py
python3 -I -u scripts/e2e_calendar_permissions.py
python3 -I -u scripts/e2e_graph.py
python3 -I -u scripts/e2e_dav_accounts.py
python3 -I -u scripts/e2e_rules.py
