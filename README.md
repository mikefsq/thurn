# Thurn

Thurn is an efficient GTK4 Linux mail, calendar, and contacts client that stores mail in maildir format, and indexes all email with SQLite to enable fast offline searches. It supports IMAP, JMAP, CalDAV, CardDAV, and Microsoft Graph. It also supports OAuth 2.0 authentication and works well with those accounts that require this.

The calendar integration works on all protocols. So CalDAV, Google Calendar, Microsoft Graph, and (draft) JMAP calendars display together and all work as expected. Mail with calendar events display the date and time of the attached event before adding it to a calendar. 

Thurn is privacy focused. It renders HTML mail without remote images and scripts in text format. It displays URLs for inspection before allowing copying or opening in a browser. It can optionally use ClamAV to scan attachments, and can filter mail locally with Bogofilter. It also allows more control over the automated messaging that happen with ical events.

[View desktop screenshots](screenshots.md)

[Privacy Statement](docs/PRIVACY.md) · [Terms of Service](docs/TERMS.md) · [License](LICENSE)

## Build and run

### Make targets

Run `make` for an incremental `dev-fast` build, `make release` for optimized
binaries, or `make help` for the complete target list. Builds do not run tests.

Both test targets run all their groups by default. To select groups, pass
a comma-separated list without spaces.

```sh
make test TESTS=keyring,maildir,blitz
make e2e TESTS=storage,graph
```

| Target | Available groups |
|---|---|
| `make test` | `workspace`, `calendar`, `crypto`, `keyring`, `maildir`, `blitz`, `gtk`, `graph` |
| `make e2e` | `storage`, `mail`, `security`, `calendar`, `graph` |

Use `make test TESTS=workspace` for the standard Cargo suite alone. The
`keyring` group uses disposable credentials in the native credential store
on macOS and Windows, and a private keyring on Linux. The `graph` group
runs core fixture tests under `make test` and server scenarios under `make e2e`.

Integration tests use a running Podman engine when available and fall back
to Docker. Set `THURN_CONTAINER_ENGINE` to choose one explicitly. The runner
starts and removes its test servers and temporary data. It stops before
setup if Thurn test containers already exist.

### Dependency maintenance

- `make outdated` reports available updates without changing `Cargo.lock`.
  Install `cargo-outdated` with `cargo install --locked cargo-outdated` for a
  table of current, compatible and latest versions of direct dependencies
  across the workspace. Without it, Cargo previews compatible updates to
  both direct and transitive dependencies.
- `make update` updates `Cargo.lock` for direct and transitive dependencies
  within the existing `Cargo.toml` version requirements. Review the changes
  with `git diff -- Cargo.lock`.

`make security` uses cargo-audit and cargo-deny. `make sbom` uses cargo-cyclonedx
and Python 3.11 or later to write CLI and desktop inventories to `target/sbom/`.
Install the three Cargo tools once with Homebrew on macOS or Cargo on any platform.

```sh
# Homebrew
brew install cargo-audit cargo-deny cargo-cyclonedx

# Cargo
cargo install --locked cargo-audit cargo-deny cargo-cyclonedx
```

### macOS packaging

Copy `config/Local.mk.example` to `config/Local.mk` to select signing identities
on this Mac. Git ignores the local file. Use `security find-identity -v -p codesigning`
to find identity names or fingerprints. Keep certificates, private keys and
notarization credentials in Keychain.

| Target | Local setting | Behavior |
|---|---|---|
| `make app` | `MAC_DEV_SIGN_ID` | Signs `target/Thurn.app` with an Apple Development identity. The app uses local Homebrew libraries. |
| `make dmg` | `MAC_SIGN_ID` | Bundles the libraries and signs the app and `target/Thurn-local.dmg` with Developer ID Application. No submission to Apple for notarization. |
| `make notarize` | `MAC_SIGN_ID` and `MAC_NOTARY_PROFILE` | Builds a fresh signed release, submits it to Apple using the named notarytool Keychain profile and staples the result to `target/Thurn.dmg`. |

Without a configured signer, `make app` tries to preserve the existing signer,
then looks for an Apple Development identity before falling back to ad hoc
signing. `make dmg` falls back to ad hoc signing. `make notarize` requires both
settings and refuses to overwrite an existing release image.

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


