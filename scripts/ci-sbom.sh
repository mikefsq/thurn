#!/bin/bash
# Generate separate runtime dependency inventories for each packaged binary.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p target/sbom
for target in "$@"; do
    cargo metadata --locked --format-version 1 --filter-platform "$target" >/dev/null
    cargo cyclonedx --format json --spec-version 1.6 --describe binaries --target "$target"
    mv crates/thurn-gui/thurn_bin.cdx.json "target/sbom/thurn-$target.cdx.json"
    mv crates/thurn/thurn-cli_bin.cdx.json "target/sbom/thurn-cli-$target.cdx.json"
    python3 - "$target" <<'PY'
import json, sys, tomllib
from pathlib import Path

target = sys.argv[1]
locked = {(p["name"], p["version"]) for p in tomllib.loads(Path("Cargo.lock").read_text())["package"]}
for binary in ("thurn", "thurn-cli"):
    bom = json.loads(Path(f"target/sbom/{binary}-{target}.cdx.json").read_text())
    components = {(c["name"], c["version"]) for c in bom["components"]}
    required = {"async-imap", "reqwest", "rustls"}
    if binary == "thurn":
        if "linux" in target:
            required.add("webkit6")
        if "windows" in target:
            required.add("webview2-com")
    missing = required - {name for name, version in components & locked}
    if missing or components - locked:
        sys.exit(f"{binary} {target}: missing {missing}, unlocked {components - locked}")
    print(f"{binary} {target}: verified {len(components)} components")
PY
done
