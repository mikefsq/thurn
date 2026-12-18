#!/usr/bin/env python3
"""Package the x64 UCRT64 desktop and CLI without searching the host PATH for DLLs."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
NAME = "Thurn-windows-x64"
# Match the notices in WebView2/ to the x64 SDK loader in webview2-com-sys.
LOADER_SHA256 = "86545b66cdb0603bc26b626fb9ad610cb6e71f28d468f5ea66df23b03dda96d5"
# Windows OS libraries only. Fail on new imports until classified, even if the
# build machine happens to have them in System32 (e.g. a GPU vendor runtime).
SYSTEM = set("""
advapi32 bcrypt bcryptprimitives cabinet cfgmgr32 combase comctl32 comdlg32
crypt32 cryptbase d2d1 d3d11 d3d12 dcomp dnsapi dwmapi dwrite dxgi gdi32
gdiplus hid imm32 iphlpapi kernel32 kernelbase msimg32 msvcrt ncrypt normaliz
ntdll ole32 oleaut32 opengl32 powrprof propsys psapi rpcrt4 secur32 setupapi
shcore shell32 shlwapi ucrtbase user32 userenv usp10 uxtheme version
windowscodecs winhttp winmm wintrust wldap32 ws2_32 wtsapi32
""".split())


def digest(file):
    with file.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def imports(objdump, file):
    info = subprocess.check_output([objdump, '-p', file], errors='replace', text=True)
    if 'file format pei-x86-64' not in info:
        raise ValueError(f'Expected an x64 Windows binary: {file}')
    return re.findall(r'DLL Name:\s*([^\r\n]+)', info, re.I)


def dependencies(objdump, prefix, binaries):
    available = {p.name.lower(): p for p in (prefix / 'bin').glob('*.dll')}
    pending = list(binaries)
    seen = {p.name.lower() for p in pending}
    while pending:
        exe = pending.pop()
        for dll in imports(objdump, exe):
            name = dll.strip().lower()
            if name.startswith(('msys-', 'cygwin')):
                raise ValueError(f'{exe.name} requires a Unix compatibility runtime: {name}')
            if (name in seen or name == 'winspool.drv' or name.startswith(('api-ms-', 'ext-ms-'))
                    or (name.endswith('.dll') and name[:-4] in SYSTEM)):
                continue
            if name not in available:
                raise ValueError(f'Unresolved import in {exe.name}: {name}')
            seen.add(name)
            pending.append(available[name])
            yield available[name]


def install_loaders(prefix, app):
    # The loader registry must use paths relative to the installed prefix.
    base = Path('lib/gdk-pixbuf-2.0/2.10.0')
    dest = app / base / 'loaders'
    dest.mkdir(parents=True)
    modules = {p.name.lower(): p for p in (prefix / base / 'loaders').glob('*.dll')}
    registered = set()
    lines = []
    for line in (prefix / base / 'loaders.cache').read_text(encoding='utf-8').splitlines():
        if line.startswith('#'):
            continue
        if line.lower().endswith('.dll"'):
            name = re.split(r'[\\/]', line.strip('"'))[-1].lower()
            if name not in modules:
                raise ValueError(f'Missing GdkPixbuf loader: {name}')
            registered.add(name)
            line = json.dumps((base / 'loaders' / modules[name].name).as_posix())
            shutil.copy2(modules[name], dest)
        lines.append(line)
    if 'pixbufloader_svg.dll' not in registered or 'libpixbufloader-png.dll' not in registered:
        raise ValueError('GdkPixbuf registry needs SVG and PNG loaders')
    (dest.parent / 'loaders.cache').write_text('\n'.join(lines) + '\n', encoding='utf-8')
    return list(dest.glob('*.dll'))


def notices(metadata, app):
    licenses = app / 'share/licenses'
    shutil.copytree(HERE / 'WebView2', licenses / 'WebView2')
    crates = []
    for pkg in metadata['packages']:
        if not pkg['source']:
            continue
        name = f"{pkg['name']}-{pkg['version']}"
        crates.append(f"{name}  {pkg['license'] or pkg['license_file'] or 'see crate'}")
        source = Path(pkg['manifest_path']).parent
        for file in source.iterdir():
            if file.is_file() and file.name.upper().startswith(('LICENSE', 'COPYING', 'NOTICE')):
                dest = licenses / 'Rust' / name
                dest.mkdir(parents=True, exist_ok=True)
                shutil.copy2(file, dest)
    (licenses / 'Rust.txt').write_text('\n'.join(sorted(crates)) + '\n', encoding='utf-8')


def stage(args, app):
    prefix = args.prefix
    release = args.release
    bindir = app / 'bin'
    bindir.mkdir(parents=True)
    if digest(release / 'WebView2Loader.dll') != LOADER_SHA256:
        raise ValueError('WebView2 loader changed. Review the SDK notices and loader checksum.')
    binaries = [release / name for name in ('thurn.exe', 'thurn-cli.exe', 'WebView2Loader.dll')]
    binaries.extend(prefix / 'bin' / name for name in
                    ('gspawn-win64-helper.exe', 'gspawn-win64-helper-console.exe', 'gdbus.exe'))
    modules = install_loaders(prefix, app)
    for file in binaries:
        shutil.copy2(file, bindir)
    subprocess.run([sys.executable, '-I', ROOT / 'scripts/fixture.py', 'check', '--expect', 'production',
                    bindir / 'thurn.exe', bindir / 'thurn-cli.exe'], check=True)
    for file in dependencies(args.objdump, prefix, binaries + modules):
        shutil.copy2(file, bindir)

    for folder in ('etc/fonts', 'share/icons/Adwaita', 'share/libical/zoneinfo',
                   'share/libthai', 'share/licenses'):
        shutil.copytree(prefix / folder, app / folder)
    for file in ('share/glib-2.0/schemas/gschemas.compiled', 'share/icons/hicolor/index.theme'):
        (app / file).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(prefix / file, app / file)
    for license_file in (prefix / 'share/icu').glob('*/LICENSE'):
        (app / 'share/licenses/icu').mkdir(exist_ok=True)
        shutil.copy2(license_file, app / 'share/licenses/icu')
    icons = app / 'share/icons/hicolor/scalable/apps'
    icons.mkdir(parents=True)
    shutil.copy2(ROOT / 'packaging/dev.thurn.Mail.svg', icons)
    (app / 'share/thurn').mkdir()
    shutil.copy2(ROOT / 'packaging/rules.toml', app / 'share/thurn')
    shutil.copy2(ROOT / 'LICENSE', app)
    shutil.copy2(HERE / 'README.txt', app)

    metadata = json.loads(args.metadata.read_text(encoding='utf-8'))
    notices(metadata, app)
    version = next(pkg['version'] for pkg in metadata['packages'] if pkg['name'] == 'thurn-gui')
    manifest = {
        'version': version, 'commit': args.commit, 'target': 'x86_64-pc-windows-gnu',
        'ucrt64_build_packages': args.packages.read_text(encoding='utf-8').splitlines(),
        'sha256': {path.relative_to(app).as_posix(): digest(path)
                   for path in sorted(app.rglob('*')) if path.suffix.lower() in ('.exe', '.dll')},
    }
    (app / 'manifest.json').write_text(json.dumps(manifest, indent=2) + '\n', encoding='utf-8')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--prefix', type=Path, required=True, help='UCRT64 prefix')
    parser.add_argument('--release', type=Path, default=ROOT / 'target/windows/release')
    parser.add_argument('--metadata', type=Path, default=ROOT / 'target/windows/metadata.json')
    parser.add_argument('--packages', type=Path, default=ROOT / 'target/windows/packages.txt')
    parser.add_argument('--objdump', default='objdump')
    parser.add_argument('--commit', required=True)
    parser.add_argument('--output', type=Path, default=ROOT / 'dist/windows')
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    archive = args.output / (NAME + '.zip')
    with tempfile.TemporaryDirectory(dir=args.output) as tmp:
        app = Path(tmp) / 'Thurn'
        stage(args, app)
        temp = Path(tmp) / archive.name
        with zipfile.ZipFile(temp, 'w', zipfile.ZIP_DEFLATED, strict_timestamps=False) as bundle:
            for file in sorted(app.rglob('*')):
                if file.is_file():
                    bundle.write(file, file.relative_to(tmp).as_posix())
        temp.replace(archive)
    checksum = digest(archive)
    archive.with_suffix('.zip.sha256').write_text(f'{checksum}  {archive.name}\n', encoding='ascii')
    print(f'Created {archive}  SHA-256 {checksum}')


if __name__ == '__main__':
    main()
