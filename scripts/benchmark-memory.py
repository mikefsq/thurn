#!/usr/bin/env python3
"""Run the marked 860-message desktop fixture, idle 60 seconds in Original, and sample its process tree."""
import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import shlex
import sqlite3
import subprocess
import sys
import tempfile
import time


def sample(root):
    pids, rows = [root], []
    for pid in pids:
        proc = Path('/proc') / str(pid)
        for children in (proc / 'task').glob('*/children'):
            try:
                for child in map(int, children.read_text().split()):
                    if child not in pids:
                        pids.append(child)
            except OSError:
                pass
        try:
            totals = {line.split(':')[0]: int(line.split()[1])
                      for line in (proc / 'smaps_rollup').read_text().splitlines()[1:]}
            maps, name = defaultdict(lambda: defaultdict(int)), ''
            for line in (proc / 'smaps').read_text().splitlines():
                if '-' in line.split()[0]:
                    name = ' '.join(line.split()[5:]) or '[anonymous]'
                elif line.startswith(('Rss:', 'Pss:', 'Anonymous:', 'Private_Dirty:')):
                    maps[name][line.split(':')[0]] += int(line.split()[1])
            rows.append({'pid': pid, 'exe': str((proc / 'exe').resolve()), 'metrics_kib': totals, 'maps_kib': maps})
        except OSError:
            pass
    return {'time': time.time(), 'processes': rows,
            'totals_mib': {key: sum(p['metrics_kib'][key] for p in rows) / 1024
                           for key in ('Pss', 'Rss', 'Anonymous', 'Pss_Anon', 'Pss_File', 'Pss_Shmem')}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--fixture', type=Path, default=Path.home() / '.local/share/thurn-benchmarks/flectar-like')
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--heaptrack', action='store_true')
    parser.add_argument('--latency', action='store_true', help='Measure native reader and reply redraw-dispatch stages in the isolated fixture')
    parser.add_argument('--wayland', action='store_true', help='Use the supplied Wayland display instead of forcing X11')
    parser.add_argument('--system-fonts', action='store_true', help='Use installed fonts instead of the matched eight-font fixture')
    parser.add_argument('--virtual-display', action='store_true', help='Run in a separate virtual KDE/X11 display, independent of desktop occlusion')
    parser.add_argument('--cycles', type=int, default=0, help='Open/close four native windows per cycle before the final idle sample')
    args = parser.parse_args()
    if args.virtual_display:
        # KWin supplies a private Xwayland DISPLAY to its session. Never change
        # the running desktop's display settings or use the real KWin config.
        with tempfile.TemporaryDirectory(prefix='thurn-display-') as directory:
            display = Path(directory)
            session = display / 'session.sh'
            command = [sys.executable, str(Path(__file__).resolve()),
                       *(arg for arg in sys.argv[1:] if arg != '--virtual-display')]
            session.write_text('#!/bin/sh\nexec ' + shlex.join(command) + '\n')
            session.chmod(0o700)
            env = dict(os.environ, XDG_CONFIG_HOME=str(display / 'config'), THURN_BENCHMARK_DISPLAY='virtual KDE')
            result = subprocess.run(['dbus-run-session', '--', 'kwin_wayland', '--virtual',
                '--width', '1600', '--height', '1000', '--scale', '1', '--xwayland',
                '--socket', display.name, '--no-lockscreen', '--no-global-shortcuts',
                '--no-kactivities', '--exit-with-session', str(session)], env=env)
            if result.returncode or not (args.output / 'memory.json').exists():
                raise RuntimeError('Virtual-display benchmark did not complete')
        return
    if not 0 <= args.cycles <= 1000:
        parser.error('--cycles must be between 0 and 1000')
    fixture, output = args.fixture.resolve(), args.output.resolve()
    output.mkdir(parents=True, exist_ok=False, mode=0o700)
    app = output / 'app'
    app.mkdir()
    binary = app / 'thurn'
    subprocess.run(['cp', '--reflink=auto', str(args.binary.resolve()), str(binary)], check=True)
    with binary.open('rb') as executable:
        binary_sha256 = hashlib.file_digest(executable, 'sha256').hexdigest()
    profile = output / 'profile'
    shutil.copytree(fixture / 'profile', profile)
    config = profile / 'config.toml'
    config.write_text(config.read_text().replace('[view]', '[view]\ndefault = "original"\ngpu_rendering = false', 1))
    # Use the same fixed newsletter as the GTK run. All other messages remain in the list.
    with sqlite3.connect(profile / 'data/thurn.db') as db:
        row = db.execute('SELECT id FROM messages WHERE message_id=?', ('ram-555@flectar.test',)).fetchone()
        if row is None:
            raise RuntimeError('Benchmark newsletter missing')
        count = db.execute('SELECT count(*) FROM messages').fetchone()[0]
        if count != 860:
            raise RuntimeError(f'Expected 860 messages, found {count}')
    (profile / '.thurn-memory-fixture').write_text(str(row[0]))
    subprocess.run([fixture / 'server-start.sh'], check=True)
    env = os.environ.copy()
    for key in ('WAYLAND_DISPLAY', 'WAYLAND_SOCKET', 'LD_PRELOAD', 'LD_AUDIT', 'HEAPTRACK_OUTPUT',
                'THURN_PROFILE', 'THURN_BENCHMARK_LATENCY'):
        if key not in ('WAYLAND_DISPLAY', 'WAYLAND_SOCKET') or not args.wayland:
            env.pop(key, None)
    if args.wayland and not env.get('WAYLAND_DISPLAY') and not env.get('WAYLAND_SOCKET'):
        raise RuntimeError('A Wayland display is required for --wayland')
    if args.latency:
        env.update(THURN_PROFILE='1', THURN_BENCHMARK_LATENCY='1')
    env.update(THURN_BENCHMARK_CYCLES=str(args.cycles), THURN_HOME=str(profile), THURN_KEYRING='0', SLINT_BACKEND='winit-software', SLINT_SCALE_FACTOR='1',
               XDG_CACHE_HOME=str(output / 'cache'), XDG_CONFIG_HOME=str(output / 'config'), XDG_STATE_HOME=str(output / 'state'))
    command = ['dbus-run-session', '--']
    if not args.system_fonts:
        command += [str(fixture / 'font-scope.sh')]
    if args.heaptrack:
        command += ['heaptrack', '--raw', '--record-only', '-o', str(output / 'heaptrack')]
    command += [str(binary), '--benchmark-memory']
    (output / 'conditions.json').write_text(json.dumps({'messages': count, 'fonts': 'system' if args.system_fonts else 8, 'backend': 'Wayland software' if args.wayland else 'X11 software',
        'latency': args.latency,
        'display': os.environ.get('THURN_BENCHMARK_DISPLAY', 'desktop'),
        'cycles': args.cycles, 'heaptrack': args.heaptrack, 'binary': str(args.binary.resolve()), 'binary_sha256': binary_sha256,
        'command': command}, indent=2))
    with (output / 'run.log').open('w') as log:
        process = subprocess.Popen(command, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            deadline, root, captured = time.monotonic() + 180 + args.cycles * 5, None, False
            with (output / 'timeline.jsonl').open('w') as timeline:
                while process.poll() is None and time.monotonic() < deadline:
                    ready = profile / 'render-ready.json'
                    if root is None and ready.exists():
                        try:
                            rendered = json.loads(ready.read_text())
                        except json.JSONDecodeError:
                            # The app may still be writing its short readiness record.
                            time.sleep(0.05)
                            continue
                        root = rendered['pid']
                        (output / 'render-ready.json').write_text(json.dumps(rendered, indent=2))
                    if root is not None:
                        current = sample(root)
                        progress = profile / 'soak-progress.json'
                        if progress.exists():
                            try:
                                current['soak'] = json.loads(progress.read_text())
                            except json.JSONDecodeError:
                                pass
                        for marker, filename in [('baseline-ready', 'baseline-memory.json'), ('cycles-ready', 'cycles-memory.json')]:
                            if (profile / marker).exists() and not (output / filename).exists():
                                (output / filename).write_text(json.dumps(current, indent=2))
                        timeline.write(json.dumps(current) + '\n')
                        timeline.flush()
                        if not captured and (profile / 'sample-ready').exists():
                            (output / 'memory.json').write_text(json.dumps(current, indent=2))
                            captured = True
                    time.sleep(0.5)
            if process.poll() is None:
                raise RuntimeError('Benchmark timed out; see run.log')
            if process.returncode or not captured:
                raise RuntimeError('Benchmark did not complete; see run.log')
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=10)
    print(output / 'memory.json')


if __name__ == '__main__':
    main()
