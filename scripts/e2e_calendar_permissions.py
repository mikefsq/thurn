"""Exercise calendar access changes on an isolated Graph fixture."""
import os
import json
import sqlite3
import subprocess
import sys
import threading
from pathlib import Path
from urllib.parse import urlsplit

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import fixture
from e2e_lib import QuietHandler, run, serve


class Graph(QuietHandler):
    def do_GET(self):
        assert self.headers["Authorization"] == "Bearer fixture"
        path = urlsplit(self.path).path
        self.server.calls.append(path)
        if path == "/v1.0/me/contactFolders":
            rows = [dict(id="extra", displayName="Other")]
        elif path == "/v1.0/me/contacts/delta":
            return self.send(405)
        elif path == "/v1.0/me/contacts":
            rows = [dict(id="home", displayName="Home")]
        elif path.lower() == "/v1.0/me/contactfolders/extra/contacts/delta":
            base = f"http://127.0.0.1:{self.server.server_port}{path.replace('Folders','folders')}"
            if "cursor" not in self.path:
                self.server.baselines += 1
                return self.reply({"value": [dict(id="a", displayName="A")], "@odata.deltaLink": base+"?cursor=1"})
            if self.server.contact_mode == "expired":
                return self.send(410)
            if "page=2" in self.path:
                if self.server.contact_mode == "bad":
                    return self.reply({"value": []})
                return self.reply({"value": [dict(id="b", displayName="B")], "@odata.deltaLink": base+"?cursor=2"})
            return self.reply({"value": [{"id":"a", "@removed": {}}], "@odata.nextLink": base+"?cursor=1&page=2"})
        elif path == "/v1.0/me/todo/lists":
            rows = [dict(id="work", displayName="Errands", isOwner=True, wellknownListName="none")]
            rows.extend(self.server.extra_lists)
        elif path == "/v1.0/me/todo/lists/extra/tasks":
            assert "$expand=extensions" in self.path
            if self.server.refused:
                return self.send(403)
            rows = [dict(id=t["id"], extensions=t.get("extensions", [])) for t in self.server.extra_tasks if "@removed" not in t]
        elif path == "/v1.0/me/todo/lists/extra/tasks/third":
            return self.reply(dict(self.server.extra_tasks[-1], extensions=[]))
        elif path == "/v1.0/me/todo/lists/extra/tasks/child":
            return self.reply(self.server.extra_tasks[-1])
        elif path == "/v1.0/me/todo/lists/extra/tasks/delta":
            link = f"http://127.0.0.1:{self.server.server_port}{path}?cursor=2"
            tasks = [] if self.server.quiet and "cursor" in self.path else self.server.extra_tasks
            return self.reply({"value": tasks, "@odata.deltaLink": link})
        elif path.startswith("/v1.0/me/todo/lists/work/tasks/delta"):
            link = f"http://127.0.0.1:{self.server.server_port}/v1.0/me/todo/lists/work/tasks/delta"
            if self.server.expire and "cursor" in self.path:
                self.server.expire = False
                return self.send(410)
            if self.server.broken:
                return self.reply({"value": [{"id": "first", "@removed": {}}]})
            return self.reply({"value": self.server.tasks, "@odata.deltaLink": link + "?cursor=1"})
        elif path == "/v1.0/me/calendars":
            rows = self.server.calendars
        elif path == "/v1.0/me/calendars/owner/calendarPermissions":
            if self.server.forbidden:
                return self.send(403, {"error": {"code": "ErrorAccessDenied"}})
            rows = [dict(id="alex", emailAddress={"address": "alex@example.org"}, role="read",
                         isRemovable=True, allowedRoles=["read", "write"]),
                    dict(id="delegated", emailAddress={"address": "assistant@example.org"},
                         role="delegateWithPrivateEventAccess", isRemovable=True)]
        elif path == "/v1.0/me/calendarView/delta":
            if self.server.cursor_error and "cursor" in self.path:
                if self.server.cursor_error == 410:
                    self.server.cursor_error = None
                    return self.send(410)
                return self.reply({"value": [{"id": "a", "@removed": {}}]})
            link = f"http://127.0.0.1:{self.server.server_port}{path}?cursor=primary"
            changes = self.server.changes if "cursor" in self.path else self.server.events
            return self.reply({"value": changes, "@odata.deltaLink": link})
        elif path == "/v1.0/me/calendars/other/events":
            if self.server.expect_inventory:
                assert "$select=id,type,changeKey" in self.path, self.path
            rows = [dict(self.server.events[0], id="team", iCalUId="team", hasAttachments=False)]
        elif path == "/v1.0/me/calendars/owner/events":
            rows = self.server.events
        elif path == "/v1.0/me/calendars/owner/events/b":
            return self.reply(self.server.events[1])
        elif path == "/v1.0/me/events/a/attachments":
            rows = [dict(id="file", name="plan.txt", size=5)]
        elif path.endswith(("/events", "/calendarView")):
            rows = []
        else:
            return self.send(404)
        self.reply({"value": rows})

    def do_POST(self):
        assert self.headers["Authorization"] == "Bearer fixture"
        fields = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/v1.0/me/todo/lists/extra/tasks/third/extensions":
            item = self.server.extra_tasks[-1]
            assert self.headers["If-Match"] == item["@odata.etag"] and "extensions" not in item
            item["extensions"] = [fields]
            return self.send(201, fields)
        if self.path == "/v1.0/me/todo/lists":
            item = dict(fields, id="extra", isOwner=True, wellknownListName="none")
            self.server.extra_lists.append(item)
        else:
            assert self.path == "/v1.0/me/todo/lists/extra/tasks"
            self.server.creates += 1
            if self.server.refused:
                return self.send(403)
            if self.server.interrupt:
                if self.server.accept:
                    self.server.extra_tasks.append({**fields, "id": "third", "@odata.etag": "v1"})
                self.server.interrupt.set()
                self.server.release.wait(15)
                return
            item = {**fields, "id": "child" if fields.get("extensions") else "second", "@odata.etag": "v1"}
            self.server.extra_tasks.append(item)
        self.send(201, item)

    def do_DELETE(self):
        assert self.headers["Authorization"] == "Bearer fixture"
        if self.path == "/v1.0/me/todo/lists/extra":
            self.server.extra_lists.pop()
        else:
            assert self.path == "/v1.0/me/todo/lists/extra/tasks/second"
            assert self.headers["If-Match"] == self.server.extra_tasks[0]["@odata.etag"]
            self.server.extra_tasks[:] = [{"id": "second", "@removed": {}}]
        self.send(204)

    def do_PATCH(self):
        assert self.headers["Authorization"] == "Bearer fixture"
        fields = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/v1.0/me/events/b":
            assert self.headers["If-Match"] == 'W/"v2"'
            self.server.events[1].update(fields, changeKey="3", **{"@odata.etag": 'W/"v3"'})
            self.server.calls.append(self.path)
            return self.reply(self.server.events[1])
        if self.path == "/v1.0/me/todo/lists/extra":
            self.server.extra_lists[0].update(fields)
            return self.reply(self.server.extra_lists[0])
        if self.path == "/v1.0/me/todo/lists/extra/tasks/child":
            item = self.server.extra_tasks[-1]
            assert self.headers["If-Match"] == item["@odata.etag"]
            assert fields == {"body": {"contentType": "text", "content": "Offline notes"}}
            item.update(fields)
            item["@odata.etag"] = "v2"
            return self.reply(item)
        if self.path.endswith("/child/extensions/Microsoft.OutlookServices.OpenTypeExtension.dev.thurn.task.v1"):
            assert self.headers["If-Match"] == self.server.extra_tasks[-1]["@odata.etag"]
            self.server.extra_tasks[-1]["extensions"] = [fields]
            return self.reply(fields)
        if self.path == "/v1.0/me/todo/lists/extra/tasks/second":
            assert fields == {"title": "Proofread"} or fields.keys() == {"recurrence"}
            item = self.server.extra_tasks[0]
        else:
            assert self.path == "/v1.0/me/todo/lists/work/tasks/first"
            assert fields.keys() == {"status"}
            item = self.server.tasks[0]
        if self.headers["If-Match"] != item["@odata.etag"]:
            return self.send(412)
        item.update(fields)
        item["@odata.etag"] += "x"
        self.reply(item)


with fixture.fixture_profile() as home, serve(Graph) as server:
    binary = fixture.fixture_cli()
    cfg = Path(home) / "config.toml"
    cfg.write_text('''[[account]]
name = "o365"
tasks_enabled = true
[[account.identity]]
address = "me@o365.example"
name = "Me"
[account.graph]
receive = true
[account.auth]
method = "oauth2"
provider = "microsoft"
[account.dav]
[account.cal]
''')
    cfg.chmod(0o600)
    env = fixture.environment(home, server.server_port, THURN_LOG="info")

    def calendar(*args):
        code, out = run(home, "calendar", *args, cli=binary, env=env)
        assert code == 0, out
        return out

    server.broken = server.expire = False
    server.tasks = [{"id": "first", "title": "Milk", "status": "notStarted", "@odata.etag": "v1",
                     "checklistItems": [{"displayName": "Oat"}]}]
    server.creates, server.interrupt, server.quiet = 0, None, False
    server.refused = False
    server.extra_lists, server.extra_tasks = [], []
    server.calls = []
    server.contact_mode, server.baselines = "initial", 0

    def contacts(mode, ok=True):
        server.contact_mode = mode
        code, out = run(home, "contacts", "sync", cli=binary, env=env)
        assert (code == 0) == ok, out
        with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
            return {url.rsplit("/", 1)[-1] for url, in db.execute("SELECT url FROM cards")}

    assert contacts("initial") == {"a", "home"}
    assert contacts("bad", ok=False) == {"a", "home"}
    assert contacts("update") == {"b", "home"}
    assert contacts("expired") == {"a", "home"}
    assert server.baselines == 2 and server.calls.count("/v1.0/me/contacts/delta") == 1
    print("PASS Graph contacts delta, incomplete pages, removal, reset and unsupported fallback")
    server.calls.clear()
    server.forbidden = False
    server.calendars = [
        dict(id="owner", name="Mine", isDefaultCalendar=True, owner={"address": "me@o365.example"}, canEdit=True, canShare=True),
        dict(id="other", name="Team", owner={"address": "other@example.org"}, canEdit=False, canShare=False),
    ]
    server.changes, server.cursor_error = [], None
    server.expect_inventory = False
    server.events = [
        dict(id=k, iCalUId=k, type="singleInstance", changeKey="1", subject="Event " + k,
             hasAttachments=k == "a", **{"@odata.etag": 'W/"v1"'},
             start=dict(dateTime="2026-12-25T12:00:00", timeZone="UTC"),
             end=dict(dateTime="2026-12-25T13:00:00", timeZone="UTC"))
        for k in ("a", "b")
    ]
    delta = "/v1.0/me/calendarView/delta"
    listing = "/v1.0/me/calendars/owner/events"
    attachments = "/v1.0/me/events/a/attachments"
    calendar("sync")
    assert server.calls.count(attachments) == server.calls.count(listing) == 1, server.calls
    server.expect_inventory = True
    server.calls.clear()
    calendar("sync")
    assert server.calls.count(delta) == 1 and not {listing, attachments}.intersection(server.calls), server.calls
    server.calls.clear()
    server.events[1].update(subject="Updated", changeKey="2", **{"@odata.etag": 'W/"v2"'})
    server.changes = [server.events[1]]
    calendar("sync")
    assert listing + "/b" in server.calls and listing not in server.calls, server.calls
    # Leaving the bounded time window does not mean the event was deleted.
    server.calls.clear()
    server.changes = [{"id": "a", "@removed": {"reason": "deleted"}}]
    calendar("sync")
    assert listing in server.calls and attachments not in server.calls, server.calls
    server.changes, server.cursor_error = [], "malformed"
    code, out = run(home, "calendar", "sync", cli=binary, env=env)
    assert code != 0, out
    with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
        events = list(db.execute("SELECT data FROM events WHERE data LIKE '%BEGIN:VEVENT%'"))
        assert len(events) == 3 and any("Updated" in row[0] for row in events), events
    server.calls.clear()
    server.cursor_error = 410
    calendar("sync")
    assert server.calls.count(delta) == 2 and listing in server.calls and attachments not in server.calls, server.calls
    server.expect_inventory = False
    log = (Path(home) / "data/thurn.log").read_text(encoding="utf-8")
    for entry in ("reason=delta current", "reason=calendar version check", "reason=delta cursor rejected",
                  "reason=event removed from view", "attachment_hits=1", "cursor retained"):
        assert entry in log, entry
    assert "cursor=primary" not in log and "plan.txt" not in log
    print("PASS Graph calendar delta, version inventory, partial updates, failed cursor, reset and attachment reuse")
    server.calls.clear()
    calendar("edit", "Updated", "--location", "Elm St")
    assert "/v1.0/me/events/b" in server.calls and listing in server.calls, server.calls
    assert "/v1.0/me/calendars/other/events" not in server.calls and attachments not in server.calls, server.calls
    print("PASS Graph event edit refreshes only the affected calendar")
    out = calendar("sharing", "o365", "Mine")
    assert "alex@example.org" in out and "View Only" in out and "Custom Access" in out, out
    server.calls.clear()
    assert "Sharing list unavailable" in calendar("sharing", "o365", "Team")
    assert not any(url.endswith("/calendarPermissions") for url in server.calls)
    server.forbidden = True
    out = calendar("sharing", "o365", "Mine")
    assert "Your access" in out and "Sharing list unavailable" in out, out
    calendar("pause", "Team")
    server.calls.clear()
    calendar("sync")
    assert not any("/other/" in url for url in server.calls)
    server.calendars.pop()
    calendar("sync")
    assert "Team" not in calendar("list")
    assert "Milk" in calendar("tasks")
    calendar("task-done", "Milk", "--offline")
    calendar("task-done", "Milk", "--undo", "--offline")
    assert not calendar("task-queue") and server.tasks[0]["status"] == "notStarted"
    calendar("task-done", "Milk")
    assert "[x] Milk" in calendar("tasks", "--all")
    server.tasks[0]["@odata.etag"] = "v3"
    code, out = run(home, "calendar", "task-done", "Milk", "--undo", cli=binary, env=env)
    assert code != 0 and server.tasks[0]["status"] == "completed", out
    server.broken = True
    code, out = run(home, "calendar", "sync", cli=binary, env=env)
    assert code != 0 and "Milk" in calendar("tasks", "--all"), out
    server.broken = False
    server.expire = True
    server.tasks = []
    calendar("sync")
    assert not server.expire
    assert "[conflict edit] Milk" in calendar("tasks", "--all")
    operation = calendar("task-queue").split()[0]
    assert "SUMMARY:Milk" in calendar("task-queue", "--show", operation)
    calendar("task-queue", "--discard", operation)
    assert "Milk" not in calendar("tasks", "--all")
    assert "Mine" in calendar("list") and "Errands" in calendar("list")
    calendar("new-task-list", "o365", "Later")
    calendar("rename-calendar", "Later", "Projects")
    assert "Projects" in calendar("list") and "Later" not in calendar("list")
    calendar("task-add", "Draft", "--calendar", "Projects", "--due", "2027-03-09", "--repeat", "weekly")
    assert "FREQ=WEEKLY" in calendar("tasks")
    assert run(home, "calendar", "task-done", "Draft", cli=binary, env=env)[0] != 0
    calendar("task-edit", "Draft", "--repeat", "monthly")
    assert "FREQ=MONTHLY" in calendar("tasks")
    calendar("task-edit", "Draft", "--repeat", "none")
    assert "FREQ=" not in calendar("tasks")
    calendar("task-edit", "Draft", "--title", "Proofread", "--offline")
    server.broken = True
    code, out = run(home, "calendar", "sync", cli=binary, env=env)
    assert code and "Errands" in out, out
    assert not calendar("task-queue") and server.extra_tasks[0]["title"] == "Proofread"
    server.broken = False
    print("PASS a failed Graph list reports an error without blocking unrelated queued edits")
    assert "Proofread" in calendar("tasks")
    calendar("task-delete", "Proofread")
    assert "Proofread" not in calendar("tasks", "--all")
    # Stop the sending process with its POST in flight. A second process
    # must neither take over its claim nor replay an ambiguous creation.
    for accepted in (False, True):
        server.accept = accepted
        server.interrupt, server.release = threading.Event(), threading.Event()
        before = server.creates
        with subprocess.Popen([binary, "calendar", "task-add", "Interrupted", "--calendar", "Projects"],
                              env=env) as client:
            try:
                assert server.interrupt.wait(10), "create did not reach the fixture"
                op, _, state, *_ = calendar("task-queue").split()
                assert state == "sending"
                assert run(home, "calendar", "task-queue", "--discard", op, cli=binary, env=env)[0] != 0
            finally:
                client.kill()
                client.wait(timeout=5)
                server.release.set()
        server.interrupt = None
        # Advance just the claim expiry, without a five-minute sleep.
        with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
            assert db.execute("UPDATE task_ops SET lease=0 WHERE op=?", (op,)).rowcount == 1
        calendar("sync")
        assert "uncertain" in calendar("task-queue")
        assert "SUMMARY:Interrupted" in calendar("task-queue", "--show", op)
        assert server.creates == before + 1
        calendar("task-queue", "--discard", op)
        assert calendar("tasks").count("Interrupted") == int(accepted)
    print("PASS interrupted task creates before and after acceptance, no duplicate POST on restart")
    server.refused = True
    code, _ = run(home, "calendar", "task-hierarchy", "Projects", "--enable", cli=binary, env=env)
    assert code != 0
    calendar("sync")
    assert "Interrupted" in calendar("tasks")
    server.refused = False
    calendar("task-hierarchy", "Projects", "--enable")
    calendar("task-add", "Child", "--calendar", "Projects", "--parent", "Interrupted", "--order", "-2")
    out = calendar("tasks", "--ids")
    assert "  [ ] Child" in out, out
    stable = next(line.split()[0] for line in out.splitlines() if "Child" in line)
    calendar("task-edit", "Child", "--notes", "Offline notes", "--offline")
    calendar("task-edit", "Child", "--order", "1", "--offline")
    calendar("sync")
    assert not calendar("task-queue") and server.extra_tasks[-1]["body"]["content"] == "Offline notes"
    server.quiet = True
    ext = server.extra_tasks[-1]["extensions"][0]
    assert ext["sortOrder"] == "1" and ext["parentKey"], ext
    # Reconstruct from a new database with only the fixture account settings.
    with fixture.fixture_profile() as fresh:
        other_cfg = Path(fresh) / "config.toml"
        other_cfg.touch(mode=0o600)
        other_cfg.write_text(cfg.read_text())
        for args in [("sync",), ("task-hierarchy", "Projects", "--enable"), ("tasks", "--ids")]:
            code, out = run(fresh, "calendar", *args, cli=binary, env=fixture.environment(fresh, server.server_port))
            assert code == 0, out
        assert stable in out and "  [ ] Child" in out, out
    # A missing extension target must remain visible until repaired. This
    # change does not advance the delta feed or the task revision.
    original_parent = ext["parentKey"]
    parent = server.extra_tasks[-2]
    assert parent["extensions"][0]["taskKey"] == original_parent
    parent["id"] = "new-parent-id"
    server.extra_tasks.insert(0, {"id": "third", "@removed": {}})
    server.quiet = False
    calendar("sync")
    assert "  [ ] Child" in calendar("tasks")
    server.quiet = True
    print("PASS a formerly unextended Graph parent retains children across an ID change")
    ext["parentKey"] = "11111111-2222-4333-8444-555555555555"
    calendar("sync")
    assert "Child (Missing parent)" in calendar("tasks")
    calendar("task-edit", "Child", "--parent", "-")
    ext = server.extra_tasks[-1]["extensions"][0]
    assert ext["parentKey"] == "" and ext["sortOrder"] == "1"
    print("PASS Graph hierarchy from fresh profile and explicit missing-parent repair")
    # A second client changes only the extension, without advancing the delta feed.
    ext["parentKey"] = original_parent
    calendar("sync")
    assert "  [ ] Child" in calendar("tasks")
    ext["parentKey"] = ""
    calendar("sync")
    assert "  [ ] Child" not in calendar("tasks")
    server.quiet = False
    server.extra_tasks[-1]["id"] = "after-move"
    server.extra_tasks.append({"id": "child", "@removed": {}})
    calendar("sync")
    assert stable in calendar("tasks", "--ids")
    calendar("task-hierarchy", "Projects", "--disable")
    assert "[ ] Child" in calendar("tasks")
    print("PASS Graph extension-only changes, stable identity after provider ID change and flat fallback")
    server.extra_lists[0].update(isOwner=False, isShared=True)
    calendar("sync")
    assert run(home, "calendar", "delete-calendar", "Projects", "--remove-contents", cli=binary, env=env)[0] != 0
    assert server.extra_lists and "[ ] Child" in calendar("tasks")
    server.refused = True
    before = server.creates
    assert run(home, "calendar", "task-add", "Denied", "--calendar", "Projects", cli=binary, env=env)[0] != 0
    denied = calendar("task-queue").split()[0]
    server.extra_lists[0].update(isOwner=True, isShared=False)
    server.refused = False
    calendar("sync")
    assert server.creates == before + 1
    assert "SUMMARY:Denied" in calendar("task-queue", "--show", denied)
    calendar("task-queue", "--discard", denied)
    print("PASS shared list protection and recovery of a denied edit without automatic replay")
    calendar("delete-calendar", "Projects", "--remove-contents")
    out = calendar("list")
    assert not server.extra_lists and "Projects" not in out and "Errands" in out and "Mine" in out, out
    print("PASS Graph task list and task creation, rename and deletion")
    print("PASS Graph task edits, 412 conflict, partial delta, expired cursor and cache isolation")
    print("PASS Graph permissions, restricted lists, paused sync and revoked access")
