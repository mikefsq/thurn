#!/bin/bash
# CI stages and tests a relocatable ad hoc build. Only the Mac releasing it
# needs the Developer ID certificate and notarytool keychain profile.
set -euo pipefail
if [[ $# != 3 || ( $1 != build && $1 != release ) || $3 != *.dmg ]]; then
    echo "Usage: $0 build INSTALL_PREFIX OUTPUT.dmg | release CI.dmg OUTPUT.dmg" >&2
    exit 2
fi
mode=$1
input=$2
output=$3
[[ ! -e "$output" ]] || { echo "Already exists: $output" >&2; exit 1; }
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
options=(--timestamp=none)
if [[ $mode == build ]]; then
    ditto "$input/Applications/Thurn.app" "$app"
    python3 "$(dirname "$0")/bundle.py" "$input" "$app"
else
    identity=${THURN_CODESIGN_IDENTITY:?Set a Developer ID Application signing identity}
    : "${THURN_NOTARY_PROFILE:?Set a notarytool keychain profile name}"
    [[ "$identity" != - ]] || exit 1
    options=(--options runtime --timestamp)
    hdiutil attach -readonly -nobrowse -mountpoint "$mount" "$input"
    mounted=yes
    codesign --verify --deep --strict "$mount/Thurn.app"
    ditto "$mount/Thurn.app" "$app"
    hdiutil detach "$mount"
    mounted=no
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
if [[ $mode == release ]]; then
    codesign --sign "$identity" --timestamp --identifier dev.thurn.Mail.dmg "$dmg"
    xcrun notarytool submit "$dmg" --keychain-profile "$THURN_NOTARY_PROFILE" --wait
    xcrun stapler staple "$dmg"
    xcrun stapler validate "$dmg"
    spctl --assess --type open --context context:primary-signature --verbose "$dmg"
fi
hdiutil verify "$dmg"
mv "$dmg" "$output"
