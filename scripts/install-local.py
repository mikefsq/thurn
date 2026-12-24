#!/usr/bin/env python3
"""Build and install Thurn for the current user (no sudo required)."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def desktop_exec(path):
    # Exec has both desktop-entry string escaping and argument quoting.
    value = str(path).replace('%', '%%')
    for char in ('\\', '"', '`', '$'):
        value = value.replace(char, '\\' + char)
    return '"' + value.replace('\\', '\\\\') + '"'


def build():
    binaries = {}
    with subprocess.Popen(
        ['cargo', 'build', '--release', '--locked', '--bin', 'thurn', '--bin', 'thurn-cli',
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
    # Even a fresh Cargo build can restore linker-signed executables from
    # its cache. Apply the configured identity after every release build.
    if sys.platform == 'darwin':
        identity = os.environ.get('THURN_CODESIGN_IDENTITY', '').strip()
        if identity and identity != '-':
            mac_sign_release(binaries, identity)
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


def mac_identity(stage, destination):
    """Keep the installed app's signer unless the user explicitly changes it."""
    identity = os.environ.get('THURN_CODESIGN_IDENTITY', '').strip()
    if identity:
        return identity
    if destination.exists():
        subprocess.run(['codesign', '--verify', '--strict', destination], check=True)
        subprocess.run(['codesign', '--display', f'--extract-certificates={stage / "cert"}',
                        destination], check=True)
        leaf = stage / 'cert0'
        if leaf.exists():
            # codesign accepts the leaf certificate's SHA-1 fingerprint as an
            # unambiguous identity selector. A missing private key must fail
            # the update rather than silently reverting to ad hoc signing.
            return hashlib.sha1(leaf.read_bytes()).hexdigest().upper()
    # A first install or an ad hoc build has no certificate to preserve.
    # Keychain search order can change, so choose by fingerprint.
    identities = subprocess.check_output(
        ['security', 'find-identity', '-v', '-p', 'codesigning'], text=True)
    developers = re.findall(r'^\s*\d+\)\s+([A-Fa-f0-9]{40})\s+"Apple Development:',
                            identities, re.MULTILINE)
    if developers:
        return min(developers)
    print('Warning: ad hoc signing can cause repeated Keychain prompts. '
          'Set THURN_CODESIGN_IDENTITY to an Apple Development identity.', file=sys.stderr)
    return '-'


def mac_sign(path, identity, identifier):
    subprocess.run(['codesign', '--force', '--sign', identity, '--identifier', identifier,
                    '--timestamp=none', path], check=True)
    subprocess.run(['codesign', '--verify', '--strict', path], check=True)


def mac_sign_release(binaries, identity):
    # Cargo can hard-link these executables to its build cache. Sign separate
    # copies and verify both before replacing either published executable.
    with tempfile.TemporaryDirectory(dir=binaries['thurn'].parent) as temporary:
        stage = Path(temporary)
        for name, identifier in [('thurn', 'dev.thurn.Mail'), ('thurn-cli', 'dev.thurn.Mail.cli')]:
            shutil.copy(binaries[name], stage / name)
            mac_sign(stage / name, identity, identifier)
        for name, path in binaries.items():
            os.replace(stage / name, path)


def mac_app(stage, binary, destination, identity, bundled_cli=None):
    """Stage a locally signed app that links to the same libraries as the CLI."""
    app = stage / 'Thurn.app'
    contents = app / 'Contents'
    resources = contents / 'Resources'
    resources.mkdir(parents=True)
    install_file(binary, contents / 'MacOS/thurn', 0o755)
    if bundled_cli is not None:
        install_file(bundled_cli, contents / 'Helpers/thurn-cli', 0o755)
    install_file(ROOT / 'packaging/rules.toml', resources / 'share/thurn/rules.toml', 0o644)
    iconset = stage / 'Thurn.iconset'
    iconset.mkdir()
    for size in (16, 32, 128, 256, 512):
        for scale, suffix in ((1, ''), (2, '@2x')):
            icon = iconset / f'icon_{size}x{size}{suffix}.png'
            # Use an opaque gray background so macOS doesn't inset the stamp.
            subprocess.run(['rsvg-convert', '-b', '#858585', '-w', str(size * scale), '-o', icon,
                            ROOT / 'packaging/dev.thurn.Mail.svg'], check=True)
    subprocess.run(['iconutil', '-c', 'icns', iconset, '-o', resources / 'Thurn.icns'], check=True)

    version = subprocess.check_output([binary, '--version'], text=True).splitlines()[0].split()[1]
    info = {
        'CFBundleIdentifier': 'dev.thurn.Mail',
        'CFBundleName': 'Thurn',
        'CFBundleExecutable': 'thurn',
        'CFBundlePackageType': 'APPL',
        'CFBundleIconFile': 'Thurn.icns',
        'CFBundleShortVersionString': version,
        'CFBundleVersion': version,
        'NSHighResolutionCapable': True,
        'CFBundleURLTypes': [dict(CFBundleURLName='Mail', CFBundleURLSchemes=['mailto'])],
        'CFBundleDocumentTypes': [
            dict(CFBundleTypeName=name, CFBundleTypeExtensions=extensions,
                 CFBundleTypeRole='Viewer', LSHandlerRank='Alternate')
            for name, extensions in [
                ('Email message', ['eml']),
                ('Calendar', ['ics', 'ical', 'icalendar', 'vcs']),
                ('Contact', ['vcf', 'vcard', 'icard']),
            ]
        ],
        # Finder does not inherit the shell PATH for GnuPG and optional filters.
        'LSEnvironment': {'PATH': '/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin'},
    }
    (contents / 'Info.plist').write_bytes(plistlib.dumps(info))
    mac_sign(app, identity, info['CFBundleIdentifier'])
    # Keep the previous bundle until its replacement is ready on the same volume.
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as tmp:
        new = Path(tmp) / 'Thurn.app'
        shutil.copytree(app, new)
        old = Path(tmp) / 'previous.app'
        if destination.exists():
            previous = plistlib.loads((destination / 'Contents/Info.plist').read_bytes())
            if previous.get('CFBundleIdentifier') != info['CFBundleIdentifier']:
                raise RuntimeError(f'Another application exists at {destination}')
            destination.rename(old)
        try:
            new.rename(destination)
        except OSError:
            if old.exists():
                old.rename(destination)
            raise
    print(f'Installed {destination}')


def install(prefix, binaries, app_dir=None, *, app_only=False):
    with tempfile.TemporaryDirectory(prefix='thurn-install-') as temporary:
        stage = Path(temporary)
        if not app_only:
            subprocess.run(['sh', str(ROOT / 'packaging/manpages.sh'),
                            str(binaries['thurn-cli'].parent), str(stage)],
                           cwd=ROOT, check=True, env={**os.environ, 'NO_GZIP': ''})
            files = [
                (ROOT / 'packaging/rules.toml', 'share/thurn/rules.toml', 0o644),
                (stage / 'thurn.1.gz', 'share/man/man1/thurn.1.gz', 0o644),
                (stage / 'thurn-cli.1.gz', 'share/man/man1/thurn-cli.1.gz', 0o644),
            ]
        if sys.platform == 'darwin':
            app = (app_dir or prefix / 'Applications') / 'Thurn.app'
            signer_source = app
            if app_only and not app.exists():
                signer_source = Path.home() / 'Applications/Thurn.app'
            identity = mac_identity(stage, signer_source)
            cli = stage / 'thurn-cli'
            install_file(binaries['thurn-cli'], cli, 0o755)
            mac_sign(cli, identity, 'dev.thurn.Mail.cli')
            if app_dir is not None:
                mac_app(stage, binaries['thurn'], app, identity, bundled_cli=cli)
                if app_only:
                    return
            else:
                # Explicit --prefix stages the CLI separately for macOS DMG packaging.
                mac_app(stage, binaries['thurn'], app, identity)
                files.append((cli, 'bin/thurn-cli', 0o755))
        else:
            desktop = (ROOT / 'packaging/dev.thurn.Mail.desktop').read_text()
            desktop = desktop.replace('Exec=thurn', 'Exec=' + desktop_exec(prefix / 'bin/thurn'))
            (stage / 'dev.thurn.Mail.desktop').write_text(desktop)
            files.extend([
                (binaries['thurn'], 'bin/thurn', 0o755),
                (binaries['thurn-cli'], 'bin/thurn-cli', 0o755),
                (stage / 'dev.thurn.Mail.desktop', 'share/applications/dev.thurn.Mail.desktop', 0o644),
                (ROOT / 'packaging/dev.thurn.Mail.svg', 'share/icons/hicolor/scalable/apps/dev.thurn.Mail.svg', 0o644),
                (ROOT / 'packaging/dev.thurn.Mail.metainfo.xml', 'share/metainfo/dev.thurn.Mail.metainfo.xml', 0o644),
            ])
        for source, relative, mode in files:
            install_file(source, prefix / relative, mode)
            print(f'Installed {prefix / relative}')
    if sys.platform == 'darwin':
        return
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
    location = parser.add_mutually_exclusive_group()
    location.add_argument('--release-only', action='store_true',
                          help='Build the macOS release binaries and sign them when configured')
    location.add_argument('--app-only', type=Path, metavar='DIR',
                          help='Build a local Thurn.app with its CLI in DIR on macOS')
    location.add_argument('--prefix', type=Path,
                          help='Installation prefix (macOS defaults to ~/Applications/Thurn.app '
                               'with the CLI inside the app, Linux to ~/.local)')
    args = parser.parse_args()
    if (args.app_only or args.release_only) and sys.platform != 'darwin':
        parser.error('--app-only and --release-only require macOS')
    if args.release_only:
        build()
        return
    prefix = (args.app_only or args.prefix or Path.home() / '.local').expanduser().absolute()
    if any(c in str(prefix) for c in '\n\r\t'):
        parser.error('Installation path must not contain newlines or tabs.')
    subprocess.run(['sh', str(ROOT / 'scripts/check-deps.sh')], cwd=ROOT, check=True)
    if args.app_only:
        install(prefix, build(), prefix, app_only=True)
        return
    install(prefix, build(), None if args.prefix else Path.home() / 'Applications')
    print('\nInstallation complete. Existing mail settings and default applications were not changed.')
    if sys.platform != 'darwin' and str(prefix / 'bin') not in os.environ.get('PATH', '').split(os.pathsep):
        print(f'Add {prefix / "bin"} to PATH to run thurn and thurn-cli from a terminal.')


if __name__ == '__main__':
    try:
        main()
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        raise SystemExit(str(error))
