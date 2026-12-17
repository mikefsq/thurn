#!/bin/sh
# Generate thurn(1) and thurn-cli(1). Usage: manpages.sh BIN_DIR OUT_DIR
set -eu
BIN=$1 OUT=$2
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
DATE=$(date -u +%Y-%m-%d)
esc() { sed -e 's/\\/\\e/g' -e 's/^\./\\\&./' -e "s/^'/\\\\\\&'/"; }
files_and_environment() {
    echo '.SH FILES'
    if [ "$(uname -s)" = Darwin ]; then
        cat <<'MAN'
.TP
.I "~/Library/Application Support/thurn/"
Default location of config.toml, thurn.log, mail, contacts, calendars, and the search index.
MAN
    else
        cat <<'MAN'
.TP
.I ~/.config/thurn/config.toml
User configuration file.
.TP
.I ~/.local/share/thurn/
Default directory for mail, contacts, calendars, and the search index.
.TP
.I ~/.local/state/thurn/thurn.log
Default log file.
MAN
    fi
    cat <<'MAN'
.PP
Run \fBthurn-cli paths\fR to see the active paths.
.SH CONNECTION SECURITY
Remote IMAP and SMTP servers require TLS or STARTTLS.
JMAP, Microsoft Graph, CalDAV, CardDAV and calendar feeds require HTTPS.
Only loopback services can use plain IMAP, plain SMTP or HTTP.
.SH ENVIRONMENT
.TP
.B THURN_HOME
Use config.toml and data/ under this directory. The log is written to data/thurn.log.
.TP
.B THURN_LOG
Set the log level to error, warn, info, debug, or trace.
HTTP URLs and recognized credential fields are masked at every level.
Review logs for personal information before sharing.
MAN
}
help=$("$BIN/thurn-cli" help)
{
    cat <<MAN
.TH THURN-CLI 1 "$DATE" "thurn $VERSION" "User Commands"
.SH NAME
thurn-cli \- terminal mail, calendar, and contact management
.SH SYNOPSIS
.B thurn-cli
[\fICOMMAND\fR [\fIARGUMENT\fR]...]
.SH DESCRIPTION
Run thurn-cli without arguments to open the terminal mail reader. Its
commands share settings and the mail store with the desktop app, \fBthurn\fR(1).
.SH COMMANDS
.na
.nh
MAN
    printf '%s\n' "$help" | sed '1{/^Usage:/d;}' | esc | awk '
        /^[[:space:]]*$/ { next }
        /^  thurn-cli/ { print ".br" }
        /^[A-Z]/ && !/[.]$/ { print ".SS " $0; next }
        /^[^ ]/ { print ".PP" }
        { sub(/^ +/, ""); print }
    '
    cat <<'MAN'
.SH SAVED SIGN-INS
Thurn uses the system keyring by default. Close Thurn and run
\fBthurn-cli account vault\fR to create an encrypted credential store.
Use a master password of at least 12 characters. Thurn prompts for it before
opening the profile. Existing system keyring entries remain there and you
may need to sign in again. Windows uses DPAPI for OAuth tokens.
.PP
Use \fBthurn-cli account keyring\fR to move passwords, API tokens and custom OAuth
client secrets from config.toml to the active store. Client IDs and tenant names
remain in config.toml. Thurn refuses to save new credentials if secure storage
fails. The vault covers credentials only.
.SH ATTACHMENT SCANNING
In [filters], virus defaults to "off". Set it to "daemon" for a local clamd,
"console" for clamscan, or "auto" to prefer the daemon and fall back to
clamscan for manual scans. Set autoscan to true to scan incoming downloads
when the daemon is running in daemon or automatic mode.
Thurn streams each decoded attachment over a local socket. Set
THURN_CLAMD_CONFIG to the path of clamd.conf if it is in a custom location.
.PP
\fBthurn-cli check --message MESSAGE-ID\fR checks the selected message first.
Use \fBcheck --rescan MESSAGE-ID\fR to replace its cached verdict.
Thurn fills the remaining slots with unscanned messages with attachments,
newest first. The batch_messages setting defaults to 200, including the
selected message. Set it to 1 to check only the selected message.
.SH DATABASE MAINTENANCE
\fBthurn-cli db permissions\fR restricts access to the profile, SQLite files,
and indexed mail on Linux and macOS. This repeats the one-time background
upgrade. Attached archives, custom parent folders, and files with hard links
outside the managed folders retain their permissions.
.PP
\fBthurn-cli db check\fR opens the existing SQLite database read-only.
It checks integrity and foreign keys, reports reusable space, and lists
accounts and saved sign-ins eligible for cleanup. Orphaned accounts alone do not indicate corruption.
.PP
Close Thurn and stop syncing before running \fBdb clean\fR or \fBdb vacuum\fR.
Back up the database before removing records.
\fBdb clean\fR compares stored account IDs with the current configuration.
Review the counts and type \fByes\fR to permanently remove the listed accounts'
index entries, sync state, outbox records, cached calendars and contacts.
Configured accounts (including disabled ones), local archives, local calendars,
local address books and calendar subscriptions are preserved.
Cleanup also lists orphaned OAuth token files and Thurn keyring entries, even
when their account no longer has database records. Confirming deletes the
listed sign-ins. Unlock the keyring and run \fBdb clean\fR again if needed.
Removing an account or converting it to a local archive also clears its
saved sign-ins. Credentials needed by remaining accounts stay in place.
Database maintenance leaves Maildir files and server data untouched.
.PP
With \fBaccount remove NAME \-\-purge\fR, Thurn records the removal before
deleting the managed mail cache. If interrupted, Thurn completes removal
before starting sync again. Local archives stay on disk.
.PP
SQLite reuses freed pages automatically. Run \fBdb vacuum\fR separately to
return unused space to the filesystem. Compaction can require temporary disk
space up to twice the database size.
.SH EXAMPLES
Create a calendar and address book without a server.
.PP
.nf
thurn-cli calendar new-local Plans
thurn-cli contacts new-local Friends
.fi
.PP
Create a local archive in your home directory and copy a message into it.
The original stays in its mailbox.
.PP
.nf
thurn-cli account add-local Archive "$HOME/Archive" \-\-create
thurn-cli archive 'message-id@example.org' \-\-to-local Archive \-\-copy
.fi
MAN
    files_and_environment
    printf '%s\n' '.SH SEE ALSO' '\fBthurn\fR(1)'
} > "$OUT/thurn-cli.1"
cat > "$OUT/thurn.1" <<MAN
.TH THURN 1 "$DATE" "thurn $VERSION" "User Commands"
.SH NAME
thurn \\- mail, calendars, and contacts for the desktop
.SH SYNOPSIS
.B thurn
[\\fIFILE.eml\\fR | \\fIFILE.ics\\fR | \\fIFILE.vcf\\fR | \\fImailto:URI\\fR]...
.br
.B thurn
.RB { \-\-register " | " \-\-version }
.br
.B thurn \-\-screenshot
.I FILE.png
.SH DESCRIPTION
Read mail through IMAP, JMAP, or Microsoft Graph. Create or attach a local
Maildir to archive messages and their attachments. Moving a message to a local
archive verifies the complete copy before removing it from the source folder.
.PP
If account conversion is interrupted, Thurn finishes committed changes on
the next startup before syncing. Keep the original drive connected and leave
the Maildir and config.toml unchanged until conversion finishes.
.PP
Choose + Calendar and select On this computer to create a local calendar.
Choose + Local Address Book in the address book sidebar for local contacts.
These collections live in the SQLite database. Export them as iCalendar
and vCard files before replacing the database.
.PP
Manage contacts through CardDAV, JMAP, or Microsoft Graph. Sync and edit
calendars through CalDAV, Microsoft Graph, or experimental JMAP calendar support.
Browse events by day, week, month, or year. The reader blocks remote message
content and displays link destinations.
.PP
Message files, iCalendar event files, and mailto: links open in the running application.
Open .ics, .ical, .icalendar, and legacy .vcs files to preview events before importing.
Open .vcf, .vcard, or a vCard named .icard to preview contacts and choose an address book.
.PP
On Linux, enable background operation under General, Reading and Writing in
Account Settings to keep syncing after closing all windows. Run thurn again
to reopen Mail. Choose Quit to exit.
.SH OPTIONS
.TP
.BR \-\-mail ", " \-\-calendar ", " \-\-contacts ", " \-\-settings
On Linux, open the corresponding window in the running instance or start Thurn.
.TP
.BR \-\-compose ", " \-\-new\-event ", " \-\-new\-contact
On Linux, start a new message, event or contact.
.TP
.B \-\-register
On Linux, install the desktop entry and icon in the user data directory so Thurn can
handle mailto: links, .eml messages, calendar files, and vCard contacts.
On macOS, print instructions for registering Thurn.app.
.TP
.BR \-V ", " \-\-version
Print the version and build information, then exit.
.TP
.BI "\-\-screenshot " FILE.png
Save a screenshot of the desktop app to the given path and exit.
MAN
{
    files_and_environment
    printf '%s\n' '.SH SEE ALSO' '\fBthurn-cli\fR(1)'
} >> "$OUT/thurn.1"
[ -n "${NO_GZIP:-}" ] || gzip -9nf "$OUT/thurn.1" "$OUT/thurn-cli.1"
