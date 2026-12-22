#!/bin/sh
# Exercise a local CLI or the installed Linux CLI and desktop without a server or access to a user profile.
set -eu
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export THURN_HOME="$work/Thurn Test" THURN_KEYRING=0
archive="$work/Local archive"
cli=thurn-cli
if [ "${1:-}" = --cli-only ]; then cli=${THURN_TEST_CLI:?}; fi
case "$(uname -s)" in
    MINGW*|MSYS*)
        THURN_HOME=$(cygpath -aw "$THURN_HOME")
        cli=$(cygpath -u "$cli") ;;
esac
"$cli" account add-local Test "$archive" --create
printf 'From: test@example.org\r\nSubject: Portabilitycheck\r\nMessage-ID: <test@example.org>\r\nContent-Type: text/plain\r\n\r\nTest body\r\n' > "$archive/new/fixture"
"$cli" sync --once
"$cli" search --ids Portabilitycheck | grep -F Portabilitycheck
"$cli" db check
if [ "${1:-}" = --cli-only ]; then exit 0; fi
# Docker can block nested user namespaces. Render plain mail here and
# exercise sandboxed HTML on the native Linux runner.
export GTK_A11Y=none GSK_RENDERER=cairo GDK_BACKEND=x11 XDG_RUNTIME_DIR="$work"
dbus-run-session -- xvfb-run -a timeout 60s thurn --check-render
