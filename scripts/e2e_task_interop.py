"""Round-trip disposable VTODOs across independent profiles on loopback Radicale."""
from contextlib import ExitStack
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
import uuid
import xml.etree.ElementTree as ET

sys.path.insert(0, str(Path(__file__).resolve().parent))
from e2e_lib import DAV, QuietHandler, dav, run, serve


def profile(stack, name, endpoint=DAV):
    path = Path(stack.enter_context(tempfile.TemporaryDirectory()))
    config = path / "config.toml"
    config.touch(mode=0o600)
    config.write_text(f"""[[account]]
name = "{name}"
mail_enabled = false
tasks_enabled = true
[[account.identity]]
address = "test@example.org"
[account.imap]
host = "127.0.0.1"
user = "test"
[account.auth]
method = "password"
password = "pass"
[account.cal]
url = "{endpoint}/"
""")

    def call(*args, ok=True):
        code, out = run(path, "calendar", *args, env={"TZ": "UTC"}, timeout=20)
        assert (code == 0) == ok, (args, out)
        return out

    call("sync")
    return call, path


def record(path, title):
    with sqlite3.connect(path / "data" / "thurn.db") as db:
        row, = db.execute("SELECT url,etag,data FROM events WHERE data LIKE ?", (f"%SUMMARY:{title}\r%",))
        url, etag, data = row
    assert url.startswith(DAV + "/") and etag
    return url[len(DAV):], etag, data.replace("\r\n", "\n")


def uid(data):
    return re.search(r"^UID:(.+)$", data, re.M)[1]


class ReadOnly(QuietHandler):
    """Mirror the fixture's discovery and REPORTs with DAV:read privileges only."""
    def read(self):
        request = self.rfile.read(int(self.headers.get("Content-Length", "0"))).decode()
        status, body = dav(self.command, self.path, request, {
            "Depth": self.headers.get("Depth", "0"), "Content-Type": "application/xml"})
        if self.command == "PROPFIND" and status == 207:
            root = ET.fromstring(body)
            for acl in root.iter("{DAV:}current-user-privilege-set"):
                acl.clear()
                ET.SubElement(ET.SubElement(acl, "{DAV:}privilege"), "{DAV:}read")
            body = ET.tostring(root, encoding="unicode")
        self.send(status, body.encode(), {"Content-Type": "application/xml"})

    do_PROPFIND = do_REPORT = read

    def refused(self):
        self.server.writes.append(self.command)
        self.send(403)

    do_PUT = do_MOVE = do_DELETE = do_PROPPATCH = refused


with ExitStack() as stack:
    first, one = profile(stack, "first")
    name = "List-" + uuid.uuid4().hex[:10]
    target = first("homes", "first").split()[0]
    # Confirm creation through DAV discovery alone. An account-wide sync
    # would also deliver the unrelated offline draft.
    op = first("task-add", "Offline", "--offline", "--calendar", "Calendar").split()[-1]
    assert "Tasks" in first("new-task-list", "first", name, "--home", target)
    stack.callback(first, "delete-calendar", name, "--remove-contents")
    assert op in first("task-queue")
    first("task-queue", "--discard", op)
    with sqlite3.connect(one / "data" / "thurn.db") as db:
        assert not db.execute("SELECT 1 FROM account_state WHERE key GLOB 'calendar.created.*'").fetchone()
    print("PASS list creation leaves unrelated offline edits queued")
    second, two = profile(stack, "second")
    first("task-add", "Offline parent", "--calendar", name)
    first("task-add", "Offline child", "--calendar", name, "--offline")
    first("task-done", "Offline parent", "--offline")
    first("task-edit", "Offline parent", "--notes", "Still editable", "--offline")
    first("task-edit", "Offline child", "--parent", "Offline parent", "--order", "5", "--offline")
    first("task-edit", "Offline child", "--order", "9", "--offline")
    assert len(first("task-queue").splitlines()) == 2
    first("sync")
    second("sync")
    assert not first("task-queue")
    assert "  [ ] Offline child" in second("tasks", "--all")
    assert "DESCRIPTION:Still editable" in record(two, "Offline parent")[2]
    href, tag, child_data = record(two, "Offline child")
    assert "X-APPLE-SORT-ORDER:9" in child_data and "[pending" not in child_data
    child_data = child_data.replace("STATUS:NEEDS-ACTION", "STATUS:CANCELLED")
    assert dav("PUT", href, child_data.replace("\n", "\r\n"), {"If-Match": tag, "Content-Type": "text/calendar"})[0] in (201, 204)
    first("sync")
    first("task-done", "Offline child", ok=False)
    first("task-edit", "Offline child", "--parent", "-", "--title", "Cancelled")
    assert "[cancelled] Cancelled" in first("tasks", "--all")
    first("task-delete", "Cancelled")
    first("task-delete", "Offline parent")
    first("task-add", "Earlier", "--calendar", name, "--offline")
    first("task-add", "Later", "--calendar", name, "--offline")
    first("task-edit", "Earlier", "--parent", "Later", "--offline")
    first("sync")
    assert not first("task-queue") and "  [ ] Earlier" in first("tasks")
    first("task-delete", "Earlier")
    first("task-delete", "Later")
    print("PASS repeated offline edits, nesting and reordering, cancelled task editing")

    # Lose the lease either before sending or after acceptance. Only the
    # still-unmodified revision may be retried. Never replay over another edit.
    for accepted in (False, True):
        first("task-add", "Recover", "--calendar", name)
        for deleting in (False, True):
            if deleting:
                first("task-delete", "Recover", "--offline")
            else:
                first("task-edit", "Recover", "--notes", "Recovered", "--offline")
            with sqlite3.connect(one / "data" / "thurn.db") as db:
                op, url, tag, draft = db.execute("SELECT op,address,revision,draft FROM task_ops").fetchone()
                db.execute("UPDATE task_ops SET state='sending',lease=0 WHERE op=?", (op,))
            if accepted:
                assert url.startswith(DAV + "/")
                code, _ = dav("DELETE" if deleting else "PUT", url[len(DAV):], draft or "",
                              {"If-Match": tag, "Content-Type": "text/calendar"})
                assert code in (200, 204)
            first("sync")
            assert not first("task-queue") and op in first("task-queue", "--history")
            second("sync")
            if deleting:
                assert "Recover" not in second("tasks")
            else:
                assert "DESCRIPTION:Recovered" in record(two, "Recover")[2]
    first("task-add", "Concurrent", "--calendar", name)
    second("sync")
    first("task-delete", "Concurrent", "--offline")
    with sqlite3.connect(one / "data" / "thurn.db") as db:
        db.execute("UPDATE task_ops SET state='sending',lease=0")
    second("task-edit", "Concurrent", "--notes", "Other client")
    first("sync", ok=False)
    conflict = first("task-queue")
    assert "conflict" in conflict
    first("sync")
    assert first("task-queue") == conflict and "Other client" in record(one, "Concurrent")[2]
    first("task-queue", "--discard", conflict.split()[0])
    first("task-delete", "Concurrent")
    print("PASS interrupted edit and delete before and after server acceptance, changed revision protected")
    for title in ["Alpha", "Beta"]:
        first("task-add", title, "--calendar", name)
    first("task-add", "Child", "--parent", "Alpha", "--order", "-5", "--calendar", name,
          "--due", "2027-03-15", "--notes", "Preserve me")
    second("sync")
    alpha = uid(record(one, "Alpha")[2])
    beta = uid(record(one, "Beta")[2])
    href, original, data = record(two, "Child")
    child = uid(data)
    assert f"RELATED-TO;RELTYPE=PARENT:{alpha}" in data and "20270315" in data
    assert "  [ ] Child" in second("tasks", "--calendar", name)
    second("task-edit", "Child", "--parent", "Beta", "--order", "3", "--title", "Moved")
    first("sync")
    url, changed, data = record(one, "Moved")
    assert url == href and original != changed and uid(data) == child
    assert f"RELATED-TO;RELTYPE=PARENT:{beta}" in data and "DESCRIPTION:Preserve me" in data
    first("task-done", "Moved")
    second("sync")
    assert "[x] Moved" in second("tasks", "--all")
    second("task-done", "Moved", "--undo")
    first("sync")
    assert "  [ ] Moved" in first("tasks", "--calendar", name)

    with sqlite3.connect(one / "data" / "thurn.db") as db:
        journal, = db.execute("SELECT value FROM account_state WHERE key='task.activity.v1'").fetchone()
        assert "Provider confirmed" in journal and "Moved" not in journal

    # An external client owns a series with an exclusion and a moved occurrence.
    series_id = uuid.uuid4().hex
    series_href = href.rsplit("/", 1)[0] + "/" + series_id + ".ics"
    series = f"""BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//Thurn test//EN
BEGIN:VTODO
UID:{series_id}
SUMMARY:Weekly check
DTSTAMP:20270101T000000Z
DTSTART:20270101T090000Z
RRULE:FREQ=WEEKLY;COUNT=5
EXDATE:20270108T090000Z
END:VTODO
BEGIN:VTODO
UID:{series_id}
SUMMARY:Moved check
DTSTAMP:20270101T000000Z
RECURRENCE-ID:20270115T090000Z
DTSTART:20270116T090000Z
END:VTODO
END:VCALENDAR
"""
    assert dav("PUT", series_href, series.replace("\n", "\r\n"),
               {"If-None-Match": "*", "Content-Type": "text/calendar"})[0] == 201
    first("sync")
    first("task-done", "Weekly check", ok=False)
    first("task-edit", "Moved check", "--notes", "Unsafe edit", ok=False)
    assert not first("task-queue")
    second("sync")
    _, tag, saved = record(two, "Weekly check")
    assert "EXDATE:20270108T090000Z" in saved and "RECURRENCE-ID:20270115T090000Z" in saved
    assert dav("DELETE", series_href, "", {"If-Match": tag})[0] in (200, 204)
    first("sync")
    second("sync")
    print("PASS series exclusions and detached occurrences survive both profiles")

    # An independent writer uses the default parent relation, custom fields
    # and an explicit sibling order. Read it back after a Thurn edit.
    href, tag, data = record(one, "Moved")
    data = data.replace("RELATED-TO;RELTYPE=PARENT:", "RELATED-TO:").replace(
        "X-APPLE-SORT-ORDER:3", "X-APPLE-SORT-ORDER:-11\nX-EXAMPLE-PRIVATE:opaque\nX-THURN-PLANNED-V1;VALUE=DATE:20270312")
    assert "X-EXAMPLE-PRIVATE" in data
    assert dav("PUT", href, data.replace("\n", "\r\n"), {"If-Match": tag, "Content-Type": "text/calendar"})[0] in (201, 204)
    second("sync")
    second("task-edit", "Moved", "--notes", "From second")
    first("sync")
    _, newer, data = record(one, "Moved")
    assert newer != tag and uid(data) == child
    for field in ("X-EXAMPLE-PRIVATE:opaque", "X-THURN-PLANNED-V1", "20270312", "20270315", "DESCRIPTION:From second"):
        assert field in data, field
    first("task-add", "Sibling", "--calendar", name, "--parent", "Beta", "--order", "-11")
    first("task-add", "Last", "--calendar", name, "--parent", "Beta")
    second("sync")
    fresh, three = profile(stack, "fresh")
    rows = fresh("tasks", "--calendar", name)
    assert rows == first("tasks", "--calendar", name) == second("tasks", "--calendar", name)
    assert rows.count("  [ ]") == 3 and rows.index("Beta") < rows.index("Moved") < rows.index("Last"), rows
    assert uid(record(three, "Moved")[2]) == child
    print("PASS independent profiles, reparenting, ETags, completion, external edits and fresh ordering")

    # Each CLI call reopens the database. An incoming child can precede its
    # parent or outlive it, without a sync rewriting its original relationship.
    base = href.rsplit("/", 1)[0]
    def put(task, extra=""):
        raw = (f"BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:{task}\nSUMMARY:{task}\n"
               f"DTSTAMP:20261219T120000Z\n{extra}END:VTODO\nEND:VCALENDAR\n")
        assert dav("PUT", f"{base}/{task}.ics", raw.replace("\n", "\r\n"),
                   {"If-None-Match": "*", "Content-Type": "text/calendar"})[0] == 201

    put("Early", "RELATED-TO:Late\n")
    first("sync")
    assert "Early (Missing parent)" in first("tasks", "--calendar", name)
    _, early_tag, _ = record(one, "Early")
    put("Late")
    first("sync")
    assert "  [ ] Early" in first("tasks", "--calendar", name)
    assert dav("DELETE", base + "/Late.ics")[0] in (200, 204)
    first("sync")
    assert "Early (Missing parent)" in first("tasks", "--calendar", name)
    assert record(one, "Early")[1] == early_tag
    first("task-edit", "Early", "--parent", "-")
    assert "RELATED-TO" not in record(one, "Early")[2]
    print("PASS out-of-order creation and deletion, orphan recovery and explicit repair")

    # Offline changes survive restart. Independent edits merge. Overlapping
    # reorders retain both the winner and the losing client's proposed order.
    first("task-edit", "Sibling", "--notes", "Offline notes", "--offline")
    second("task-edit", "Sibling", "--order", "21")
    first("sync")
    assert not first("task-queue")
    second("sync")
    data = record(two, "Sibling")[2]
    assert "DESCRIPTION:Offline notes" in data and "X-APPLE-SORT-ORDER:21" in data
    first("task-edit", "Sibling", "--order", "32", "--offline")
    second("task-edit", "Sibling", "--order", "43")
    first("sync", ok=False)
    queue = first("task-queue")
    assert "conflict" in queue, queue
    assert "X-APPLE-SORT-ORDER:32" in first("task-queue", "--show", queue.split()[0])
    first("sync")
    assert first("task-queue") == queue and "X-APPLE-SORT-ORDER:43" in record(one, "Sibling")[2]
    first("task-queue", "--discard", queue.split()[0])
    first("task-edit", "Sibling", "--order", "32")
    second("sync")
    assert "X-APPLE-SORT-ORDER:32" in record(two, "Sibling")[2]
    assert second("tasks", "--calendar", name).count("Sibling") == 1
    print("PASS two-client merge, conflicting offline reorder, restart and explicit retry")

    first("task-delete", "Alpha", "--offline")
    second("task-add", "New child", "--parent", "Alpha", "--calendar", name)
    first("sync", ok=False)
    queue = first("task-queue")
    assert "conflict" in queue and "delete" in queue, queue
    fresh("sync")
    assert "  [ ] New child" in fresh("tasks", "--calendar", name)
    first("task-queue", "--discard", queue.split()[0])
    first("task-delete", "New child")
    first("task-delete", "Alpha")
    second("sync")
    assert "Alpha" not in second("tasks", "--calendar", name)
    print("PASS late child prevents stale parent deletion, child-first removal succeeds")

    with serve(ReadOnly) as server:
        server.writes = []
        viewer, _ = profile(stack, "viewer", f"http://127.0.0.1:{server.server_port}")
        assert "  [ ] Moved" in viewer("tasks", "--calendar", name)
        for cmd in [("task-add", "Forbidden", "--calendar", name), ("task-edit", "Moved", "--title", "Forbidden"),
                    ("task-done", "Moved"), ("task-delete", "Moved")]:
            viewer(*cmd, ok=False)
        assert not server.writes and not viewer("task-queue")
    print("PASS read-only list reconstructs hierarchy without allowing edits or queued writes")

    second("task-delete", "Moved")
    for client in (first, fresh):
        client("sync")
        assert "Moved" not in client("tasks", "--all")
    # A mixed collection must preserve events while tasks change.
    first("add", name, "2027-03-10 14:00", "--calendar", "Calendar")
    stack.callback(first, "delete", name)
    first("task-add", name + "-parent", "--calendar", "Calendar")
    first("task-add", name + "-child", "--calendar", "Calendar", "--parent", name + "-parent")
    second("sync")
    assert "  [ ] " + name + "-child" in second("tasks", "--calendar", "Calendar")
    for suffix in ("-child", "-parent"):
        second("task-delete", name + suffix)
    first("sync")
    assert name not in first("tasks", "--calendar", "Calendar")
    assert "BEGIN:VEVENT" in first("show", name, "--calendar", "Calendar")
    print("PASS cross-profile deletion and mixed-list event preservation")
