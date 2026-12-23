#!/bin/sh
# Short paths keep GnuPG agent sockets portable.
set -eu
cd "$(dirname "$0")/.."
work=$(mktemp -d /tmp/thurn-crypto.XXXXXXXX)
export THURN_KEYRING=0 THURN_HOME="$work/profile"
keys="$work/gnupg"
if [ "${MSYSTEM:-}" = UCRT64 ]; then
    # Keep Windows GnuPG sockets and keys under the temporary directory.
    # Launch GPGME directly, as the UCRT64 spawn helper loses key listings.
    mkdir -p "$work/bin" "$work/gnupg"
    for tool in gpg gpgsm gpgconf gpg-agent gpg-connect-agent dirmngr keyboxd; do
        cp "/ucrt64/bin/$tool.exe" "$work/bin/"
    done
    cp /ucrt64/bin/libgpgme-*.dll "$work/bin/"
    export PATH="$work/bin:$PATH"
    keys="$work/home"
    THURN_HOME=$(cygpath -aw "$THURN_HOME")
    GNUPGHOME=$(cygpath -aw "$keys")
    export GNUPGHOME
    actual=$(gpgconf --list-dirs homedir | tr -d '\r')
    if [ "$(cygpath -aw "$actual")" != "$GNUPGHOME" ]; then
        echo 'GnuPG selected a home outside the test profile' >&2
        exit 1
    fi
else
    export GNUPGHOME="$keys"
fi
cleanup() {
    gpgconf --kill all || true
    rm -rf "$work"
}
trap cleanup EXIT
THURN_TEST_GNUPG="$keys" sh scripts/test_gnupg.sh
if [ "${1:-}" = --binary ]; then
    "$2" --ignored
else
    cargo test --locked --workspace --features thurn-app/test-support "$@" --test crypto_roundtrip -- --ignored --test-threads=1
    log="$work/keys.log"
    cargo test --locked --workspace --features thurn-app/test-support "$@" --bin thurn-slint \
        tools::tests::keys_are_imported_exported_and_deleted -- --ignored --exact >"$log" 2>&1 || { cat "$log"; exit 1; }
    grep -q 'test result: ok. 1 passed' "$log"
fi
