"""Turn a staged macOS install into a relocatable Thurn.app, before signing."""
from pathlib import Path
import os
import plistlib
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
SYSTEM = ('/usr/lib/', '/System/Library/')


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def commands(binary):
    """Read Mach-O load commands, distinguishing library IDs from imports."""
    for block in output('otool', '-l', binary).split('Load command ')[1:]:
        cmd = block.split()[2]
        if cmd == 'LC_RPATH' or cmd.endswith('_DYLIB'):
            match = re.search(r'^\s+(?:name|path) (.+) \(offset \d+\)', block, re.M)
            if not match:
                raise ValueError(f'Cannot read {cmd} in {binary}')
            yield cmd, match[1]
        elif cmd == 'LC_CODE_SIGNATURE':
            yield cmd, None


def system(name):
    return name.startswith(SYSTEM) and '..' not in Path(name).parts


def relocate(contents, brew, loaders):
    # Stripping a Homebrew signature first can leave padding at the end of
    # __LINKEDIT that Apple's install_name_tool rejects. Edit the staged
    # copies intact. dmg.sh replaces all signatures after relocation.
    editor = os.environ.get('THURN_INSTALL_NAME_TOOL', 'install_name_tool')
    frameworks = contents / 'Frameworks'
    frameworks.mkdir()
    plugins = contents / 'PlugIns'
    plugins.mkdir()
    seen = {}
    kegs = set()

    def copy(source, directory, inherited=()):
        source = source.resolve(strict=True)
        if not source.is_relative_to(brew):
            raise ValueError(f'Unexpected dependency outside Homebrew: {source}')
        dest = directory / source.name
        if dest in seen:
            if seen[dest] != source:
                raise ValueError(f'Library name collision: {seen[dest]} and {source}')
            return dest
        seen[dest] = source  # Resolve cycles before traversing the next edge.
        kegs.update(p for p in source.parents if (p / 'INSTALL_RECEIPT.json').is_file())
        shutil.copyfile(source, dest)
        dest.chmod(0o755)
        rewrite(source, dest, inherited)
        return dest

    def rewrite(source, dest, inherited=()):
        loads = list(commands(source))

        def expand(name):
            return Path(name.replace('@loader_path/', f'{source.parent}/')
                        .replace('@executable_path/', f'{contents}/MacOS/'))

        paths = [expand(n) for cmd, n in loads if cmd == 'LC_RPATH'] + list(inherited)
        changes = []
        for cmd, name in loads:
            if cmd == 'LC_CODE_SIGNATURE':
                continue
            elif cmd == 'LC_RPATH':
                changes.extend(['-delete_rpath', name])
            elif cmd == 'LC_ID_DYLIB':
                changes.extend(['-id', f'@rpath/{dest.name}'])
            elif not system(name):
                if name.startswith('@rpath/'):
                    relative = name.removeprefix('@rpath/')
                    choices = [p / relative for p in (*paths, brew / 'lib')]
                    dep = next((p for p in choices if p.is_file()), None)
                else:
                    dep = expand(name)
                if not dep or not dep.is_absolute():
                    raise ValueError(f'Unresolved dependency {name} in {source}')
                lib = copy(dep, frameworks, paths)
                changes.extend(['-change', name, '@loader_path/' + os.path.relpath(lib, dest.parent)])
        if changes:
            subprocess.run([editor, *changes, dest], check=True)

    for exe in (contents / 'MacOS/thurn', contents / 'Helpers/thurn-cli'):
        rewrite(exe, exe)
    for loader in loaders:
        copy(loader, plugins)
    return kegs


def check(contents):
    """Check every shipped binary again, without resolving anything on the host."""
    frameworks = contents / 'Frameworks'
    for folder in ('MacOS', 'Helpers', 'Frameworks', 'PlugIns'):
        for binary in (contents / folder).iterdir():
            if binary.is_symlink() or not binary.is_file():
                raise ValueError(f'Unexpected code in bundle: {binary}')
            if output('lipo', '-archs', binary) != 'arm64':
                raise ValueError(f'Expected arm64 code: {binary}')
            for cmd, name in commands(binary):
                if cmd == 'LC_CODE_SIGNATURE':
                    continue
                if cmd == 'LC_ID_DYLIB' and name == '@rpath/' + binary.name:
                    continue
                if cmd != 'LC_RPATH' and system(name):
                    continue
                if cmd != 'LC_RPATH' and name.startswith('@loader_path/'):
                    dep = (binary.parent / name.removeprefix('@loader_path/')).resolve()
                    if dep.parent == frameworks.resolve() and dep.is_file():
                        continue
                raise ValueError(f'{binary}: unexpected {cmd} {name}')


def resources(dest, brew):
    share = dest / 'share'
    schemas = share / 'glib-2.0/schemas'
    schemas.mkdir(parents=True)
    kegs = set()
    for package in ('gtk4', 'gsettings-desktop-schemas'):
        keg = (brew / 'opt' / package).resolve(strict=True)
        kegs.add(keg)
        for schema in (keg / 'share/glib-2.0/schemas').glob('*.xml'):
            shutil.copyfile(schema, schemas / schema.name)
    subprocess.run(['glib-compile-schemas', '--strict', schemas], check=True)
    for package, path in [('adwaita-icon-theme', 'icons/Adwaita'),
                          ('hicolor-icon-theme', 'icons/hicolor'),
                          ('shared-mime-info', 'mime/packages')]:
        keg = (brew / 'opt' / package).resolve(strict=True)
        kegs.add(keg)
        shutil.copytree(keg / 'share' / path, share / path,
                        ignore=shutil.ignore_patterns('icon-theme.cache'))
    # Homebrew may generate its MIME cache outside the individual package.
    subprocess.run(['update-mime-database', share / 'mime'], check=True,
                   env={**os.environ, 'XDG_DATA_DIRS': str(share)})
    icons = share / 'icons/hicolor/scalable/apps'
    icons.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(ROOT / 'packaging/dev.thurn.Mail.svg', icons / 'dev.thurn.Mail.svg')
    shutil.copyfile(Path(__file__).with_name('fonts.conf'), dest / 'fonts.conf')

    # Loadable modules aren't in GTK's Mach-O dependency graph. Generate the
    # cache with the original libraries, then substitute the runtime directory.
    loader_dir = Path(output('pkg-config', '--variable=gdk_pixbuf_moduledir', 'gdk-pixbuf-2.0'))
    if not loader_dir.is_absolute():
        raise ValueError('Missing GdkPixbuf loader directory')
    loaders = sorted(p for p in loader_dir.glob('*') if p.suffix in ('.so', '.dylib'))
    cache = ''
    if loaders:
        cache = output('gdk-pixbuf-query-loaders', *loaders)
        cache = '\n'.join(line for line in cache.splitlines() if not line.startswith('#'))
        for loader in loaders:
            if f'"{loader}"' not in cache:
                raise ValueError(f'Unregistered image loader: {loader}')
            cache = cache.replace(f'"{loader}"', f'"@PLUGINS@/{loader.resolve().name}"')
        if str(brew) in cache:
            raise ValueError('Build paths remain in image loader cache')
    (dest / 'loaders.cache.in').write_text(cache + '\n\n')
    return kegs, loaders


def main(prefix, app):
    contents = app / 'Contents'
    brew = Path(output('brew', '--prefix')).resolve()
    subprocess.run(['codesign', '--remove-signature', contents.parent], check=True)
    helpers = contents / 'Helpers'
    helpers.mkdir()
    shutil.copy2(prefix / 'bin/thurn-cli', helpers / 'thurn-cli')
    info = contents / 'Info.plist'
    metadata = plistlib.loads(info.read_bytes())
    metadata.pop('LSEnvironment', None)
    info.write_bytes(plistlib.dumps(metadata))
    dest = contents / 'Resources'
    manuals = dest / 'share/man/man1'
    manuals.mkdir(parents=True)
    for name in ('thurn.1.gz', 'thurn-cli.1.gz'):
        shutil.copyfile(prefix / 'share/man/man1' / name, manuals / name)
    kegs, loaders = resources(dest, brew)
    kegs.update(relocate(contents, brew, loaders))
    licenses = dest / 'Licenses'
    licenses.mkdir()
    shutil.copyfile(ROOT / 'LICENSE', licenses / 'Thurn.txt')
    for keg in sorted(kegs):
        for path in keg.iterdir():
            if path.is_file() and path.name.upper().startswith(('COPYING', 'LICENSE', 'NOTICE', 'COPYRIGHT')):
                shutil.copyfile(path, licenses / f'{keg.parent.name}-{path.name}')
    (licenses / 'dependencies.txt').write_text(''.join(f'{p.parent.name} {p.name}\n' for p in sorted(kegs)))
    subprocess.run([sys.executable, '-I', ROOT / 'scripts/fixture.py', 'check', '--expect', 'production',
                    contents / 'MacOS/thurn', helpers / 'thurn-cli'], check=True)
    check(contents)


if __name__ == '__main__':
    main(Path(sys.argv[1]).resolve(strict=True), Path(sys.argv[2]).resolve(strict=True))
