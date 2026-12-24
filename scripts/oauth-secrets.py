"""Preview or update the GitHub Actions secrets used by Thurn builds."""

import argparse
from pathlib import Path
import subprocess
import tomllib


CONFIG = Path(__file__).resolve().parents[1] / ".cargo" / "oauth.local.toml"
GOOGLE = {"THURN_GOOGLE_CLIENT_ID", "THURN_GOOGLE_CLIENT_SECRET"}
NAMES = ("THURN_MICROSOFT_CLIENT_ID", *sorted(GOOGLE))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True, metavar="OWNER/REPO")
    parser.add_argument("--apply", action="store_true", help="create or overwrite secrets")
    args = parser.parse_args()
    try:
        with CONFIG.open("rb") as source:
            env = tomllib.load(source).get("env", {})
    except (OSError, tomllib.TOMLDecodeError):
        parser.error(f"Cannot read or parse {CONFIG}")

    values = {}
    for name in NAMES:
        value = env.get(name) if isinstance(env, dict) else None
        if isinstance(value, dict):
            value = value.get("value")
        if value is None:
            continue
        if not isinstance(value, str):
            parser.error(f"Expected a string for {name}")
        if value.strip():
            values[name] = value.strip()
    if GOOGLE.intersection(values) and not GOOGLE.issubset(values):
        parser.error("Set both Google fields or leave both empty")
    if not values:
        parser.error("No OAuth credentials configured")

    print(f"GitHub Actions secrets for github.com/{args.repo}")
    for name, value in values.items():
        if not args.apply:
            print(f"Would set {name}")
            continue
        try:
            subprocess.run(
                ["gh", "secret", "set", name, "--app", "actions", "--repo", f"github.com/{args.repo}"],
                input=value, text=True, check=True,
            )
        except FileNotFoundError:
            parser.error("Install the GitHub CLI (gh) first")
        except subprocess.CalledProcessError:
            raise SystemExit(f"Failed to set {name}. Earlier updates may have succeeded.") from None
        print(f"Updated {name}")


if __name__ == "__main__":
    main()
