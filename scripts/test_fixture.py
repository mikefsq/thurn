"""Check binary selection and actual Graph requests in separate CLI processes."""
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Thread
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fixture

SCRIPT = Path(fixture.__file__)
PROD = b"thurn-build-features:;"
TEST = b"thurn-build-features:graph-fixture;"


class Recorder(BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.calls.append(self.headers.get("Authorization"))
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"id":"inbox"}')

    do_CONNECT = do_POST = do_GET

    def log_message(self, *args):
        pass


class FixtureTests(unittest.TestCase):
    def test_staged_files(self):
        with tempfile.TemporaryDirectory() as root:
            binary = Path(root) / "thurn.exe"
            for data, expected in [(None, "unknown"), (b"", "unknown"), (b"old", "unknown"),
                                   (PROD, "production"), (TEST, "fixture"), (TEST + PROD, "unknown"),
                                   (PROD + PROD, "production"), (b"thurn-build-features:new;", "unknown")]:
                if data is not None:
                    binary.write_bytes(data)
                self.assertEqual(fixture.classify(binary), expected)
                for kind in fixture.SLOTS.values():
                    cmd = [sys.executable, "-I", SCRIPT, "check", "--expect", kind, binary]
                    self.assertEqual(subprocess.run(cmd, capture_output=True).returncode == 0, expected == kind)

    @unittest.skipIf(os.name == "nt", "POSIX script stubs")
    def test_wrong_slots_and_failed_versions(self):
        with tempfile.TemporaryDirectory() as root:
            binary = Path(root) / "thurn-cli"
            for slot, marker, action in [
                ("THURN_TEST_CLI", TEST, "echo " + TEST.decode()),
                ("THURN_FIXTURE_CLI", PROD, "echo " + PROD.decode()),
                ("THURN_FIXTURE_CLI", b"old", "exit 0"),
                ("THURN_TEST_CLI", PROD, "exit 1"),
                ("THURN_TEST_CLI", PROD, "exit 0"),
                ("THURN_FIXTURE_CLI", TEST, "echo thurn"),
                ("THURN_FIXTURE_CLI", None, None),
                ("THURN_TEST_CLI", None, None),
            ]:
                if marker:
                    binary.write_text(f"#!/bin/sh\n# {marker.decode()}\n{action}\n")
                    binary.chmod(0o700)
                else:
                    binary.unlink(missing_ok=True)
                env = dict(os.environ, **{slot: str(binary)})
                result = subprocess.run([sys.executable, "-I", SCRIPT, "env", "--profile", "release"],
                                        env=env, capture_output=True, timeout=10)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, b"")

    def test_graph_overrides(self):
        slots = fixture.supplied()
        prod = slots.get("THURN_TEST_CLI") or fixture.build("dev", kind="production")
        test = slots.get("THURN_FIXTURE_CLI") or fixture.build("dev")
        with fixture.fixture_profile() as home, ThreadingHTTPServer(("127.0.0.1", 0), Recorder) as server, \
                ThreadingHTTPServer(("127.0.0.1", 0), Recorder) as proxy, ExitStack() as cleanup:
            for recorder in [server, proxy]:
                recorder.calls = []
                Thread(target=recorder.serve_forever, daemon=True).start()
                cleanup.callback(recorder.shutdown)
            url = f"http://127.0.0.1:{proxy.server_port}"
            env = fixture.environment(home, server.server_port, "dummy-bearer", HTTP_PROXY=url, HTTPS_PROXY=url,
                                      http_proxy=url, https_proxy=url, NO_PROXY="", no_proxy="")
            subprocess.run([prod, "account", "add", "me@example.test", "--provider", "microsoft",
                            "--client-id", "test-app", "--no-test"], env=env, check=True, capture_output=True)
            for binary in [prod, test]:
                for settings in [dict(THURN_GRAPH_TOKEN=None), dict(THURN_GRAPH_URL=None),
                                 dict(THURN_GRAPH_TOKEN=""), dict(THURN_GRAPH_URL="https://example.invalid")]:
                    self.refused(binary, {k: v for k, v in (env | settings).items() if v is not None})
            self.refused(prod, env)
            marker = Path(home) / ".thurn-fixture-profile"
            marker.unlink()
            self.refused(test, env)
            self.assertEqual(server.calls, [])
            marker.touch()
            subprocess.run([test, "doctor"], env=env, check=True, timeout=10, capture_output=True)
            self.assertEqual(server.calls, ["Bearer dummy-bearer"])
            self.assertEqual(proxy.calls, [])

    def refused(self, binary, env):
        result = subprocess.run([binary, "doctor"], env=env, timeout=10, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertRegex(result.stderr + result.stdout, b"fixture|marked THURN_HOME")
        self.assertNotIn(b"dummy-bearer", result.stderr + result.stdout)


if __name__ == "__main__":
    unittest.main()
