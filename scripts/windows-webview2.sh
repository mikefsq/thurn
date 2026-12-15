#!/usr/bin/env bash
# GNU builds dynamically import the SDK loader. Use the x64 DLL from the
# locked webview2-com-sys build, including when cross-compiling on Linux.
set -euo pipefail
dir=${1:?Pass the Cargo debug or release output directory}
mapfile -t loaders < <(find "$dir/build" -type f -path '*/webview2-com-sys*/out/x64/WebView2Loader.dll')
if (( ${#loaders[@]} == 0 )); then
    echo "Build thurn-gui with the webview2 feature first." >&2
    exit 1
fi
for dll in "${loaders[@]:1}"; do
    if ! cmp -s "${loaders[0]}" "$dll"; then
        echo "Multiple WebView2 SDK versions in $dir. Clean webview2-com-sys and rebuild." >&2
        exit 1
    fi
done
cp "${loaders[0]}" "$dir/WebView2Loader.dll"
