#!/bin/bash
# Generate separate runtime dependency inventories for each packaged binary.
set -euo pipefail
cd "$(dirname "$0")/.."
# macOS may put its older system Python ahead of Homebrew on PATH.
python_bin=
for candidate in python3 python3.15 python3.14 python3.13 python3.12 python3.11; do
    if "$candidate" -c 'import tomllib' 2>/dev/null; then
        python_bin=$candidate
        break
    fi
done
if [[ -z "$python_bin" ]]; then
    echo "SBOM verification requires Python 3.11 or newer with tomllib on PATH." >&2
    exit 1
fi

mkdir -p target/sbom
for target in "$@"; do
    cargo metadata --locked --format-version 1 --filter-platform "$target" >/dev/null
    cargo cyclonedx --format json --spec-version 1.6 --describe binaries --target "$target"
    mv crates/thurn-slint/thurn-slint_bin.cdx.json "target/sbom/thurn-$target.cdx.json"
    mv crates/thurn-cli/thurn-cli_bin.cdx.json "target/sbom/thurn-cli-$target.cdx.json"
    "$python_bin" - "$target" <<'PY'
import json, sys, tomllib
from pathlib import Path

target = sys.argv[1]
locked = {(p["name"], p["version"]) for p in tomllib.loads(Path("Cargo.lock").read_text())["package"]}
for binary in ("thurn", "thurn-cli"):
    bom = json.loads(Path(f"target/sbom/{binary}-{target}.cdx.json").read_text())
    components = {(c["name"], c["version"]) for c in bom["components"]}
    required = {"async-imap", "reqwest", "rustls"}
    if binary == "thurn":
        required.update({"blitz-dom", "blitz-html", "blitz-paint", "slint"})
    missing = required - {name for name, version in components & locked}
    if missing or components - locked:
        sys.exit(f"{binary} {target}: missing {missing}, unlocked {components - locked}")
    print(f"{binary} {target}: verified {len(components)} components")
PY
done
