"""Cut loopback sync connections, then resume the same profile in a new process.
Graph's equivalent fault injection lives in e2e_graph_mail.recovery.
"""
from contextlib import contextmanager
from http.client import HTTPResponse
from pathlib import Path
import select
import socket
import socketserver
import sqlite3
import sys
import tempfile
import threading
from urllib.parse import urlsplit
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parent))
import e2e_lib as lib


class Relay(socketserver.BaseRequestHandler):
    def handle(self):
        client = self.request
        with socket.create_connection((lib.HOST, self.server.port), timeout=10) as peer:
            while True:
                ready, _, _ = select.select([client, peer], [], [], 30)
                if not ready:
                    return
                for source in ready:
                    try:
                        chunk = source.recv(65536)
                        if not chunk:
                            return
                        # Allow the IMAP greeting. Interrupt the reply to an actual
                        # command, including retries on a fresh connection.
                        if source is client and self.server.cut:
                            self.server.interrupted.set()
                            return
                        if source is client and chunk.startswith(b"GET /.well-known/jmap "):
                            # Stalwart advertises its static port. Preserve origin checks
                            # and route subsequent JMAP requests through this relay too.
                            peer.sendall(chunk)
                            with HTTPResponse(peer) as response:
                                response.begin()
                                local = f"http://{lib.HOST}:{self.server.server_address[1]}".encode()
                                body = response.read().replace(lib.JMAP_URL.encode(), local)
                                status = f"HTTP/1.1 {response.status} {response.reason}\r\n"
                                client.sendall(status.encode() + b"Content-Type: application/json\r\n"
                                               + f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
                                               + body)
                            return
                        else:
                            (peer if source is client else client).sendall(chunk)
                    except ConnectionError:
                        return


@contextmanager
def profile(port, jmap=False):
    with tempfile.TemporaryDirectory() as tmp, socketserver.ThreadingTCPServer((lib.HOST, 0), Relay) as proxy:
        proxy.port = port
        proxy.cut = False
        proxy.interrupted = threading.Event()
        proxy.daemon_threads = True
        local = proxy.server_address[1]
        home = Path(tmp)
        mail = (f'[account.jmap]\nurl = "http://{lib.HOST}:{local}"' if jmap else
                f'[account.imap]\nhost = "{lib.HOST}"\nport = {local}\nsecurity = "plain"')
        cfg = home / "config.toml"
        cfg.write_text(f"""[[account]]
name = "test"
[[account.identity]]
address = "test@example.com"
{mail}
user = "test"
[account.auth]
method = "password"
password = "pass"
[account.cal]
url = "http://{lib.HOST}:{local}/"
[account.dav]
url = "http://{lib.HOST}:{local}/"
""")
        cfg.chmod(0o600)
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        try:
            yield home, proxy
        finally:
            proxy.shutdown()
            thread.join()


def exercise(label, home, proxy, command, update, cached):
    print(f"== {label}")
    update("before")
    code, output = lib.run(home, *command)
    assert code == 0 and cached("before"), output
    proxy.cut = True
    update("after")
    code, output = lib.run(home, *command, timeout=45)
    assert proxy.interrupted.is_set() and code != 0, output
    assert cached("before"), "failed sync damaged the previous cache"
    proxy.cut = False
    for _ in range(2):
        code, output = lib.run(home, *command)
        assert code == 0 and cached("after"), output
    print("  ok   cached data survived, retry converged, repeat stable")


def mail(jmap):
    prefix = uuid4().hex
    imap = lib.STALWART_IMAP if jmap else lib.DOVECOT_IMAP

    def update(value):
        token = prefix + value
        with lib.imap(imap) as conn:
            status, result = conn.append("INBOX", None, None, (
                f"From: sender@example.org\r\nTo: test@example.com\r\nSubject: {token}\r\n"
                f"Message-ID: <{token}@example.org>\r\n\r\n{token}\r\n").encode())
            assert status == "OK", result

    def cached(value):
        db = sqlite3.connect(f"file:{home}/data/thurn.db?mode=ro", uri=True)
        try:
            rows = db.execute("SELECT subject FROM messages WHERE subject IN (?,?) ORDER BY subject",
                              (prefix + "before", prefix + "after")).fetchall()
            return rows == ([(prefix + "after",)] if value == "after" else []) + [(prefix + "before",)]
        finally:
            db.close()

    with profile(urlsplit(lib.JMAP_URL).port if jmap else imap, jmap) as (home, proxy):
        exercise("JMAP" if jmap else "IMAP", home, proxy, ("sync", "--once"), update, cached)


def dav(calendar):
    uid = uuid4().hex
    area, ext = ("calendar", "ics") if calendar else ("contacts", "vcf")
    path = f"/test/{area}/{uid}.{ext}"

    def update(value):
        if calendar:
            body = (f"BEGIN:VCALENDAR\nVERSION:2.0\nPRODID:-//Thurn//EN\nBEGIN:VEVENT\nUID:{uid}\n"
                    f"SUMMARY:{uid}{value}\nDTSTART:20261207T090000Z\nDTEND:20261207T091500Z\n"
                    "END:VEVENT\nEND:VCALENDAR\n")
        else:
            body = (f"BEGIN:VCARD\nVERSION:3.0\nUID:{uid}\nFN:{uid}{value}\n"
                    f"EMAIL:{uid}@example.org\nEND:VCARD\n")
        status, result = lib.dav("PUT", path, body.replace("\n", "\r\n"),
                                 {"Content-Type": "text/calendar" if calendar else "text/vcard"})
        assert status in (201, 204), result

    def cached(value):
        args = ("show", uid, "--calendar", "Calendar") if calendar else ("list",)
        code, output = lib.run(home, area, *args)
        return code == 0 and output.count(uid + value) == 1

    with profile(urlsplit(lib.DAV).port) as (home, proxy):
        try:
            exercise("CalDAV" if calendar else "CardDAV", home, proxy, (area, "sync"), update, cached)
        finally:
            lib.dav("DELETE", path)


if __name__ == "__main__":
    mail(False)
    mail(True)
    dav(False)
    dav(True)
    print("PASS")
