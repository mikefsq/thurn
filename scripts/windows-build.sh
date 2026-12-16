#!/usr/bin/env bash
# Run from the repository root in a native MSYS2 UCRT64 shell.
set -euo pipefail
test "$MSYSTEM" = UCRT64
for tool in rustc cargo gcc pkg-config gpg gpgsm jq; do
    case "$(command -v "$tool")" in
        /ucrt64/bin/*) ;;
        *) echo "Missing UCRT64 tool $tool" >&2; exit 1 ;;
    esac
done
rustc -vV
cargo -V
pacman -Q
gcc -dumpmachine
pkg-config --print-errors --exists 'gpgme >= 1.13' 'gpg-error >= 1.12' 'gtk4 >= 4.12' libical
pkg-config --modversion gpgme gpg-error gtk4 libical
gpg --version
gpgsm --version

export CARGO_TARGET_DIR=target/windows
profile=$(mktemp -d)
export THURN_HOME="$(cygpath -aw "$profile/Thurn Résumé")"
unset THURN_KEYRING
trap 'rm -rf "$profile"' EXIT
packages=(-p thurn-core -p thurn-dav -p thurn-render -p thurn -p thurn-gui)
release_build=(cargo build --locked --release -p thurn --bin thurn-cli -p thurn-gui --bin thurn)
cargo check --locked "${packages[@]}" --all-targets
if [[ ${1:-} == --compile-only ]]; then
    cargo test --locked "${packages[@]}" --no-run
    "${release_build[@]}"
    exit 0
fi
bash scripts/windows-webview2.sh "$CARGO_TARGET_DIR/debug"
export PATH="$PWD/$CARGO_TARGET_DIR/debug:$PATH"
# Keep Cargo's exact test paths. Reinvoking Cargo with different package
# selections changes feature resolution and can rebuild the whole test graph.
cargo test --locked "${packages[@]}" --no-fail-fast --message-format=json-render-diagnostics |
    tee "$profile/tests.log" | sed -u '/^{"reason":/d'
test_binary() {
    local path
    path=$(jq -berR --arg name "$1" '
        fromjson? | select(.reason == "compiler-artifact" and .profile.test
            and .target.name == $name and .executable) | .executable
    ' "$profile/tests.log") || return 1
    cygpath -u "$path"
}
gui_tests=$(test_binary thurn)
core_tests=$(test_binary thurn_core)
cli_tests=$(test_binary thurn-cli)
credential_tests=$(test_binary windows_credentials)
crypto_tests=$(test_binary crypto_roundtrip)

# Run GTK tests in separate processes so each owns the GTK main thread.
for test_name in bulk::bulk_local_maildir \
    calendar::reminders::tests::local_calendar_replaces_and_cancels_queued_alerts \
    list::tests::flexible_columns_fit_the_visible_pane \
    list::tests::paged_swaps_and_deltas_keep_live_rows; do
    # Let Thurn create the profile with its private Windows ACL.
    THURN_HOME="$(cygpath -aw "$profile/${test_name##*::}")" GSK_RENDERER=cairo \
        "$gui_tests" "$test_name" --ignored --exact
done
# Fail if the native renderer silently falls back to text.
GSK_RENDERER=cairo "$gui_tests" htmlview::tests::webview2_reader --ignored --exact
for TZ in UTC America/New_York Europe/Berlin; do
    export TZ
    "$core_tests" calendar
    "$cli_tests" calendar
done
unset TZ
rustc --edition 2024 crates/thurn-core/tests/fixtures/filter.rs -o "$profile/filter.exe"
THURN_TEST_FILTER="$(cygpath -aw "$profile/filter.exe")" "$core_tests" windows_filter_processes --ignored
THURN_KEYRING=1 "$credential_tests" --ignored
"${release_build[@]}"
bash scripts/windows-webview2.sh "$CARGO_TARGET_DIR/release"
exe=target/windows/release/thurn-cli.exe
"$exe" --version
"$exe" paths
archive="$profile/Local archive"
"$exe" account add-local Test "$(cygpath -aw "$archive")" --create
printf 'From: test@example.org\r\nSubject: Portabilitycheck\r\nMessage-ID: <test@example.org>\r\n\r\nTest body\r\n' > "$archive/new/fixture"
"$exe" sync --once
"$exe" search --ids Portabilitycheck | grep -F Portabilitycheck
"$exe" db check
objdump -p "$exe" | grep 'DLL Name'

# Exercise the reader against the same offline Maildir. The screenshot
# command closes the window once GTK has rendered the selected message.
desktop=target/windows/release/thurn.exe
objdump -p "$desktop" | grep 'DLL Name'
GSK_RENDERER=cairo timeout 60s "$desktop" --screenshot "$(cygpath -aw "$profile/reader.png")"
test -s "$profile/reader.png"

# Some Windows GnuPG distributions use a home beside the binaries even
# when GNUPGHOME is set. Keep both locations inside this test run.
# UCRT64 places agent sockets in gnupg even when the keyring lives in home.
mkdir -p "$profile/crypto/bin" "$profile/crypto/gnupg"
# Use GPGME's direct process launcher. The UCRT64 gpgme-w32spawn helper
# loses the key listing when it passes handles to GnuPG.
cp /ucrt64/bin/{gpg,gpgsm,gpgconf,gpg-agent,gpg-connect-agent,dirmngr,keyboxd}.exe \
    /ucrt64/bin/libgpgme-*.dll "$profile/crypto/bin/"
export PATH="$profile/crypto/bin:$PATH"
keys="$profile/crypto/home"
export GNUPGHOME="$(cygpath -aw "$keys")"
actual=$(gpgconf --list-dirs homedir | tr -d '\r')
if [[ "$(cygpath -aw "$actual")" != "$GNUPGHOME" ]]; then
    echo 'GnuPG selected a home outside the test profile' >&2
    exit 1
fi
trap 'gpgconf --kill all || true; rm -rf "$profile"' EXIT
THURN_TEST_GNUPG="$keys" bash scripts/test_gnupg.sh
"$crypto_tests" --ignored
