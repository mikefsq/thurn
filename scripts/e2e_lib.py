"""Standard-library helpers for the standalone, isolated Thurn scenarios."""
import base64
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer, ThreadingHTTPServer
import imaplib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
from threading import Event, Thread
import urllib.error
import urllib.request

# Loopback services exposed by testserver.sh.
HOST = "127.0.0.1"
DOVECOT_IMAP = 31143
STALWART_IMAP = 31243
SMTP = 31025
MAILPIT = f"http://{HOST}:31080/api/v1"
DAV = f"http://{HOST}:31232"
JMAP_URL = f"http://{HOST}:31880"
# Stretch failure bounds on slow runners. Sleeps that always elapse stay unscaled.
SCALE = float(os.environ.get("THURN_TEST_TIMEOUT_SCALE", "1"))


def scaled(seconds):
    return seconds * SCALE


_editor = [sys.executable, "-I", str(Path(__file__).with_name("fake_editor.py").resolve())]
FAKE_EDITOR = subprocess.list2cmdline(_editor) if os.name == "nt" else shlex.join(_editor)


class Checks:
    """Each scenario owns its failures, including when imported by another test."""

    def __init__(self):
        self.failures = 0

    def __call__(self, condition, description):
        print(("  ok   " if condition else "  FAIL ") + description)
        if not condition:
            self.failures += 1

    def finish(self):
        print(f"\n{self.failures} FAILED" if self.failures else "\nPASS")
        if self.failures:
            raise SystemExit(1)


def profile_env(home, **overrides):
    return {**os.environ, **overrides, "THURN_HOME": str(home), "THURN_KEYRING": "0"}


def run(home, *args, timeout=120, env=None, strip=True, stdin=None, editor=None, umask=-1, cli=None):
    # Graph-only scenarios pass their own binary. Import test_paths only when needed.
    if cli is None:
        from test_paths import CLI
        cli = CLI
    settings = profile_env(home, **(env or {}))
    if editor:
        settings["EDITOR"] = editor
        settings.pop("VISUAL", None)
    p = subprocess.run([cli, *args], env=settings, capture_output=True, text=True, timeout=scaled(timeout),
                       umask=umask, input=stdin, stdin=subprocess.DEVNULL if stdin is None else None)
    output = p.stdout + p.stderr
    return p.returncode, output.strip() if strip else output


def sync_daemon(cli, env, timeout=60):
    """Start `sync` and return once its first check has finished."""
    proc = subprocess.Popen([cli, "sync"], env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    ready = Event()

    def drain():  # Keep reading so status lines never fill the pipe.
        for line in proc.stdout:
            if "up to date" in line:
                ready.set()
    Thread(target=drain, daemon=True).start()
    if not ready.wait(scaled(timeout)):
        proc.terminate()
        raise TimeoutError(f"sync not up to date after {scaled(timeout)}s (exit={proc.poll()})")
    return proc


def compose(home, *args, answer="y\n", timeout=60, env=None, cli=None, **edits):
    settings = dict(env or {})
    # dash drops variables with "-" in the name, so Send-At travels as FAKE_SEND_AT.
    settings.update({f"FAKE_{k.upper().replace('-', '_')}": v for k, v in edits.items()})
    return run(home, *args, timeout=timeout, stdin=answer, editor=FAKE_EDITOR,
               env=settings, cli=cli, strip=False)[1]


def seed_dovecot(user, count, attachment_kb):
    from test_paths import CACHE, ROOT
    if not user.isalnum():
        raise ValueError("Expected a fixture username")
    root = CACHE / "vmail" / user
    if root.exists():
        shutil.rmtree(root)
    subprocess.run([sys.executable, "-I", ROOT / "scripts/seed_maildir.py", root / "mail",
                    str(count), str(attachment_kb)], check=True, capture_output=True)
    command = [ROOT / "scripts/testserver.sh", "mailbox"]
    names = subprocess.check_output([*command, "list", "-u", user], text=True)
    for name in names.splitlines():
        subprocess.run([*command, "subscribe", "-u", user, name], check=True, capture_output=True)


def imap(port=DOVECOT_IMAP, user="test"):
    conn = imaplib.IMAP4(HOST, port, timeout=scaled(30))
    conn.login(user, "pass")
    return conn


def search(conn, folder, criteria):
    status, reply = conn.select(f'"{folder}"')
    if status != "OK":
        raise imaplib.IMAP4.error(f"SELECT {folder!r} failed: {reply!r}")
    status, reply = conn.uid("SEARCH", None, criteria)
    if status != "OK":
        raise imaplib.IMAP4.error(f"SEARCH in {folder!r} failed: {reply!r}")
    return reply[0].split()


def flags(conn, uid):
    return conn.uid("FETCH", uid, "(FLAGS)")[1][0].decode()


def server_flags(conn, folder, msgid):
    uids = search(conn, folder, f'HEADER Message-ID "{msgid}"')
    return flags(conn, uids[0]) if uids else None


def boxes(conn):
    for line in conn.list()[1]:
        attrs, name = re.fullmatch(r'\((.*?)\) (?:".*?"|NIL) (.+)', line.decode()).groups()
        if "\\Noselect" not in attrs:
            yield name.strip('"')


def locations(conn, msgid):
    for name in boxes(conn):
        uids = search(conn, name, f'HEADER Message-ID "{msgid}"')
        if uids:
            yield name, uids[-1]


def files(mail, folder):
    return [str(p) for sub in ("cur", "new") for p in (Path(mail) / folder / sub).glob("*")]


def find(mail, folder, msgid, limit=3000):
    for path in files(mail, folder):
        with open(path, "rb") as fh:
            if f"Message-ID: <{msgid}>".encode() in fh.read(limit):
                return path


def add_flag(path, letter):
    """Move new mail into cur and keep flags sorted, like a Maildir client."""
    p = Path(path)
    base, _, info = p.name.partition(":2,")
    p.rename(p.parent.parent / "cur" / (base + ":2," + "".join(sorted(set(info + letter)))))


def mailpit(path, method="GET", *, raw=False, timeout=10):
    request = urllib.request.Request(MAILPIT + path, method=method)
    with urllib.request.urlopen(request, timeout=scaled(timeout)) as response:
        data = response.read()
    if data[:1] in (b"{", b"["):
        return json.loads(data)
    return data if raw else data.decode()


def dav(method, path, body=None, headers=None):
    req = urllib.request.Request(DAV + path, data=body.encode() if body else None,
                                 method=method, headers=headers or {})
    login = b"other:pass" if path.startswith("/other/") else b"test:pass"
    req.add_header("Authorization", "Basic " + base64.b64encode(login).decode())
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            return response.status, response.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def dav_hrefs(path):
    _, listing = dav("PROPFIND", path, '<?xml version="1.0"?><propfind xmlns="DAV:"><prop><getetag/></prop></propfind>', {"Depth": "1"})
    return re.findall(r"<(?:\w+:)?href>([^<]+\.ics)</", listing)


class QuietHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, value):
        self.send(200, value)

    def send(self, status, value=None, headers=None):
        body = value
        if not isinstance(value, bytes):
            body = json.dumps(value).encode() if value is not None else b""
        self.send_response(status)
        if not isinstance(value, bytes):
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        for name, item in (headers or {}).items():
            self.send_header(name, item)
        self.end_headers()
        self.wfile.write(body)


@contextmanager
def serve(handler, *, threaded=True):
    # JMAP fixtures intentionally serialize requests to their mutable state.
    server_type = ThreadingHTTPServer if threaded else HTTPServer
    with server_type((HOST, 0), handler) as server:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()
