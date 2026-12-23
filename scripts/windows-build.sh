#!/usr/bin/env bash
# Run from the repository root in a native MSYS2 UCRT64 shell.
set -euo pipefail
test "$MSYSTEM" = UCRT64
for tool in rustc cargo gcc pkg-config gpg gpgsm; do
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
release_build=(cargo build --locked --release --bin thurn-cli --bin thurn)
if [[ ${1:-} == --compile-only ]]; then
    # Same test graph as make test, so the cache covers it.
    cargo test --locked --workspace --features thurn-app/test-support --no-run
    "${release_build[@]}"
    exit 0
fi
# Tests run through make test. Here only smoke-test the release binaries.
profile=$(mktemp -d)
export THURN_HOME="$(cygpath -aw "$profile/Thurn Résumé")"
unset THURN_KEYRING
trap 'rm -rf "$profile"' EXIT
"${release_build[@]}"
exe=target/windows/release/thurn-cli.exe
"$exe" --version
"$exe" paths
archive="$profile/Local archive"
"$exe" account add-local Test "$(cygpath -aw "$archive")" --create
printf 'From: test@example.org\r\nSubject: Portabilitycheck\r\nMessage-ID: <test@example.org>\r\nContent-Type: text/html\r\n\r\n<p>Test body</p>\r\n' > "$archive/new/fixture"
"$exe" sync --once
"$exe" search --ids Portabilitycheck | grep -F Portabilitycheck
"$exe" db check
objdump -p "$exe" | grep 'DLL Name'

desktop=target/windows/release/thurn.exe
objdump -p "$desktop" | grep 'DLL Name'
GSK_RENDERER=cairo timeout 60s "$desktop" --check-render
