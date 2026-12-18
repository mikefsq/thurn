#!/bin/bash
# Exercise the installed copy without the disk image or build dependencies.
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
home="$work/Test User"
app="$home/Applications/Thurn.app"
mkdir -p "$home/Applications"
ditto "$mount/Thurn.app" "$app"
hdiutil detach "$mount"
mounted=no
codesign --verify --strict --deep "$app"
gui="$app/Contents/MacOS/thurn"
cli="$app/Contents/Helpers/thurn-cli"
python3 -I "$(dirname "$0")/../../scripts/fixture.py" check --expect production "$gui" "$cli"
# Removing Homebrew from PATH alone would leave absolute dylib paths working.
cat > "$work/no-brew.sb" <<'EOF'
(version 1)
(allow default)
(deny file-read* (subpath "/opt/homebrew") (subpath "/usr/local"))
EOF
run() (
    cd "$home"
    /usr/bin/env -i HOME="$home" TMPDIR="$work/" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
        THURN_HOME="$home/Thurn Test" THURN_KEYRING=0 \
        /usr/bin/sandbox-exec -f "$work/no-brew.sb" "$@"
)
# On the build host, verify that the sandbox really blocks Homebrew.
for brew in /opt/homebrew/bin/brew /usr/local/bin/brew; do
    if [[ -r "$brew" ]] && run /bin/cat "$brew" >/dev/null 2>&1; then
        echo "Homebrew is visible to the installed app: $brew" >&2
        exit 1
    fi
done
run "$gui" --version
run "$cli" --version
archive="$work/Local archive"
run "$cli" account add-local Test "$archive" --create
printf 'From: test@example.org\r\nSubject: Portabilitycheck\r\nMessage-ID: <test@example.org>\r\nContent-Type: text/html\r\n\r\n<p>Test body</p>\r\n' > "$archive/new/fixture"
run "$cli" sync --once
run "$cli" search --ids Portabilitycheck | grep -F Portabilitycheck
run "$cli" db check
run /usr/bin/perl -e 'alarm 60; exec @ARGV or die $!' "$gui" --check-render
