"""Build the test CLI and set up marked Graph fixture profiles."""
import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def build(profile, gui=False):
    # --bin without -p keeps workspace feature set, so CI dependency cache matches.
    cmd = ["cargo", "build", "--locked", "--profile", profile,
           "--features", "thurn-app/test-support", "--bin", "thurn-cli"]
    if gui:
        cmd += ["--bin", "thurn-slint"]
    metadata = subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT)
    target = Path(json.loads(metadata)["target_directory"])
    subprocess.run(cmd, cwd=ROOT, check=True, stdout=sys.stderr)
    directory = target / ("debug" if profile == "dev" else profile)
    return directory / ("thurn-cli" + (".exe" if os.name == "nt" else ""))


def fixture_cli():
    cli = os.environ.get("THURN_TEST_CLI")
    return Path(cli).resolve() if cli else build("dev")


def fixture_profile():
    profile = tempfile.TemporaryDirectory(prefix="thurn-graph-")
    (Path(profile.name) / ".thurn-fixture-profile").touch()
    return profile


def environment(home, port, token="fixture", **settings):
    return dict(os.environ, THURN_HOME=str(home), THURN_KEYRING="0", THURN_GRAPH_TOKEN=token,
                THURN_GRAPH_URL=f"http://127.0.0.1:{port}/v1.0", **settings)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(required=True, dest="action")
    env = actions.add_parser("env")
    env.add_argument("--profile", choices=["dev", "release"], required=True)
    args = parser.parse_args()
    print(f"THURN_TEST_CLI={shlex.quote(str(fixture_cli() if 'THURN_TEST_CLI' in os.environ else build(args.profile)))}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
