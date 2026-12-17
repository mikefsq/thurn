# Thurn

Thurn is an efficient GTK4 Linux mail, calendar, and contacts client that stores mail in maildir format, and indexes all email with SQLite to enable fast offline searches. It supports IMAP, JMAP, CalDAV, CardDAV, and Microsoft Graph. It also supports OAuth 2.0 authentication and works well with those accounts that require this.

The calendar integration works on all protocols. So CalDAV, Google Calendar, Microsoft Graph, and (draft) JMAP calendars display together and all work as expected. Mail with calendar events display the date and time of the attached event before adding it to a calendar. 

Thurn is privacy focused. It renders HTML mail without remote images and scripts in text format. It displays URLs for inspection before allowing copying or opening in a browser. It can optionally use ClamAV to scan attachments, and can filter mail locally with Bogofilter. It also allows more control over the automated messaging that happen with ical events.

[View desktop screenshots](screenshots.md)

[Privacy Statement](docs/PRIVACY.md) · [Terms of Service](docs/TERMS.md) · [License](LICENSE)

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
Thurn migrates old Unix OAuth token files on use and verifies the saved token
before removing the file. Previous backups may still contain credentials.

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
