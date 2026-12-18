#!/bin/sh
# Check prerequisites for the default native workspace build and local install.
# Keep native requirements aligned with packaging/debian/build-deps.txt, the Gentoo ebuild,
# macos.yml and windows.yml.
set -u
failed=0
os=$(uname -s)

missing() {
    printf 'MISSING  %s\n' "$*"
    failed=1
}

tool() {
    if command -v "$1" >/dev/null 2>&1; then
        printf 'OK       %s\n' "$1"
    else
        missing "$1 ($2)"
    fi
}

library() {
    if pkg-config --exists "$1 >= $2"; then
        printf 'OK       %s %s\n' "$1" "$(pkg-config --modversion "$1")"
    else
        missing "$1 >= $2 (development package or PKG_CONFIG_PATH)"
    fi
}

printf 'Checking the default native build and local installer dependencies...\n'
tool cc 'C compiler and development headers'
tool ar 'binutils'
tool python3 'local installer'
tool gzip 'manpage compression'
if [ "$os" = Darwin ]; then
    tool iconutil 'macOS icon conversion'
    tool rsvg-convert 'librsvg for the application icon'
    tool codesign 'local application signing'
fi

msrv=$("$(dirname "$0")/rust-version.sh" minimum) || exit 1
if rust_info=$(rustc -vV 2>/dev/null); then
    rust_version=$(printf '%s\n' "$rust_info" | sed -n 's/^release: //p')
    if printf '%s\n' "$rust_version" | awk -F. -v min="$msrv" '{
        split(min, req, ".")
        for (i = 1; i <= 3; i++)
            if ($i+0 != req[i]+0) exit ($i+0 < req[i]+0)
    }'; then
        printf 'OK       rustc %s\n' "$rust_version"
    else
        missing "Rust >= $msrv (found $rust_version); update your Rust toolchain"
    fi
    case "$rust_info" in
        *'host: x86_64-unknown-linux-gnu'*)
            tool clang 'linker configured in .cargo/config.toml'
            tool mold 'linker configured in .cargo/config.toml'
            ;;
    esac
else
    missing "working Rust >= $msrv toolchain (https://rustup.rs)"
fi
if cargo_version=$(cargo --version 2>/dev/null); then
    printf 'OK       %s\n' "$cargo_version"
else
    missing 'working Cargo (install with Rust)'
fi

if command -v pkg-config >/dev/null 2>&1; then
    library gtk4 4.12
    library glib-2.0 2.74
    library gio-2.0 2.74
    library cairo 1.14
    library cairo-gobject 1.14
    library gdk-pixbuf-2.0 2.36.8
    library pango 1.46
    library gpgme 1.13
    library gpg-error 1.12
    if [ "$os" = Darwin ]; then
        # Homebrew libical lists keg-only ICU as a private dependency.
        # Only the shared libraries are needed for the native build.
        if version=$(pkg-config --modversion 'libical >= 3.0' 2>/dev/null) &&
           dir=$(pkg-config --variable=libdir libical) && [ -f "$dir/libicalvcal.dylib" ]; then
            printf 'OK       libical %s\n' "$version"
        else
            missing 'libical >= 3.0 with libicalvcal'
        fi
    else
        library libical 3.0
        library webkitgtk-6.0 2.40
        library javascriptcoregtk-6.0 2.40
        library libsoup-3.0 3.0
    fi
else
    missing 'pkg-config (native development libraries could not be checked)'
fi

if ! command -v gpg >/dev/null 2>&1; then
    printf 'OPTIONAL GnuPG is needed at runtime for OpenPGP operations.\n'
fi

printf '\n'
if [ "$failed" -ne 0 ]; then
    printf '%s\n' \
        'Install the missing requirements, then rerun this script.' \
        'See README.md for platform-specific packages.' \
        'Nothing was installed or changed.'
    exit 1
fi
printf '%s\n' \
    'Dependency checks passed. Run ./scripts/install-local.py to build and install.' \
    'This checks prerequisites, not compilation or custom/cross-compilation setups.'
