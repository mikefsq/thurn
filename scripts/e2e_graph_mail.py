"""Exercise Graph receive through thurn-cli with an isolated mailbox and loopback Graph server.

Run python3 -I scripts/e2e_graph_mail.py. Uses THURN_TEST_CLI or builds
thurn-cli.
"""
import json
import os
from pathlib import Path
import socket
import sqlite3
import stat
import subprocess
import time
from urllib.parse import parse_qs, unquote, urlsplit
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from e2e_lib import QuietHandler, scaled, serve
import fixture

DATE = "2026-12-11T12:00:00Z"
MIME = b"From: Sender <sender@example.test>\r\nTo: me@example.test\r\nSubject: Offline\r\nMessage-ID: <one@example.test>\r\n\r\nUnique offline text.\r\n"
# Fill the first 100-entry delta page, then move these messages out on the next page.
BULK_IDS = [f"bulk-{i}" for i in range(97)]


def message(rid, subject, read=False):
    return dict(id=rid, subject=subject, internetMessageId=f"<{rid}@example.test>",
                receivedDateTime=DATE, sentDateTime=DATE, isRead=read, isDraft=False,
                hasAttachments=False, categories=[], flag={"flagStatus": "notFlagged"},
                **{"from": {"emailAddress": {"name": "Sender", "address": "sender@example.test"}}})


class Mailbox(QuietHandler):
    mode = "initial"
    child = "Project"
    requests = []
    writes = []
    batches = []
    clients = []

    def reply(self, status, payload):
        headers = {"Retry-After": "0"} if status in (429, 503) else None
        self.send(status, payload, headers)

    def write(self):
        assert self.headers["Authorization"] == "Bearer fixture"
        assert self.headers["Prefer"] == 'IdType="ImmutableId"'
        path = unquote(urlsplit(self.path).path.removeprefix("/v1.0/me/"))
        size = int(self.headers.get("Content-Length", 0))
        body = json.loads(self.rfile.read(size)) if size else None
        if self.command == "POST" and path == "/v1.0/$batch":
            self.batches.append(body)
            # Exchange keeps PidTagLastVerbExecuted; 102 means replied.
            props = lambda rid: [{"id": "Integer 0xe08", "value": "1234"}] + (
                [{"id": "Integer 0x1081", "value": "102"}] if rid == "two" else [])
            responses = []
            for r in body["requests"]:
                rid = unquote(urlsplit(r["url"]).path).removeprefix("/me/messages/")
                assert r["headers"]["Prefer"] == 'IdType="ImmutableId"' and "$expand" in parse_qs(urlsplit(r["url"]).query)
                result = {"id": rid, "singleValueExtendedProperties": props(rid)}
                if self.mode == "versions":
                    result.update(changeKey="2", **{"@odata.etag": 'W/"2"'})
                responses.append({"id": r["id"], "status": 200, "body": result})
            return self.reply(200, {"responses": responses})
        self.writes.append((self.command, path, body))
        return self.reply(200, {"id": "fixture-write"})

    do_POST = do_PATCH = do_DELETE = write

    def do_GET(self):
        assert self.headers["Authorization"] == "Bearer fixture"
        split = urlsplit(self.path)
        path = unquote(split.path.removeprefix("/v1.0/me/"))
        preferences = {p.strip() for h in self.headers.get_all("Prefer", []) for p in h.split(",")}
        expected = {'IdType="ImmutableId"'}
        if path.endswith("/messages/delta") or path.startswith("idle-") or path in {"second-page", "saved-cursor", "child-cursor", "recovered"}:
            expected.add("odata.maxpagesize=100")
        assert preferences == expected, (path, preferences)
        query = parse_qs(split.query)
        self.clients.append(self.client_address)
        self.requests.append((path, query))
        link = f"http://127.0.0.1:{self.server.server_port}/v1.0/me/"
        folder = lambda rid, name, count: dict(id=rid, displayName=name, childFolderCount=count)
        if path == "mailFolders/F/messages/one" and query.get("$select") == ["categories"]:
            return self.reply(200, {"categories": ["Outlook category"], "@odata.etag": "etag"})
        if self.mode == "versions":
            if path == "saved-cursor" and self.server.expire:
                self.server.expire = False
                return self.reply(410, {})
            if path in ("mailFolders/F/messages/delta", "saved-cursor", "second-page", "recovered"):
                rows = []
                for k in BULK_IDS:
                    key = "2" if k == self.server.changed else "1"
                    row = message(k, k)
                    if self.server.legacy:
                        row["@odata.etag"] = f'W/"{key}"'
                    else:
                        row["changeKey"] = key
                    rows.append(row)
                if path == "second-page":
                    return self.reply(200, {"value": rows[:50], "@odata.nextLink": link+"recovered"})
                if path == "recovered":
                    if self.server.interrupt:
                        self.server.interrupt = False
                        return self.reply(400, {"error": {"message": "interrupted"}})
                    rows = rows[50:]
                return self.reply(200, {"value": rows, "@odata.deltaLink": link+"saved-cursor"})
            if path == "mailFolders/F/messages":
                assert "$expand" in query and query["$select"] == ["id,changeKey"]
                return self.reply(200, {"value": [
                    dict(id=k, changeKey="1", **{"@odata.etag": 'W/"1"'},
                         singleValueExtendedProperties=[{"id": "Integer 0xe08", "value": "100"}])
                    for k in BULK_IDS]})
        if self.mode == "recovery":
            if path in ("mailFolders/F", "mailFolders/C"):
                assert query == {"$select": ["id"]}
                return self.reply(500 if self.server.outage else 200, {"id": path[-1]})
            if path in ("mailFolders/F/messages/delta", "mailFolders/C/messages/delta"):
                ids = ["bad1", "bad2", *BULK_IDS] if "/F/" in path else ["child"]
                return self.reply(200, {"value": [message(rid, rid) for rid in ids],
                                        "@odata.deltaLink": link+"recovered"})
            if path == "recovered":
                return self.reply(200, {"value": [], "@odata.deltaLink": link+"recovered"})
            if path.endswith("/attachments"):
                if path == "messages/child/attachments" and "child" in self.server.broken:
                    return self.reply(500, {})
                return self.reply(200, {"value": []})
            if path.endswith("/$value"):
                rid = path.split("/")[1]
                if self.server.outage or self.server.refusal:
                    return self.reply(self.server.refusal or 500, {})
                if rid == "bulk-0" and self.server.throttle:
                    return self.reply(self.server.throttle.pop(0), {})
                if rid in self.server.broken:
                    if rid == "bad1":
                        # Abort in the middle of a literal. No partial file may be indexed.
                        self.send_response(200)
                        self.send_header("Content-Length", "100000")
                        self.end_headers()
                        self.wfile.write(b"incomplete")
                        if self.server.stall:
                            time.sleep(65)
                        self.close_connection = True
                        return
                    return self.reply(500, {})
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
            if "($filter" in query.get("$expand", [""])[0]:
                # Exchange rejects a filtered expand on delta.
                return self.reply(400, {"error": {"code": "BadRequest", "message": "Value cannot be null. (Parameter 'initialState')"}})
            if self.mode == "reset":
                rows = [message("new", "Replacement")]
            elif self.mode == "reset-interrupted":
                rows = [message("abandoned", "Abandoned baseline")]
            else:
                rows = [message("one", "Offline")]
            rows.extend([message("transient", "Concurrent move"), {"id": "transient", "@removed": {}}])
            if self.mode == "interrupted":
                rows.extend(message(rid, rid) for rid in BULK_IDS)
                # Hold local indexing until the client asks for the next page.
                self.server.index_lock.execute("BEGIN IMMEDIATE")
            return self.reply(200, {"value": rows, "@odata.nextLink": link+"second-page"})
        if path == "second-page":
            if self.mode == "interrupted":
                self.server.index_lock.rollback()
            if self.mode in {"interrupted", "reset-interrupted"}:
                return self.reply(400, {"error": {"message": "fixture interrupted after first page"}})
            if self.mode == "reset" and self.server.expire_page:
                self.server.expire_page = False
                return self.reply(410, {"error": {"code": "SyncStateNotFound"}})
            rows = [message("two", "Second")] if self.mode != "reset" else []
            if self.mode == "initial":
                rows.extend({"id": rid, "@removed": {}} for rid in BULK_IDS)
            return self.reply(200, {"value": rows, "@odata.deltaLink": link+"saved-cursor"})
        if self.mode == "poll" and (path == "saved-cursor" or path.startswith("idle-")):
            # Even empty Graph responses can rotate the delta token.
            if path == "idle-5":
                return self.reply(200, {"value": [], "@odata.nextLink": link+"idle-arrival"})
            if path == "idle-arrival":
                return self.reply(200, {"value": [message("arrival", "Quick delivery")],
                                        "@odata.deltaLink": link+"idle-6"})
            tick = 0 if path == "saved-cursor" else int(path.removeprefix("idle-"))
            return self.reply(200, {"value": [], "@odata.deltaLink": link+f"idle-{tick+1}"})
        if path == "saved-cursor":
            if self.mode == "backfill":
                if self.requests.count(("saved-cursor", {})) > 1:
                    return self.reply(200, {"value": [], "@odata.deltaLink": link+"saved-cursor"})
                return self.reply(200, {"value": [message(rid, rid) for rid in BULK_IDS],
                                        "@odata.deltaLink": link+"saved-cursor"})
            if self.mode == "reset-interrupted":
                return self.reply(410, {"error": {"code": "SyncStateNotFound"}})
            if self.mode == "quiet":
                return self.reply(200, {"value": [], "@odata.deltaLink": link+"saved-cursor"})
            if self.mode == "bad-page":
                return self.reply(200, {"value": [], "@odata.nextLink": self.server.foreign_page})
            return self.reply(200, {"value": [message("one", "Renamed", True), {"id": "two", "@removed": {"reason":"deleted"}}],
                                    "@odata.deltaLink": link+"saved-cursor"})
        if path == "messages/new/attachments":
            return self.reply(200, {"value": [{"id": "file", "size": 65536}]})
        if path.startswith("messages/") and path.endswith("/$value"):
            if self.mode == "backfill":
                time.sleep(.015)  # Cross the Inbox polling deadline during backfill.
            rid = path.split("/")[1]
            return self.reply(200, MIME.replace(b"one@example", rid.encode()+b"@example"))
        return self.reply(404, {"error": {"message": path}})


def recovery(cli_path):
    with serve(Mailbox) as server, fixture.fixture_profile() as home:
        Mailbox.mode = "recovery"
        env = fixture.environment(home, server.server_port, TOKIO_WORKER_THREADS="2")
        def cli(*args, ok=True):
            Mailbox.requests.clear()
            run = subprocess.run([cli_path, *args], env=env, capture_output=True, text=True,
                                 stdin=subprocess.DEVNULL, timeout=scaled(100 if getattr(server, "stall", False) else 30))
            assert (run.returncode == 0) == ok, (run.stdout, run.stderr)
            return [p for p, _ in Mailbox.requests]

        cli("account","add","me@example.test","--name","exchange","--provider","microsoft","--client-id","test-app","--no-test")
        with (Path(home)/"config.toml").open("a") as f:
            f.write('\n[account.sync]\nbodies = "all"\nattachments = "1M"\n')
        server.broken = {"bad1", "bad2", "child"}
        server.throttle = [429, 503]
        server.stall = os.environ.get("THURN_TEST_GRAPH_STALL") == "1"
        server.refusal, server.outage = 0, True
        assert "mailFolders/F" in cli("sync", "--once", ok=False)
        db = sqlite3.connect(Path(home)/"data/thurn.db")
        retries = lambda: dict(db.execute("SELECT subject,attempts FROM messages JOIN jmap_body_retries ON message=id"))
        states = lambda: dict(db.execute("SELECT subject,body_state FROM messages"))
        assert not retries()
        server.outage = False
        for server.refusal in (401, 403):
            assert "mailFolders/F" not in cli("sync", "--once", ok=False)
            assert not retries()
        server.refusal = 0
        started = time.monotonic()
        paths = cli("sync", "--once")
        if server.stall:
            assert time.monotonic() - started >= 60
        listings = [p for p in paths if p.endswith("/attachments")]
        assert listings.index("messages/child/attachments") <= 50, listings
        assert "messages/child/$value" not in paths and "mailFolders/C" in paths
        assert paths.count("messages/bulk-0/$value") == 3 and not server.throttle
        assert retries() == dict.fromkeys(server.broken, 1), retries()
        assert states() == {**dict.fromkeys(BULK_IDS, 1), **dict.fromkeys(server.broken, 0)}
        assert not any(p.endswith("/$value") for p in cli("sync", "--once"))
        server.broken.remove("bad1")
        cli("complete", "bad1@example.test")
        assert states()["bad1"] == 1 and "bad1" not in retries()
        server.broken.remove("child")
        for attempt in range(2, 7):
            db.execute("UPDATE jmap_body_retries SET retry_at=0")
            db.commit()
            paths = cli("sync", "--once")
            assert paths.count("messages/bad2/$value") == 1
            assert states()["child"] == 1
            assert retries() == ({"bad2": attempt} if attempt < 6 else {}), retries()
        assert states()["bad2"] == 2
        assert "messages/bad2/$value" not in cli("sync", "--once")
        server.broken.clear()
        cli("complete", "bad2@example.test")
        assert states()["bad2"] == 1
        db.close()
    Mailbox.requests.clear()
    Mailbox.batches.clear()
    Mailbox.clients.clear()


def property_cache(cli_path):
    with serve(Mailbox) as server, fixture.fixture_profile() as home:
        Mailbox.mode = "versions"
        server.changed, server.expire, server.legacy = None, False, False
        env = fixture.environment(home, server.server_port, TOKIO_WORKER_THREADS="2", THURN_LOG="info")

        def cli(*args, ok=True):
            Mailbox.requests.clear()
            Mailbox.batches.clear()
            result = subprocess.run([cli_path, *args], env=env, capture_output=True, text=True,
                                    stdin=subprocess.DEVNULL, timeout=scaled(30))
            assert (result.returncode == 0) == ok, (result.stdout, result.stderr)
            return [p for p, _ in Mailbox.requests]

        cli("account", "add", "me@example.test", "--name", "exchange", "--provider", "microsoft",
            "--client-id", "test-app", "--no-test")
        with (Path(home)/"config.toml").open("a") as f:
            f.write('\n[account.sync]\nbodies = "none"\n')
        projection = "mailFolders/F/messages"
        assert cli("sync", "--once").count(projection) == 1 and not Mailbox.batches
        server.expire = True
        assert projection not in cli("sync", "--once") and not Mailbox.batches and not server.expire
        server.changed = BULK_IDS[0]
        assert projection not in cli("sync", "--once")
        assert len(Mailbox.batches) == 1 and len(Mailbox.batches[0]["requests"]) == 1
        assert server.changed in Mailbox.batches[0]["requests"][0]["url"]
        # A pre-upgrade checkpoint keeps its original Graph $select. The
        # resumed page only has ETags, whereas the metadata reads have both.
        server.legacy, server.changed = True, None
        with sqlite3.connect(Path(home) / "data/thurn.db") as db:
            folder = db.execute("SELECT id FROM folders WHERE remote_id='F'").fetchone()[0]
            db.execute("DELETE FROM graph_message_properties WHERE folder_id=?", (folder,))
            db.execute("INSERT INTO graph_baselines VALUES(?,?,?,?)",
                       (folder, "F", "All", f"http://127.0.0.1:{server.server_port}/v1.0/me/second-page"))
        server.interrupt = True
        requests = cli("sync", "--once", ok=False)
        assert "second-page" in requests and requests.count(projection) == 1, requests
        with sqlite3.connect(Path(home) / "data/thurn.db") as db:
            cached = db.execute("SELECT count(*) FROM graph_message_properties WHERE folder_id=?", (folder,)).fetchone()[0]
        reads = sum(len(batch["requests"]) for batch in Mailbox.batches)
        assert (reads, cached) == (0, len(BULK_IDS)), (reads, cached)
        requests = cli("sync", "--once")
        assert "recovered" in requests and projection not in requests and not Mailbox.batches, requests
        server.changed = BULK_IDS[0]
        assert projection not in cli("sync", "--once")
        assert sum(len(batch["requests"]) for batch in Mailbox.batches) == 1
        assert projection not in cli("sync", "--once") and not Mailbox.batches
        print("PASS upgraded Graph checkpoint, matching ETags and persistent cache after edit")
        log = (Path(home) / "data/thurn.log").read_text(encoding="utf-8")
        for entry in ("reason=cold baseline", "reason=HTTP 410", "metadata_hits=97", "individual_reads=1",
                      "reason=resume saved page", "etag_only=50", "bulk_hits=50", "metadata_hits=47", "bulk_version_misses=0"):
            assert entry in log, entry
        assert "saved-cursor" not in log and "Boîte de réception" not in log
        print("PASS Graph metadata projection, version reuse after 410, one changed item and redacted sync log")


def main():
    CLI = fixture.fixture_cli()
    property_cache(CLI)
    recovery(CLI)
    with serve(Mailbox) as server, fixture.fixture_profile() as home:
        env = fixture.environment(home, server.server_port, TOKIO_WORKER_THREADS="2")
        def cli(*args, ok=True):
            result = subprocess.run([CLI, *args], env=env, capture_output=True, text=True, stdin=subprocess.DEVNULL,
                                    umask=0o022 if os.name == "posix" else -1, timeout=25)
            assert (result.returncode == 0) == ok, (args, result.stdout, result.stderr)
            return result.stdout

        cli("account","add","me@example.test","--name","exchange","--provider","microsoft","--client-id","test-app","--no-test")
        config = Path(home)/"config.toml"
        text = config.read_text()
        assert "receive = true" in text and "send = true" in text and "\n[account.imap]" not in text
        config.write_text(text+'\n[account.sync]\nbodies = "all"\n')
        Mailbox.mode = "interrupted"
        server.index_lock = sqlite3.connect(Path(home)/"data/thurn.db", check_same_thread=False)
        try:
            cli("sync", "--once", ok=False)
        finally:
            server.index_lock.close()
        Mailbox.mode = "initial"
        Mailbox.requests.clear()
        progress = cli("sync","--once")
        if os.name == "posix":
            for path in Path(home).rglob("*"):
                if path == Path(home) / ".thurn-fixture-profile":
                    continue  # Created by the harness.
                mode = stat.S_IMODE(path.lstat().st_mode)
                assert mode == (0o700 if path.is_dir() else 0o600), (path, oct(mode))
            print("PASS private profile after Graph sync")
        assert "INBOX: resuming Graph header sync from saved page" in progress, progress
        assert "INBOX: offline downloads · 0 of 2 messages processed (2 remaining)" in progress, progress
        assert "INBOX: offline downloads · 2 of 2 messages processed (0 remaining)" in progress, progress
        assert ("second-page", {}) in Mailbox.requests
        assert not any(path == "mailFolders/F/messages/delta" for path, _ in Mailbox.requests)
        db = sqlite3.connect(Path(home)/"data/thurn.db")
        rows = lambda: db.execute("select m.subject,m.flags from messages m order by subject").fetchall()
        assert rows() == [("Offline",0),("Second",2)], rows()
        assert [len(b["requests"]) for b in Mailbox.batches] == [20, 20, 20, 20, 19, 1]
        assert db.execute("select size from messages where subject='Offline'").fetchone() == (1234,)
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
        # A second loopback port is a different origin. Reject it before connecting.
        with socket.create_server(("127.0.0.1", 0)) as foreign:
            server.foreign_page = f"http://127.0.0.1:{foreign.getsockname()[1]}/token"
            cli("sync", "--once", ok=False)
            foreign.setblocking(False)
            try:
                connection, _ = foreign.accept()
            except BlockingIOError:
                pass
            else:
                connection.close()
                raise AssertionError("Graph followed a cross-origin continuation")
        assert rows()==[("Renamed",1)]
        Mailbox.mode = "reset-interrupted"
        config.write_text(config.read_text()+'attachments = "1K"\n')
        cli("sync","--once",ok=False)
        assert rows()==[("Abandoned baseline",0),("Renamed",1)]
        Mailbox.mode = "reset"
        server.expire_page = True
        Mailbox.requests.clear()
        cli("sync","--once")
        paths = [path for path, _ in Mailbox.requests]
        assert paths.index("second-page") < paths.index("mailFolders/F/messages/delta")
        assert rows()==[("Replacement",0)]
        assert not any(path.endswith("/$value") for path,_ in Mailbox.requests)
        archive = Path(home) / "Archive"
        cli("account", "add-local", "Disk", str(archive), "--create")
        Mailbox.requests.clear()
        cli("archive", "new@example.test", "--to-local", "Disk", "--copy")
        assert ("messages/new/$value", {}) in Mailbox.requests
        assert [p.read_bytes() for sub in ("cur", "new") for p in (archive / sub).iterdir()] == [MIME.replace(b"one@example", b"new@example")]
        cli("account", "remove", "Disk")
        Mailbox.requests.clear()
        cli("complete", "new@example.test")
        assert ("messages/new/$value", {}) in Mailbox.requests
        cli("move", "new@example.test", "INBOX/Renamed project")
        assert ("POST", "mailFolders/F/messages/new/move", {"destinationId": "C"}) in Mailbox.writes
        # A backfill spanning two 50-message batches writes to the watched Maildir.
        # The timer must interrupt it without losing work, and a subsequent
        # external flag rename must reach Graph without a full mailbox refresh.
        config.write_text(config.read_text().replace('attachments = "1K"', 'attachments = "all"')
                          + 'graph_inbox_interval = "1s"\n')
        Mailbox.mode = "backfill"
        Mailbox.requests.clear()
        Mailbox.writes.clear()
        worker = subprocess.Popen([CLI, "sync"], env=env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        def wait_for(check):
            until = time.monotonic() + scaled(20)
            while not check():
                assert worker.poll() is None and time.monotonic() < until, Mailbox.requests[-5:]
                time.sleep(.05)
        try:
            wait_for(lambda: db.execute("select count(*) from messages where subject like 'bulk-%' and body_state=1")
                                 .fetchone()[0] == len(BULK_IDS))
            folder, file = db.execute("select f.dir,m.file from messages m join folders f on f.id=m.folder_id "
                                      "where subject='bulk-0'").fetchone()
            maildir = Path(home) / "data" / "mail" / folder
            source = maildir / file
            source.rename(maildir / "cur" / (source.name.split(":2,")[0] + ":2,S"))
            wait_for(lambda: any(method == "PATCH" and path.endswith("/bulk-0") and data.get("isRead")
                                 for method, path, data in Mailbox.writes))
            # Server see PATCH before worker commit ack. Kill before ack make next worker send it again.
            wait_for(lambda: db.execute("select flags = synced_flags from messages where subject='bulk-0'").fetchone() == (1,))
            paths = [path for path, _ in Mailbox.requests]
            assert paths.count("mailFolders") == paths.count("child-cursor") == 1, paths
            downloads = [i for i, path in enumerate(paths) if path.endswith("/$value")]
            assert len(downloads) == len(BULK_IDS), paths
            assert "saved-cursor" in paths[downloads[0]:downloads[-1]], paths
        finally:
            worker.terminate()
            worker.wait(timeout=scaled(15))
        # Compress the Inbox and other-folder timers. No hierarchy requests
        # should recur, and an idle tick should reuse the client without writes.
        config.write_text(config.read_text()+'poll_interval = "4s"\n')
        Mailbox.mode = "poll"
        Mailbox.protocol_version = "HTTP/1.1"
        Mailbox.requests.clear()
        Mailbox.clients.clear()
        Mailbox.batches.clear()
        Mailbox.writes.clear()
        # Scan cache only Maildir mtime older than 2s. Fresh dir from backfill
        # make later scan on other-folder timer write scan_mtime during idle ticks.
        mail = Path(home) / "data" / "mail"
        newest = max(os.stat(d).st_mtime_ns for d, _, _ in os.walk(mail))
        time.sleep(max(0, newest / 1e9 + 2.2 - time.time()))
        worker = subprocess.Popen([CLI, "sync"], env=env, stdin=subprocess.DEVNULL,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            wait_for(lambda: ("idle-1", {}) in Mailbox.requests)
            version = lambda: db.execute("pragma data_version").fetchone()[0]
            before = version()
            wait_for(lambda: ("idle-3", {}) in Mailbox.requests)
            paths = [path for path, _ in Mailbox.requests]
            assert paths[paths.index("saved-cursor"):] == ["saved-cursor", "child-cursor", "idle-1", "idle-2", "idle-3"], paths
            assert len(set(Mailbox.clients[-3:])) == 1, Mailbox.clients
            assert not Mailbox.writes and not Mailbox.batches, (Mailbox.writes, Mailbox.batches)
            after = version()
            assert before == after, (before, after, paths)
            wait_for(lambda: db.execute("select body_state from messages where subject='Quick delivery'").fetchone() == (1,))
            paths = [path for path, _ in Mailbox.requests]
            assert paths.count("mailFolders") == 1 and paths.count("child-cursor") == 2, paths
            assert paths.index("idle-4") < paths.index("child-cursor", paths.index("idle-4")) < paths.index("idle-5"), paths
            assert "messages/arrival/$value" in paths
        finally:
            worker.terminate()
            worker.wait(timeout=scaled(15))
        # The real change following an empty page must survive a restart.
        Mailbox.requests.clear()
        cli("sync", "--once")
        assert ("idle-6", {}) in Mailbox.requests, Mailbox.requests
        assert not any(path.endswith("/$value") for path, _ in Mailbox.requests)
        config.unlink()
        cli("account", "add", "me@example.test", "--name", "exchange", "--provider", "microsoft",
            "--client-id", "test-app", "--incoming", "imap", "--no-test")
        assert "[account.imap]" in config.read_text() and "receive = true" not in config.read_text()
        cli("sync", "--once", ok=False)
        db.close()
    print("Graph account setup, scheduled delta polls, connection reuse, folder discovery, MIME, offline search, pagination, incremental changes, category updates, folder creation, moves, invalid links, expired cursors and cache isolation passed.")


if __name__ == "__main__":
    main()
