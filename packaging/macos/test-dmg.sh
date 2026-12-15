#!/bin/bash
# Test the contents of the final image from a different, read-only location.
set -euo pipefail
work=$(mktemp -d)
mount="$work/Thurn test"
mounted=no
cleanup() {
    if [[ $mounted == yes ]]; then
        hdiutil detach "$mount" || return 1
    fi
    rm -rf "$work"
}
trap cleanup EXIT
hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$1"
mounted=yes
app="$mount/Thurn.app"
codesign --verify --strict --deep "$app"
gui="$app/Contents/MacOS/thurn"
cli="$app/Contents/Helpers/thurn-cli"
# Removing Homebrew from PATH alone would leave absolute dylib paths working.
cat > "$work/no-brew.sb" <<'EOF'
(version 1)
(allow default)
(deny file-read* (subpath "/opt/homebrew") (subpath "/usr/local"))
EOF
run() {
    /usr/bin/env -i HOME="$work" TMPDIR="$work/" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
        THURN_HOME="$work/Thurn Test" THURN_KEYRING=0 \
        /usr/bin/sandbox-exec -f "$work/no-brew.sb" "$@"
}
run "$gui" --version
run "$cli" --version
archive="$work/Local archive"
run "$cli" account add-local Test "$archive" --create
printf 'From: test@example.org\r\nSubject: Portabilitycheck\r\nMessage-ID: <test@example.org>\r\nContent-Type: text/html\r\n\r\n<p>Test body</p>\r\n' > "$archive/new/fixture"
run "$cli" sync --once
run "$cli" search --ids Portabilitycheck | grep -F Portabilitycheck
run "$cli" db check
run "$gui" --screenshot "$work/reader.png"
test -s "$work/reader.png"
