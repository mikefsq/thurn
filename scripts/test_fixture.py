"""Check binary selection and actual Graph requests in separate CLI processes."""
from contextlib import redirect_stdout
from io import StringIO
import imaplib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fixture
from e2e_lib import Checks, QuietHandler, profile_env, run, search, serve

SCRIPT = Path(fixture.__file__)
PROD = b"thurn-build-features:;"
TEST = b"thurn-build-features:graph-fixture;"


class Recorder(QuietHandler):
    def do_GET(self):
        self.server.calls.append(self.headers.get("Authorization"))
        self.send(200, {"id": "inbox"})

    do_CONNECT = do_POST = do_GET


class FixtureTests(unittest.TestCase):
    def test_independent_checks(self):
        failed = Checks()
        with redirect_stdout(StringIO()) as output:
            failed(False, "intentional failure")
            Checks().finish()
            with self.assertRaises(SystemExit) as error:
                failed.finish()
        self.assertEqual(error.exception.code, 1)
        self.assertIn("FAIL intentional failure", output.getvalue())

    def test_scenario_environment(self):
        with tempfile.TemporaryDirectory(prefix="test profile ") as home:
            env = {"VISUAL": "wrong editor", "THURN_HOME": "wrong profile"}
            code, out = run(home, "-I", "-c", "import os; print(os.getenv('THURN_HOME'), "
                            "os.getenv('EDITOR'), os.getenv('VISUAL'), input())",
                            cli=sys.executable, env=env, editor="editor", stdin="test", strip=False)
            self.assertEqual((code, out), (0, f"{home} editor None test\n"))
            self.assertEqual(env["VISUAL"], "wrong editor")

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

    def test_profile_and_mailbox_isolation(self):
        env = profile_env("isolated", THURN_HOME="other", THURN_KEYRING="1")
        self.assertEqual((env["THURN_HOME"], env["THURN_KEYRING"]), ("isolated", "0"))
        conn = Mock()
        conn.select.return_value = ("NO", [b"missing"])
        with self.assertRaisesRegex(imaplib.IMAP4.error, "SELECT.*Drafts"):
            search(conn, "Drafts", "ALL")
        conn.uid.assert_not_called()
        conn.select.return_value = ("OK", [b"0"])
        conn.uid.return_value = ("OK", [b""])
        self.assertEqual(search(conn, "Drafts", "ALL"), [])

    def test_graph_overrides(self):
        slots = fixture.supplied()
        prod = slots.get("THURN_TEST_CLI") or fixture.build("dev", kind="production")
        test = slots.get("THURN_FIXTURE_CLI") or fixture.build("dev")
        with fixture.fixture_profile() as home, serve(Recorder) as server, serve(Recorder) as proxy:
            server.calls, proxy.calls = [], []
            url = f"http://127.0.0.1:{proxy.server_port}"
            env = fixture.environment(home, server.server_port, "dummy-bearer", HTTP_PROXY=url, HTTPS_PROXY=url,
                                      http_proxy=url, https_proxy=url, NO_PROXY="", no_proxy="")
            # Keep setup noninteractive even when make e2e runs in a terminal.
            code, out = run(home, "account", "add", "me@example.test", "--provider", "microsoft",
                            "--client-id", "test-app", "--no-test", cli=prod, env=env, timeout=30)
            self.assertEqual(code, 0, out)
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

            # Plain SMTP is reserved for the loopback refusal stub in e2e_graph.
            config = Path(home) / "config.toml"
            original = config.read_text()
            def validate(cli, host="127.0.0.1", security="plain", allowed=False, graph=True):
                profile = original
                if not graph:
                    self.assertIn("receive = true", profile)
                    profile = profile.replace("receive = true", "receive = false") + """
[account.imap]
host = "outlook.office365.com"
user = "me@example.test"
"""
                config.write_text(profile.replace("smtp.office365.com", host).replace("starttls", security))
                code, out = run(home, "account", "list", cli=cli, env=env)
                self.assertEqual(code == 0, allowed, out)
                if not allowed:
                    self.assertRegex(out, "secure Microsoft server|marked THURN_HOME")

            validate(prod)
            validate(test, allowed=True)
            validate(test, graph=False)
            validate(test, host="example.invalid")
            validate(test, security="tls")
            marker.unlink()
            validate(test)

    def refused(self, binary, env):
        result = subprocess.run([binary, "doctor"], env=env, timeout=10, capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertRegex(result.stderr + result.stdout, b"fixture|marked THURN_HOME")
        self.assertNotIn(b"dummy-bearer", result.stderr + result.stdout)


if __name__ == "__main__":
    unittest.main()
