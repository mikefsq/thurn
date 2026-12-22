"""Select test binaries and reject fixture builds in distribution packages."""
import argparse
import json
import mmap
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
OPTIONS = ["--features", "graph-fixture"]
SLOTS = {"THURN_TEST_CLI": "production", "THURN_FIXTURE_CLI": "fixture"}
MARKER = re.compile(rb"thurn-build-features:([a-zA-Z0-9_,-]*);")


def identify(data):
    markers = set(MARKER.findall(data))
    if markers == {b""}:
        return "production"
    if markers == {b"graph-fixture"}:
        return "fixture"
    return "unknown"


def classify(path):
    """Inspect all slices of the staged binary without running it."""
    try:
        with open(path, "rb") as file, mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as data:
            return identify(data)
    except (OSError, ValueError):
        return "unknown"


def require(path, kind, *, version=False):
    actual = classify(path)
    if actual == kind and version:
        try:
            output = subprocess.check_output([path, "--version"], timeout=15)
            actual = identify(output)
        except (OSError, subprocess.SubprocessError):
            actual = "unknown"
    if actual != kind or actual == "unknown":
        raise ValueError(f"{path} is {actual}, expected a {kind} build")
    return path


def build(profile, gui=False, *, kind="fixture"):
    cmd = ["cargo", "build", "--locked", "--profile", profile, "-p", "thurn"]
    if gui:
        cmd += ["-p", "thurn-gui"]
    if kind == "fixture":
        cmd += OPTIONS
    metadata = subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT)
    target = Path(json.loads(metadata)["target_directory"])
    subprocess.run(cmd, cwd=ROOT, check=True, stdout=sys.stderr)
    directory = target / ("debug" if profile == "dev" else profile)
    # Both kinds share one target dir, so next build overwrite these paths. Copy each kind to own dir.
    stage = directory / kind
    stage.mkdir(exist_ok=True)
    suffix = ".exe" if os.name == "nt" else ""
    names = ["thurn-cli", "thurn"] if gui else ["thurn-cli"]
    for name in names:
        shutil.copy2(directory / (name + suffix), stage / (name + suffix))
    if gui:
        require(stage / ("thurn" + suffix), kind)
    return require(stage / ("thurn-cli" + suffix), kind, version=True)


def supplied():
    return {key: require(Path(os.environ[key]).resolve(), kind, version=True)
            for key, kind in SLOTS.items() if key in os.environ}


def fixture_cli():
    return supplied().get("THURN_FIXTURE_CLI") or build("dev")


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
    check = actions.add_parser("check")
    check.add_argument("--expect", choices=SLOTS.values(), required=True)
    check.add_argument("files", nargs="+", type=Path)
    env = actions.add_parser("env")
    env.add_argument("--profile", choices=["dev", "release"], required=True)
    args = parser.parse_args()
    if args.action == "check":
        for path in args.files:
            require(path, args.expect)
    else:
        binaries = supplied()
        for key, kind in SLOTS.items():
            if key not in binaries:
                binaries[key] = build(args.profile, kind=kind)
        for key, binary in binaries.items():
            print(f"{key}={shlex.quote(str(binary))}")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
