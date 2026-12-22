#!/bin/sh
# With no group, run all scenarios locally. CI runs each group in its own step
# on the same runner with the same compiled binaries and disposable servers.
set -eu
# Captured CLI prompts are invisible to the caller. Scenarios that test
# interactive commands supply their own input explicitly.
exec </dev/null
cd "$(dirname "$0")/.."
profile=dev
if [ "${1:-}" = --release ]; then profile=release; shift; fi
group=${1:-all}
case "$group" in
    all|prepare|storage|mail|security|calendar|graph) ;;
    *) echo "Unknown integration group: $group" >&2; exit 2 ;;
esac
if [ "$#" -gt 1 ]; then echo "Usage: $0 [--release] [group]" >&2; exit 2; fi

# Reject production/fixture mixups even when a single group is run on its own.
assignments=$(python3 -I scripts/fixture.py env --profile "$profile")
eval "$assignments"
export THURN_TEST_CLI THURN_FIXTURE_CLI

test_rust() {
    cargo test --locked --profile "$profile" "$@"
}

if [ "$group" = prepare ] || [ "$group" = all ]; then
    python3 -I scripts/test_fixture.py
fi
if [ "$group" = prepare ]; then
    # Populate both dependency caches before any scenario can fail.
    test_rust -p thurn-core --lib --no-run
    test_rust -p thurn-dav --test radicale --no-run
    test_rust -p thurn-core --features graph-fixture --target-dir target/fixture --no-run
    exit 0
fi

if [ "$group" = storage ] || [ "$group" = all ]; then
    python3 -I -u scripts/e2e_local_archive.py
    python3 -I -u scripts/e2e_db.py
    scripts/testserver.sh seed 2000 >/dev/null
    python3 -I -u scripts/e2e_search.py
fi

if [ "$group" = mail ] || [ "$group" = all ]; then
    scripts/testserver.sh seed 5000 >/dev/null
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
    python3 -I -u scripts/e2e_quirks.py
    python3 -I -u scripts/e2e_render.py
    python3 -I -u scripts/e2e_rules.py
fi

if [ "$group" = security ] || [ "$group" = all ]; then
    python3 -I -u scripts/e2e_attachment_scan.py
    keys=$(scripts/test_gnupg.sh)
    GNUPGHOME="$keys" test_rust -p thurn-core --lib send::recovery::tests::protected_checkpoint -- --ignored --exact
    python3 -I -u scripts/e2e_crypto.py
    python3 -I -u scripts/e2e_checks.py
fi

if [ "$group" = calendar ] || [ "$group" = all ]; then
    python3 -I -u scripts/e2e_local_pim.py
    test_rust -p thurn-dav --test radicale -- --ignored
    test_rust -p thurn-core --lib final_sync_from_radicale_before_conversion -- --ignored
    python3 -I -u scripts/e2e_contacts.py
    test_rust -p thurn-core --lib hybrid_calendar_sync_with_radicale -- --ignored
    python3 -I -u scripts/e2e_calendar.py
    python3 -I -u scripts/e2e_task_interop.py
    python3 -I -u scripts/e2e_jmap_contacts.py
    python3 -I -u scripts/e2e_jmap_calendars.py
    python3 -I -u scripts/e2e_invites.py
    python3 -I -u scripts/e2e_dav_accounts.py
fi

if [ "$group" = graph ] || [ "$group" = all ]; then
    python3 -I -u scripts/e2e_graph_mail.py
    python3 -I -u scripts/e2e_calendar_permissions.py
    python3 -I -u scripts/e2e_graph.py
fi
