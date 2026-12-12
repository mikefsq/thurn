# Thurn

Thurn is a Linux mail, calendar, and contacts client with a GTK4 desktop app that stores mail in Maildir format, and indexes all email with SQLite to enable fast offline searches. It supports IMAP, CalDav, CardDav, JMAP and Microsoft Graph.

The Calendar integration works with CalDAV and Microsoft Graph. So retular CalDav, Google calendar and Microsoft calenders are all supported together.  

Thurn is privacy focused. It renders HTML mail without remote images and scripts in text format. It displays URLs for inspection before allowing copying or opening in a browser. It can use ClamAV to scan attachments, and can filter spam locally with Bogofilter. It also supports OpenPGP or S/MIME. 

[View desktop screenshots](screenshots.md)

## Build and run

Install Rust with Cargo, a C toolchain, and pkg-config. The default desktop build uses development libraries for GTK 4.12+, GLib 2.74+, Cairo, GdkPixbuf, Pango, GPGME, and WebKitGTK 6. The repository's x86-64 Linux build uses Clang and mold.

On Debian 13, install the native build dependencies with:

```sh
sudo apt install build-essential pkg-config libgtk-4-dev libwebkitgtk-6.0-dev libgpgme-dev libclang-dev clang mold
```

See the [Gentoo ebuild](packaging/gentoo/mail-client/thurn/thurn-9999.ebuild) for Gentoo package names. Build the release binaries with:


## Build and Install with Cargo

From the repository root

```sh
cargo build --release --locked --workspace
```

Run `./target/release/thurn` for the desktop app or `./target/release/thurn-cli` for the terminal reader. Use `./target/release/thurn-cli --help` to list commands.

To install

```sh
cargo install --locked --path crates/thurn-gui  # ~/.cargo/bin/thurn
cargo install --locked --path crates/thurn      # ~/.cargo/bin/thurn-cli
```
