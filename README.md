# Thurn

Thurn is an efficient GTK4 Linux mail, calendar, and contacts client that stores mail in maildir format, and indexes all email with SQLite to enable fast offline searches. It supports IMAP, JMAP, CalDAV, CardDAV, and Microsoft Graph. It also supports OAuth 2.0 authentication and works well with those accounts that require this.

The calendar integration works on all protocols. So CalDAV, Google Calendar, Microsoft Graph, and (draft) JMAP calendars display together and all work as expected. Mail with calendar events display the date and time of the attached event before adding it to a calendar. 

Thurn is privacy focused. It renders HTML mail without remote images and scripts in text format. It displays URLs for inspection before allowing copying or opening in a browser. It can optionally use ClamAV to scan attachments, and can filter mail locally with Bogofilter. It also allows more control over the automated messaging that happen with ical events.

[View desktop screenshots](screenshots.md)

[Privacy Statement](docs/PRIVACY.md) · [Terms of Service](docs/TERMS.md) · [License](LICENSE)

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

For optimized local development builds with incremental compilation and LTO disabled:

```sh
cargo build --profile dev-fast --locked --workspace
./target/dev-fast/thurn
```

The first build populates a separate cache in `target/dev-fast`; subsequent edits
can reuse incremental compilation results. This profile uses optimization level 2,
16 code-generation units, and line-table debug information. Use `--release` for
shipping binaries and final performance measurements.

To build and install both applications for your user (requires Python 3 as well
as the build dependencies above):

```sh
./scripts/install-local.py
```

This installs binaries into `~/.local/bin` and the desktop launcher, icon,
AppStream metadata and manpages under `~/.local/share`.  Add `~/.local/bin` to 
your shell's `PATH` if it is not already there. 


