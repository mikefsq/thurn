#!/usr/bin/env python3
"""Build and install Thurn under ~/.local (no sudo required)."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def desktop_exec(path):
    # Exec has both desktop-entry string escaping and argument quoting.
    value = str(path).replace('%', '%%')
    for char in ('\\', '"', '`', '$'):
        value = value.replace(char, '\\' + char)
    return '"' + value.replace('\\', '\\\\') + '" %U'


def build():
    binaries = {}
    with subprocess.Popen(
        ['cargo', 'build', '--release', '--locked', '--workspace',
         '--message-format=json-render-diagnostics'],
        cwd=ROOT, stdout=subprocess.PIPE, text=True,
    ) as process:
        for line in process.stdout:
            message = json.loads(line)
            if message.get('reason') == 'compiler-artifact' and message.get('executable'):
                name = message['target']['name']
                if name in ('thurn', 'thurn-cli'):
                    binaries[name] = Path(message['executable'])
        if process.wait():
            raise RuntimeError('Build failed; no files installed.')
    if set(binaries) != {'thurn', 'thurn-cli'}:
        raise RuntimeError('Cargo did not produce both Thurn binaries.')
    return binaries


def install_file(source, destination, mode):
    destination.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix='.thurn-install-', dir=destination.parent)
    os.close(fd)
    try:
        shutil.copyfile(source, temporary)
        os.chmod(temporary, mode)
        # Replacing the inode also permits updating a running executable.
        os.replace(temporary, destination)
    finally:
        Path(temporary).unlink(missing_ok=True)


def install(prefix, binaries):
    with tempfile.TemporaryDirectory(prefix='thurn-install-') as temporary:
        stage = Path(temporary)
        subprocess.run(['sh', str(ROOT / 'packaging/manpages.sh'),
                        str(binaries['thurn-cli'].parent), str(stage)],
                       cwd=ROOT, check=True, env={**os.environ, 'NO_GZIP': ''})
        desktop = (ROOT / 'packaging/dev.thurn.Mail.desktop').read_text()
        desktop = desktop.replace('Exec=thurn %U', 'Exec=' + desktop_exec(prefix / 'bin/thurn'))
        (stage / 'dev.thurn.Mail.desktop').write_text(desktop)
        files = [
            (binaries['thurn'], 'bin/thurn', 0o755),
            (binaries['thurn-cli'], 'bin/thurn-cli', 0o755),
            (stage / 'dev.thurn.Mail.desktop', 'share/applications/dev.thurn.Mail.desktop', 0o644),
            (ROOT / 'packaging/dev.thurn.Mail.svg', 'share/icons/hicolor/scalable/apps/dev.thurn.Mail.svg', 0o644),
            (ROOT / 'packaging/dev.thurn.Mail.metainfo.xml', 'share/metainfo/dev.thurn.Mail.metainfo.xml', 0o644),
            (stage / 'thurn.1.gz', 'share/man/man1/thurn.1.gz', 0o644),
            (stage / 'thurn-cli.1.gz', 'share/man/man1/thurn-cli.1.gz', 0o644),
        ]
        for source, relative, mode in files:
            install_file(source, prefix / relative, mode)
            print(f'Installed {prefix / relative}')
    commands = [
        ['update-desktop-database', str(prefix / 'share/applications')],
        ['gtk-update-icon-cache', '--force', '--ignore-theme-index', str(prefix / 'share/icons/hicolor')],
    ]
    for command in commands:
        if shutil.which(command[0]):
            if subprocess.run(command).returncode:
                print(f'Warning: {command[0]} could not refresh its cache.')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--prefix', type=Path, default=Path.home() / '.local',
                        help='Installation prefix (default: ~/.local)')
    args = parser.parse_args()
    prefix = args.prefix.expanduser().absolute()
    if any(c in str(prefix) for c in '\n\r\t'):
        parser.error('Installation path must not contain newlines or tabs.')
    subprocess.run(['sh', str(ROOT / 'scripts/check-deps.sh')], cwd=ROOT, check=True)
    install(prefix, build())
    print('\nInstallation complete. Existing mail settings and default applications were not changed.')
    if str(prefix / 'bin') not in os.environ.get('PATH', '').split(os.pathsep):
        print(f'Add {prefix / "bin"} to PATH to run thurn and thurn-cli from a terminal.')


if __name__ == '__main__':
    try:
        main()
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        raise SystemExit(str(error))
