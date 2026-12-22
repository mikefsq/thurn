#!/bin/bash
# With no arguments, build and notarize a release from this checkout.
# CI can still build an ad hoc image and hand it to a signing Mac.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
if [[ $# == 0 ]]; then
    cd "$here/../.."
    mode=source
    output=target/Thurn.dmg
elif [[ $# == 1 && $1 == local ]]; then
    cd "$here/../.."
    mode=local
    output=target/Thurn-local.dmg
elif [[ $# == 3 && ( $1 == build || $1 == release ) && $3 == *.dmg ]]; then
    mode=$1
    input=$2
    output=$3
else
    echo "Usage: $0 [local | build INSTALL_PREFIX OUTPUT.dmg | release CI.dmg OUTPUT.dmg]" >&2
    exit 2
fi
[[ ! -e "$output" || ( $mode == local && -f "$output" ) ]] || { echo "Already exists: $output" >&2; exit 1; }
work=$(mktemp -d)
mount="$work/mount"
mounted=no
cleanup() {
    if [[ $mounted == yes ]]; then
        hdiutil detach "$mount" || return 1
    fi
    rm -rf "$work"
}
trap cleanup EXIT
mkdir "$work/image"
app="$work/image/Thurn.app"
identity=-
if [[ $mode == local ]]; then
    identity=${THURN_CODESIGN_IDENTITY:--}
elif [[ $mode == source || $mode == release ]]; then
    identity=${THURN_CODESIGN_IDENTITY:-}
    if [[ $mode == source && -z "$identity" ]]; then
        identity=$(security find-identity -v -p codesigning |
            awk '/"Developer ID Application:/ { id = $2; count++ } END { if (count == 1) print id }')
    fi
    if [[ -z "$identity" || "$identity" == - ]]; then
        echo "Set THURN_CODESIGN_IDENTITY to a single Developer ID Application identity." >&2
        exit 1
    fi
    if [[ $mode == source ]]; then
        THURN_NOTARY_PROFILE=${THURN_NOTARY_PROFILE:-thurn-notary}
    fi
    : "${THURN_NOTARY_PROFILE:?Set a notarytool keychain profile name}"
fi
options=(--timestamp=none)
if [[ $identity != - ]]; then
    options=(--options runtime --timestamp)
fi

if [[ $mode == source || $mode == local ]]; then
    input="$work/stage"
    brew_prefix=$(brew --prefix)
    if [[ ! -d "$brew_prefix/opt/gsettings-desktop-schemas" ]]; then
        echo "Missing desktop schemas. Run brew install gsettings-desktop-schemas" >&2
        exit 1
    fi
    export THURN_INSTALL_NAME_TOOL="${THURN_INSTALL_NAME_TOOL:-$brew_prefix/opt/llvm/bin/llvm-install-name-tool}"
    if ! command -v "$THURN_INSTALL_NAME_TOOL" >/dev/null; then
        echo "Missing $THURN_INSTALL_NAME_TOOL. Run brew install llvm" >&2
        exit 1
    fi
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,-headerpad_max_install_names"
    THURN_CODESIGN_IDENTITY=- python3 scripts/install-local.py --prefix "$input"
    mkdir -p target
fi

if [[ $mode == release ]]; then
    hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$input"
    mounted=yes
    codesign --verify --deep --strict "$mount/Thurn.app"
    ditto "$mount/Thurn.app" "$app"
    hdiutil detach "$mount"
    mounted=no
else
    ditto "$input/Applications/Thurn.app" "$app"
    python3 "$here/bundle.py" "$input" "$app"
fi

# Sign from the inside out. Do not let codesign guess which nested items
# need signing, and never edit the bundle after signing its outer wrapper.
for binary in "$app"/Contents/{Frameworks,PlugIns}/*; do
    [[ -f "$binary" ]] || continue
    codesign --force --sign "$identity" "${options[@]}" "$binary"
done
codesign --force --sign "$identity" "${options[@]}" --identifier dev.thurn.Mail.cli "$app/Contents/Helpers/thurn-cli"
codesign --force --sign "$identity" "${options[@]}" "$app"
codesign --verify --strict --deep --verbose=2 "$app"
ln -s /Applications "$work/image/Applications"
dmg="$work/Thurn.dmg"
hdiutil create -fs HFS+ -format UDZO -volname Thurn -srcfolder "$work/image" "$dmg"
if [[ $identity != - ]]; then
    codesign --sign "$identity" --timestamp --identifier dev.thurn.Mail.dmg "$dmg"
fi
if [[ $mode == source || $mode == release ]]; then
    xcrun notarytool submit "$dmg" --keychain-profile "$THURN_NOTARY_PROFILE" --wait
    xcrun stapler staple "$dmg"
    xcrun stapler validate "$dmg"
    spctl --assess --type open --context context:primary-signature --verbose "$dmg"
fi
hdiutil verify "$dmg"
mv "$dmg" "$output"
echo "Created $output"
