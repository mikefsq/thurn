# Thurn

Thurn is an efficient GTK4 Linux mail, calendar, and contacts client that stores mail in maildir format, and indexes all email with SQLite to enable fast offline searches. It supports IMAP, JMAP, CalDAV, CardDAV, and Microsoft Graph. It also supports OAuth 2.0 authentication and works well with those accounts that require this.

The calendar integration works on all protocols. So CalDAV, Google Calendar, Microsoft Graph, and (draft) JMAP calendars display together and all work as expected. Mail with calendar events display the date and time of the attached event before adding it to a calendar. 

Thurn is privacy focused. It renders HTML mail without remote images and scripts in text format. It displays URLs for inspection before allowing copying or opening in a browser. It can optionally use ClamAV to scan attachments, and can filter mail locally with Bogofilter. It also allows more control over the automated messaging that happen with ical events.

Thurn marks recognized executables, scripts, launchers, disk images and macro-enabled Office files **Save only**.
Right-click the attachment and choose **Save As** to keep a copy. Thurn also
checks filenames, declared types and file signatures before opening or dragging a file, even after a clean virus scan. Ordinary documents
and images open in your usual viewers.

[View desktop screenshots](screenshots.md)

[Privacy Statement](docs/PRIVACY.md) · [Terms of Service](docs/TERMS.md) · [License](LICENSE)

## Running in the background on Linux

Mail, Calendar and Contacts open in separate windows. By default Thurn quits
when you close the last window. To keep syncing mail and receiving reminders,
open **Account Settings → General → Reading and Writing → Background** and
select **Keep Thurn running when all windows are closed**. You can also have
Thurn start at login with its windows visible or hidden.

On desktops with a system tray, click the Thurn icon to reopen Mail.
The tray menu lists open windows by title, including message subjects.
Enable **Show upcoming events in the tray menu** to see the next five events
within 24 hours. Private events appear as **Private event**.

You can always launch Thurn again to reopen Mail, even without a tray.
Choose **Quit** to stop background sync and exit.

## Attachment scanning

ClamAV is disabled by default. Under **Reading and Writing → Mail filters**,
choose **Automatic** to prefer the daemon and fall back to `clamscan` for
manual scans. **Daemon** and **Console** use only the selected scanner.
Thurn warns at startup if the selected scanner is unavailable.

Daemon mode streams each decoded attachment directly to a local `clamd`,
reusing one connection for the scan. Thurn looks for the Unix socket or
loopback TCP port in `clamd.conf`. For a nonstandard configuration, set
`THURN_CLAMD_CONFIG` to the file path. Each attachment must fit the daemon's
`StreamMaxLength`. An interrupted or rejected scan leaves the file unchecked.

**Scan incoming attachments** uses the daemon only. It applies as complete
messages arrive, including the initial download. You can enable it when
adding your first mail account if Thurn detects the daemon.

**Scan** checks every attachment in the selected message first. Thurn fills
the rest of the batch with the newest fully downloaded messages with unchecked
attachments across accounts, in order of receipt. **Messages per scan** defaults
to 200 including the selected message. Set it to 1 to check only that message.
**Rescan Attachments** checks the selected message again with the current
signatures, then fills any remaining slots the same way.

For a different scope, right-click a message or mailbox and choose **ClamAV**.
The message command checks just that message. Folder and account commands
cover all fully downloaded mail with attachments in that folder or account.
**Scan** skips cached results. **Rescan** checks again even when the message
is unchanged. Follow progress in **Activity** or choose **Cancel Scan** in the
same menu. Completed results are retained.

If an attachment fails to scan, Thurn continues with the remaining files
and messages. **Activity** counts each affected message once. The message
stays unchecked unless ClamAV found a threat, in which case it stays blocked.
If Thurn loses its daemon connection, it reconnects before the next file.
If it cannot reconnect, the scan stops.

If ClamAV finds a threat, Thurn keeps the message readable and blocks all its
attachments. The warning names each flagged file and its position in the message.
Rescan older detections to identify the files. Search for `is:virus` to find
flagged messages.

## Saved sign-ins

Thurn uses the system keyring by default. If the keyring is unavailable at
startup, the desktop app offers to create an encrypted credential vault.
Choose **Skip for Now** if the keyring is temporarily unavailable. Thurn
will refuse to save a credential if secure storage fails.

To create a vault from the terminal, close Thurn and run
`thurn-cli account vault`. Choose a master password of at least 12 characters.
Thurn asks for it at launch and for each CLI invocation that opens the profile.
Keep a copy somewhere safe. There is no password reset. Existing system keyring
entries stay in the keyring, so you may need to sign in again. Windows continues
to protect OAuth tokens with DPAPI.

Use **Settings → General → Passwords** or `thurn-cli account keyring` to move
passwords, API tokens, and custom OAuth client secrets from older configurations
to the active store. Thurn verifies each saved credential before removing it
from `config.toml`. In Account Settings, leave the client secret blank to keep
the saved value. Changing the Google client ID requires a new secret.

Quit older versions of Thurn and thurn-cli before upgrading. Thurn now stores
OAuth sign-ins by account ID and purpose. It verifies each migrated sign-in
before removing the old copy. If several accounts could own a sign-in, Thurn
leaves it in place and asks you to sign in again. If a current sign-in and
an older copy both exist, Thurn uses the current one and keeps the other
for recovery. It reports the conflict again if the older copy changes.

Use the current version to restore new backups. Previous backups may still
contain credentials. Thurn refuses to restore a backup with an unsafe
account key, such as one containing a slash. Your current settings stay
intact. Add the affected account again in Account Settings.

The vault protects saved sign-ins. Public OAuth client IDs and tenant names
stay in the configuration file. The Google registration supplied at build time
remains part of the executable. Mail, indexes, and logs remain separate. Explicit
`password_cmd` and `token_cmd` settings still work.

## Browser sign-in and diagnostics

For OAuth sign-in, Thurn listens on a random loopback port for up to ten
minutes. Closing the Sign In dialog cancels the pending callback. If it
expires, start a new sign-in in Thurn.

By default, Thurn uses account numbers in the log and masks email addresses
and quoted subjects. Setting `[logging]` `redact = false` allows personal
details. Thurn still masks HTTP URLs and recognized credential fields and
omits raw IMAP parser input. Request references help identify repeated
errors within a profile. Review logs before sharing them. They can still
contain folder names, local paths and server diagnostics.

## Connection security

Remote IMAP and SMTP servers require TLS or STARTTLS. Thurn stops if the
TLS handshake fails. JMAP, Microsoft Graph, CardDAV, CalDAV and calendar
feeds require HTTPS. A `webcal://` feed uses HTTPS.

Local bridges and test servers can use `plain` or HTTP on `localhost`,
`127.0.0.1` or `::1`. Use `[::1]` in URLs. If an older account uses
unencrypted remote connections, cached mail stays available. Update its
server settings before syncing or sending.

## Local file permissions

On Linux and macOS, Thurn creates private directories with mode `0700` and
message files with mode `0600`. It restricts access to the profile and SQLite
files at startup. A background pass updates older managed mail after an upgrade.
Run `thurn-cli db permissions` to repeat the check.

If `config.toml` is a symbolic link, Thurn saves changes to its target.
On Linux and macOS, the target must be a private file you own. Use mode
`0600` for an editable file or `0400` for a read-only one. Thurn keeps a
`.lock` file next to the target so the GUI and CLI can safely edit it.

Thurn leaves attached archives and custom parent directories alone. A message
with a hard link outside the managed folders keeps its existing file permissions.
The private account directory still protects the cached path. File permissions
do not encrypt the mail or prevent access by other programs running as you.

## Build and run

### Linux

Install Rust with Cargo, a C toolchain, and pkg-config. The default desktop build uses development libraries for GTK 4.12+, GLib 2.74+, Cairo, GdkPixbuf, Pango, GPGME, libical, and WebKitGTK 6. The repository's x86-64 Linux build uses Clang and mold.

On Debian 13, install the native build dependencies with:

```sh
sudo apt install build-essential pkg-config libgtk-4-dev libwebkitgtk-6.0-dev libgpgme-dev libical-dev libclang-dev clang mold
```

See the [Gentoo ebuild](packaging/gentoo/mail-client/thurn/thurn-9999.ebuild) for Gentoo package names.
Check the default native build and local install requirements without installing anything:

```sh
./scripts/check-deps.sh
```

The checker reports missing tools and development libraries, checks Rust 1.91+
and library versions, and exits unsuccessfully if requirements are missing.
Custom toolchain overrides and cross-compilation are outside its scope.
From the repository root, build with

```sh
cargo build --release --locked --workspace
```

Run `./target/release/thurn` for the desktop app or `./target/release/thurn-cli` for the terminal reader. Use `./target/release/thurn-cli --help` to list commands.

To build and install both applications for your user (requires Python 3 as well
as the build dependencies above):

```sh
./scripts/install-local.py
```

This installs binaries into `~/.local/bin` and the desktop launcher, icon,
AppStream metadata and manpages under `~/.local/share`. No sudo is needed.
It runs the dependency checker before building.
Add `~/.local/bin` to your shell's `PATH` if it is not already there. The desktop
launcher uses an absolute path and does not require that PATH change.

Run the script again after updating the source to rebuild and replace the
installed files. It preserves your mail settings and default applications.
`--prefix /path/to/prefix` selects a different installation location; custom
prefixes may need additional desktop and manpage search-path configuration.

### Testing Graph locally

Run `cargo test --locked --workspace` with the default features. The full
`scripts/e2e.sh [--release]` suite uses disposable test servers and reseeds
their mailboxes. It builds and verifies two programs before running any tests.
Set `THURN_TEST_CLI` to reuse an ordinary CLI and `THURN_FIXTURE_CLI` to reuse
a Graph test CLI. Both paths are checked even with `--release`.

To run the Graph mail test alone, use

```sh
cargo build --locked -p thurn --features graph-fixture --target-dir target/fixture
THURN_FIXTURE_CLI=target/fixture/debug/thurn-cli python3 -I scripts/e2e_graph_mail.py
```

The runner supplies a temporary profile, loopback URL and test token.
Distribution builds refuse Graph test overrides.
