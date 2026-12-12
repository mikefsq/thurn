"""Exercise Graph receive through thurn-cli with an isolated mailbox and loopback Graph server.

Run cargo build --locked -p thurn, then python3 -I scripts/e2e_graph_mail.py.
"""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
from urllib.parse import parse_qs, unquote, urlsplit
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CLI

DATE = "2026-12-11T12:00:00Z"
MIME = b"From: Sender <sender@example.test>\r\nTo: me@example.test\r\nSubject: Offline\r\nMessage-ID: <one@example.test>\r\n\r\nUnique offline text.\r\n"


def message(rid, subject, read=False):
    return dict(id=rid, subject=subject, internetMessageId=f"<{rid}@example.test>",
                receivedDateTime=DATE, sentDateTime=DATE, isRead=read, isDraft=False,
                hasAttachments=False, categories=[], flag={"flagStatus": "notFlagged"},
                **{"from": {"emailAddress": {"name": "Sender", "address": "sender@example.test"}}})


class Mailbox(BaseHTTPRequestHandler):
    mode = "initial"
    child = "Project"
    requests = []
    writes = []

    def log_message(self, *args):
        pass

    def reply(self, status, payload):
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def write(self):
        assert self.headers["Authorization"] == "Bearer fixture"
        assert self.headers["Prefer"] == 'IdType="ImmutableId"'
        path = unquote(urlsplit(self.path).path.removeprefix("/v1.0/me/"))
        size = int(self.headers.get("Content-Length", 0))
        body = json.loads(self.rfile.read(size)) if size else None
        self.writes.append((self.command, path, body))
        return self.reply(200, {"id": "fixture-write"})

    do_POST = do_PATCH = do_DELETE = write

    def do_GET(self):
        assert self.headers["Authorization"] == "Bearer fixture"
        assert self.headers["Prefer"] == 'IdType="ImmutableId"'
        split = urlsplit(self.path)
        path = unquote(split.path.removeprefix("/v1.0/me/"))
        query = parse_qs(split.query)
        self.requests.append((path, query))
        link = f"http://127.0.0.1:{self.server.server_port}/v1.0/me/"
        folder = lambda rid, name, count: dict(id=rid, displayName=name, childFolderCount=count)
        if path == "mailFolders/F/messages/one" and query.get("$select") == ["categories"]:
            return self.reply(200, {"categories": ["Outlook category"], "@odata.etag": "etag"})
        if path == "mailFolders":
            return self.reply(200, {"value": [folder("F", "Boîte de réception", 1)]})
        if path == "mailFolders/F/childFolders":
            return self.reply(200, {"value": [folder("C", self.child, 0)]})
        if path == "mailFolders/inbox":
            return self.reply(200, {"id": "F"})
        if path == "mailFolders/C/messages/delta" or path == "child-cursor":
            return self.reply(200, {"value": [], "@odata.deltaLink": link+"child-cursor"})
        if path == "mailFolders/F/messages/delta":
            assert "subject" in query["$select"][0]
            rows = [message("one", "Offline")] if self.mode != "reset" else [message("new", "Replacement")]
            rows.extend([message("transient", "Concurrent move"), {"id": "transient", "@removed": {}}])
            return self.reply(200, {"value": rows, "@odata.nextLink": link+"second-page"})
        if path == "second-page":
            rows = [message("two", "Second")] if self.mode != "reset" else []
            return self.reply(200, {"value": rows, "@odata.deltaLink": link+"saved-cursor"})
        if path == "saved-cursor":
            if self.mode == "reset":
                return self.reply(410, {"error": {"code": "SyncStateNotFound"}})
            if self.mode == "quiet":
                return self.reply(200, {"value": [], "@odata.deltaLink": link+"saved-cursor"})
            if self.mode == "bad-page":
                return self.reply(200, {"value": [], "@odata.nextLink": "https://example.invalid/token"})
            return self.reply(200, {"value": [message("one", "Renamed", True), {"id": "two", "@removed": {"reason":"deleted"}}],
                                    "@odata.deltaLink": link+"saved-cursor"})
        if path == "messages/new/attachments":
            return self.reply(200, {"value": [{"id": "file", "size": 65536}]})
        if path.startswith("messages/") and path.endswith("/$value"):
            rid = path.split("/")[1]
            return self.reply(200, MIME.replace(b"one@example", rid.encode()+b"@example"))
        return self.reply(404, {"error": {"message": path}})


def main():
    with ThreadingHTTPServer(("127.0.0.1", 0), Mailbox) as server, tempfile.TemporaryDirectory() as home:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        env = dict(os.environ, THURN_HOME=home, THURN_GRAPH_TOKEN="fixture",
                   THURN_GRAPH_URL=f"http://127.0.0.1:{server.server_port}/v1.0")
        def cli(*args, ok=True):
            result = subprocess.run([CLI, *args], env=env, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=25)
            assert (result.returncode == 0) == ok, (args, result.stdout, result.stderr)
            return result.stdout

        cli("account","add","me@example.test","--name","exchange","--provider","microsoft","--no-test")
        config = Path(home)/"config.toml"
        text = config.read_text()
        assert "receive = true" in text and "send = true" in text and "\n[account.imap]" not in text
        config.write_text(text+'\n[account.sync]\nbodies = "all"\n')
        cli("sync","--once")
        db = sqlite3.connect(Path(home)/"data/thurn.db")
        rows = lambda: db.execute("select m.subject,m.flags from messages m order by subject").fetchall()
        assert rows() == [("Offline",0),("Second",0)], rows()
        assert "INBOX/Project" in dict(db.execute("select name,id from folders"))
        assert any(f.read_bytes()==MIME for f in (Path(home)/"data").rglob("*") if f.is_file() and f.parent.name in ("new","cur"))
        assert "Offline" in cli("search","body:Unique")
        Mailbox.requests.clear()
        Mailbox.mode = "update"
        Mailbox.child = "Renamed project"
        cli("sync","--once")
        assert ("Renamed",1) in rows() and len(rows())==1
        assert not any(path.endswith("/$value") or path.endswith("/messages/delta") for path,_ in Mailbox.requests)
        assert "INBOX/Renamed project" in dict(db.execute("select name,id from folders"))
        Mailbox.mode = "quiet"
        cli("tag", "one@example.test", "+Important")
        cli("sync", "--once")
        assert any(method == "PATCH" and path == "mailFolders/F/messages/one"
                   and "Outlook category" in data["categories"] and len(data["categories"]) == 2
                   for method, path, data in Mailbox.writes)
        cli("folder", "new", "exchange", "Example", "--in", "INBOX")
        assert ("POST", "mailFolders/F/childFolders", {"displayName": "Example"}) in Mailbox.writes
        Mailbox.mode = "bad-page"
        cli("sync","--once",ok=False)
        assert rows()==[("Renamed",1)]
        Mailbox.mode = "reset"
        config.write_text(config.read_text()+'attachments = "1K"\n')
        Mailbox.requests.clear()
        cli("sync","--once")
        assert rows()==[("Replacement",0)]
        assert not any(path.endswith("/$value") for path,_ in Mailbox.requests)
        cli("complete", "new@example.test")
        assert ("messages/new/$value", {}) in Mailbox.requests
        cli("move", "new@example.test", "INBOX/Renamed project")
        assert ("POST", "mailFolders/F/messages/new/move", {"destinationId": "C"}) in Mailbox.writes
        config.unlink()
        cli("account", "add", "me@example.test", "--name", "exchange", "--provider", "microsoft",
            "--incoming", "imap", "--no-test")
        assert "[account.imap]" in config.read_text() and "receive = true" not in config.read_text()
        cli("sync", "--once", ok=False)
        db.close()
        server.shutdown()
    print("Graph account setup, folder discovery, MIME, offline search, pagination, incremental changes, category updates, folder creation, moves, invalid links, expired cursors and cache isolation passed.")


if __name__ == "__main__":
    main()
