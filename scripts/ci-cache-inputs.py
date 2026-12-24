#!/usr/bin/env python3
"""Preserve Cargo input mtimes only for byte-identical files in a cached build."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

MANIFEST = '.thurn-inputs.json'


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def files(root):
    # Package builds use a git archive, so also support a source tree without .git.
    if (root / '.git').exists():
        names = subprocess.check_output(['git', 'ls-files', '-z'], cwd=root)
        return [root / os.fsdecode(n) for n in names.split(b'\0') if n]
    return [p for p in root.rglob('*') if 'target' not in p.relative_to(root).parts]


def git_inputs(root):
    if not (root / '.git').exists():
        return {}
    directory = Path(subprocess.check_output(['git', 'rev-parse', '--absolute-git-dir'], cwd=root, text=True).strip())
    symbolic = subprocess.run(['git', 'symbolic-ref', '-q', 'HEAD'], cwd=root, capture_output=True, text=True)
    names = ['HEAD', 'packed-refs', 'refs/tags']
    if symbolic.returncode == 0:
        names.append(symbolic.stdout.strip())
    tags = directory / 'refs/tags'
    if tags.is_dir():
        names.extend(str(p.relative_to(directory)) for p in sorted(tags.rglob('*')))
    result = {}
    for name in names:
        path = directory / name
        if path.is_dir():
            children = sorted(p for p in path.rglob('*') if p.is_file())
            value = hashlib.sha256(json.dumps([(str(p.relative_to(path)), digest(p)) for p in children]).encode()).hexdigest()
        elif path.is_file():
            value = digest(path)
        else:
            continue
        result[name] = (path, value, path.stat().st_mtime_ns)
    return result


def save(root, target):
    entries = {}
    for path in files(root):
        if path.is_file() and not path.is_symlink():
            entries[str(path.relative_to(root))] = [digest(path), path.stat().st_mtime_ns]
    target.mkdir(parents=True, exist_ok=True)
    temporary = target / (MANIFEST + ".tmp")
    temporary.write_text(json.dumps({"sources": entries, "git": {name: [value, mtime] for name, (_, value, mtime) in git_inputs(root).items()}}, sort_keys=True))
    temporary.replace(target / MANIFEST)


def restore(root, target):
    manifest = target / MANIFEST
    if not manifest.exists():
        print('Cargo inputs: no prior manifest; keeping fresh checkout timestamps')
        return
    matched = changed = 0
    saved = json.loads(manifest.read_text())
    entries = saved["sources"]
    for name, (expected, mtime) in entries.items():
        path = root / name
        if Path(name).is_absolute() or '..' in Path(name).parts:
            raise ValueError('Invalid cached input path')
        if path.is_file() and not path.is_symlink() and digest(path) == expected:
            os.utime(path, ns=(path.stat().st_atime_ns, mtime))
            matched += 1
        else:
            if path.is_file() and not path.is_symlink():
                os.utime(path, None)
            changed += 1
    # Archives may give new/changed files an old commit timestamp. They must
    # stay newer than the cached outputs even in that case.
    for path in files(root):
        if str(path.relative_to(root)) not in entries and path.is_file() and not path.is_symlink():
            os.utime(path, None)
    current_git = git_inputs(root)
    # A changed ref/tag must still rerun thurn-version. Only restore metadata
    # when the entire watched Git state matches the producer.
    if {n: v for n, (_, v, _) in current_git.items()} == {n: v for n, (v, _) in saved['git'].items()}:
        for name, (path, _, _) in current_git.items():
            os.utime(path, ns=(path.stat().st_atime_ns, saved['git'][name][1]))
    else:
        for path, _, _ in current_git.values():
            os.utime(path, None)
    print(f'Cargo inputs: reused {matched} timestamps; {changed} changed/deleted inputs remain invalidated')


if __name__ == '__main__':
    {'save': save, 'restore': restore}[sys.argv[1]](Path.cwd(), Path(sys.argv[2]))
