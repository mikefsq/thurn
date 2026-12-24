"""Exercise cache reuse/invalidation with real Cargo fingerprints, without Slint compilation."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('inputs', SCRIPTS / 'ci-cache-inputs.py')
inputs = importlib.util.module_from_spec(spec)
spec.loader.exec_module(inputs)


class CargoCacheTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.target = self.root / 'target' / 'build'
        self.env = {**os.environ, 'CARGO_TARGET_DIR': str(self.target), 'CARGO_INCREMENTAL': '0'}
        self.env.pop('CARGO_ENCODED_RUSTFLAGS', None)
        self.env.pop('RUSTFLAGS', None)
        self.write('Cargo.toml', '[workspace]\nmembers=["ui","app"]\nresolver="2"\n')
        self.write('ui/Cargo.toml', '[package]\nname="thurn-slint-ui-fixture"\nversion="0.1.0"\nedition="2021"\n[features]\ninspection=[]\n')
        self.write('ui/src/lib.rs', 'pub fn ui() -> u32 { 1 }\n')
        self.write('ui/build.rs', 'fn main() { println!("cargo:rerun-if-changed=asset"); println!("cargo:rerun-if-env-changed=SLINT_STYLE"); }\n')
        self.write('ui/asset', 'one')
        self.write('app/Cargo.toml', '[package]\nname="app"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nthurn-slint-ui-fixture={path="../ui"}\n')
        self.write('app/src/main.rs', 'fn main() { println!("{}", thurn_slint_ui_fixture::ui()); }\n')
        self.run_cmd('git', 'init', '-q')
        self.run_cmd('git', 'add', '.')
        (self.root / 'scripts').mkdir()
        for name in ['ci-cargo-cache.sh', 'ci-cache-inputs.py']:
            shutil.copy(SCRIPTS / name, self.root / 'scripts' / name)
        self.run_cmd('cargo', 'generate-lockfile', '--offline')

    def write(self, name, content):
        p = self.root / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(content)
        return p

    def run_cmd(self, *args):
        return subprocess.check_output(args, cwd=self.root, env=self.env, stderr=subprocess.PIPE, text=True)

    def build(self, *args):
        lines = self.run_cmd('cargo', 'build', '--offline', '--locked', '--message-format=json', *args).splitlines()
        return {m['target']['name']: m['fresh'] for m in map(json.loads, lines) if m['reason'] == 'compiler-artifact' and m['target']['kind'] != ['custom-build']}

    def snapshot_restore(self):
        snap = self.root / 'target' / 'snapshot'
        self.run_cmd('bash', 'scripts/ci-cargo-cache.sh', 'snapshot', str(snap))
        shutil.rmtree(self.target)
        # Simulate fresh checkout timestamps.
        for p in inputs.files(self.root):
            if p.is_file():
                os.utime(p, None)
        self.run_cmd('bash', 'scripts/ci-cargo-cache.sh', 'restore', str(snap))

    def test_complete_build_reuses_fresh_checkout(self):
        self.build()
        inputs.save(self.root, self.target)
        for p in inputs.files(self.root):
            if p.is_file():
                os.utime(p, None)
        inputs.restore(self.root, self.target)
        self.assertTrue(all(self.build().values()))

    def test_backend_edit_reuses_ui_after_snapshot(self):
        self.build()
        self.snapshot_restore()
        self.write('app/src/main.rs', 'fn main() { println!("changed"); }')
        fresh = self.build()
        self.assertTrue(fresh['thurn_slint_ui_fixture'])
        self.assertFalse(fresh['app'])

    def test_ui_asset_build_script_and_source_invalidate(self):
        for name in ['ui/asset', 'ui/build.rs', 'ui/src/lib.rs']:
            with self.subTest(name=name):
                self.build()
                inputs.save(self.root, self.target)
                p = self.root / name
                p.write_text(p.read_text() + '\n// changed\n')
                os.utime(p, (1, 1))  # git archive can have an old mtime
                inputs.restore(self.root, self.target)
                self.assertFalse(self.build()['thurn_slint_ui_fixture'])

    def test_production_inspection_and_style_are_separate(self):
        self.build()
        self.assertFalse(self.build('--features', 'thurn-slint-ui-fixture/inspection')['thurn_slint_ui_fixture'])
        self.snapshot_restore()
        self.assertTrue(self.build('--features', 'thurn-slint-ui-fixture/inspection')['thurn_slint_ui_fixture'])
        self.assertTrue(self.build()['thurn_slint_ui_fixture'])
        self.env['SLINT_STYLE'] = 'fluent'
        self.assertFalse(self.build()['thurn_slint_ui_fixture'])
        self.env['RUSTFLAGS'] = '-C opt-level=1'
        self.assertFalse(self.build()['thurn_slint_ui_fixture'])

    def test_release_ui_survives_snapshot(self):
        self.build('--release')
        self.snapshot_restore()
        fresh = self.build('--release')
        self.assertTrue(fresh['thurn_slint_ui_fixture'])
        self.assertFalse(fresh['app'])

    def test_git_metadata_reused_only_when_unchanged(self):
        head = self.root / '.git' / 'HEAD'
        os.utime(head, (100, 100))
        inputs.save(self.root, self.target)
        os.utime(head, None)
        inputs.restore(self.root, self.target)
        self.assertEqual(head.stat().st_mtime, 100)
        head.write_text('ref: refs/heads/other\n')
        inputs.restore(self.root, self.target)
        self.assertGreater(head.stat().st_mtime, 100)

    def test_changed_input_is_not_timestamp_restored(self):
        p = self.root / 'ui/asset'
        os.utime(p, (100, 100))
        inputs.save(self.root, self.target)
        p.write_text('two')
        inputs.restore(self.root, self.target)
        self.assertGreater(p.stat().st_mtime, 100)


if __name__ == '__main__':
    unittest.main()
