"""Test CalDAV sync against Radicale, including recurring events, exceptions, and local
and remote edits and deletions. Verify that calendar operations do not send mail.

Usage: python3 -I -u scripts/e2e_calendar.py
"""
import os, shutil, sqlite3, sys, tempfile
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_lib as lib
from e2e_lib import Checks, DAV, DOVECOT_IMAP, dav, dav_hrefs, serve
from test_paths import PASSWORD_COMMAND

CAL = "/test/calendar/"
check = Checks()


def run(home, *args):
    return lib.run(home, *args, env={"TZ": "UTC", "THURN_TEST_PASSWORD": "pass"})


def hrefs():
    return dav_hrefs(CAL)


def put(name, body):
    return dav("PUT", CAL + name, body.replace("\n", "\r\n"), {"Content-Type": "text/calendar"})[0]


for h in hrefs():
    dav("DELETE", h)
put("standup.ics", """BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//e2e//EN
BEGIN:VEVENT
UID:standup
SUMMARY:Stand-up
DTSTART:20261207T090000Z
DTEND:20261207T091500Z
RRULE:FREQ=DAILY;COUNT=5
EXDATE:20261209T090000Z
END:VEVENT
BEGIN:VEVENT
UID:standup
RECURRENCE-ID:20261210T090000Z
SUMMARY:Stand-up (late)
DTSTART:20261210T110000Z
DTEND:20261210T111500Z
END:VEVENT
END:VCALENDAR
""")
put("trip.ics", """BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//e2e//EN
BEGIN:VEVENT
UID:trip
SUMMARY:Trip
DTSTART;VALUE=DATE:20261212
DTEND;VALUE=DATE:20261214
END:VEVENT
END:VCALENDAR
""")

home = tempfile.mkdtemp(prefix="thurn-cal-")
with open(os.path.join(home, "config.toml"), "w") as f:
    f.write(f"""[[account]]
name = "test"
[[account.identity]]
address = "test@example.com"
[account.imap]
host = "127.0.0.1"
port = {DOVECOT_IMAP}
security = "plain"
user = "test"
[account.auth]
method = "password"
password = "pass"
[account.cal]
url = "{DAV}/"
""")
os.chmod(os.path.join(home, "config.toml"), 0o600)

print("== sync")
code, out = run(home, "calendar", "sync")
check(code == 0 and "2 events in 1 calendars" in out, f"first sync → {out!r}")
code, out = run(home, "calendar", "list")
check("Calendar [test]" in out, f"list → {out!r}")

code, out = run(home, "calendar", "show", "standup", "--calendar", "Calendar")
check(code == 0 and "UID:standup" in out and "RECURRENCE-ID:" in out, "read a cached calendar record by UID with its exceptions")
check(run(home, "calendar", "show", "missing record")[0] != 0, "missing calendar record returns an error")

print("== agenda: repeats, an exception, a moved one, all-day")
code, out = run(home, "calendar", "agenda", "2026-12-07", "7")
lines = out.splitlines()
expect = [
    "Mon 2026-12-07 09:00–09:15  Stand-up (repeats) [Calendar]",
    "Tue 2026-12-08 09:00–09:15  Stand-up (repeats) [Calendar]",
    "Thu 2026-12-10 11:00–11:15  Stand-up (late) (repeats) [Calendar]",
    "Fri 2026-12-11 09:00–09:15  Stand-up (repeats) [Calendar]",
    "Sat 2026-12-12 – Sun 2026-12-13  Trip [Calendar]",
]
check(lines == expect, "agenda:\n      " + "\n      ".join(lines))

print("== add here")
code, out = run(home, "calendar", "add", "Dentist", "2026-12-08 14:00", "2026-12-08 14:45", "--location", "Main St")
check(code == 0 and "added Dentist" in out, f"add → {out.splitlines()[0] if out else out!r}")
found = [h for h in hrefs() if "standup" not in h and "trip" not in h]
check(len(found) == 1, f"the server has it: {found}")
_, ics = dav("GET", found[0]) if found else (0, "")
check("SUMMARY:Dentist" in ics and "LOCATION:Main St" in ics and "DTSTART;TZID=UTC:20261208T140000" in ics, "as iCalendar on the server")
code, out = run(home, "calendar", "add", "Gym", "2026-12-07 18:00", "--repeat", "weekly")
code, out = run(home, "calendar", "agenda", "2026-12-07", "15")
check(out.count("Gym (repeats)") == 3, f"weekly: 3 in 15 days → {out.count('Gym')}")
check("Tue 2026-12-08 14:00–14:45  Dentist @ Main St [Calendar]" in out, "the new event in the agenda")

print("== changed and deleted elsewhere")
put("trip.ics", """BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//e2e//EN
BEGIN:VEVENT
UID:trip
SUMMARY:Trip to Lyon
DTSTART;VALUE=DATE:20261212
DTEND;VALUE=DATE:20261215
END:VEVENT
END:VCALENDAR
""")
dav("DELETE", CAL + "standup.ics")
code, out = run(home, "calendar", "sync")
check(code == 0, f"sync → {out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-07", "10")
check("Sat 2026-12-12 – Mon 2026-12-14  Trip to Lyon" in out, f"the change arrives → {out!r}")
check("Stand-up" not in out, "the delete arrives")

print("== edit here (a meeting: no scheduling mail from the server)")
put("board.ics", """BEGIN:VCALENDAR
VERSION:2.0
PRODID:-//e2e//EN
BEGIN:VEVENT
UID:board
SUMMARY:Board
DTSTART:20261210T140000Z
DTEND:20261210T150000Z
ORGANIZER:mailto:alice@example.com
ATTENDEE;RSVP=TRUE:mailto:test@example.com
BEGIN:VALARM
ACTION:DISPLAY
TRIGGER:-PT10M
END:VALARM
END:VEVENT
END:VCALENDAR
""")
run(home, "calendar", "sync")
code, out = run(home, "calendar", "edit", "Board", "--title", "Board meeting", "--location", "Room 4")
check(code == 0 and "saved Board meeting" in out, f"edit → {out!r}")
_, ics = dav("GET", CAL + "board.ics")
check("SUMMARY:Board meeting" in ics and "LOCATION:Room 4" in ics, "changed on the server")
check("ATTENDEE;RSVP=TRUE;SCHEDULE-AGENT=CLIENT:mailto:test@example.com" in ics and "ORGANIZER;SCHEDULE-AGENT=CLIENT:" in ics, "attendees marked: the server sends nothing")
check("BEGIN:VALARM" in ics and "SEQUENCE:" not in ics.replace("SEQUENCE:0", ""), "the rest kept (alarm), the organizer's revision kept (an attendee does not raise SEQUENCE)")
code, out = run(home, "calendar", "agenda", "2026-12-10", "1")
check("14:00–15:00  Board meeting @ Room 4" in out, f"and here → {out!r}")
# Reject a stale edit after a remote change.
put("board.ics", ics.replace("Room 4", "Room 5"))
code, out = run(home, "calendar", "edit", "Board meeting", "--location", "Room 6")
check(code != 0 and "changed elsewhere" in out, f"stale edit refused → {out!r}")

print("== delete one time of a repeating event")
for args in [("--onn", "2026-12-14"), ("--on",), ("--on", "2026-12-14", "--following", "2026-12-14")]:
    code, out = run(home, "calendar", "delete", "Gym", *args)
    check(code != 0, f"rejected invalid deletion options {args}")
code, out = run(home, "calendar", "delete", "Gym", "--on=2026-12-14")
check(code == 0, f"delete one → {out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-07", "15")
check(out.count("Gym (repeats)") == 2 and "Mon 2026-12-14 18:00" not in out, f"that one gone, the others stay → {out.count('Gym')}")
gym = [h for h in hrefs() if "Gym" in dav("GET", h)[1]]
check(gym and "EXDATE" in dav("GET", gym[0])[1], "as an EXDATE on the server")

print("== this and following")
code, out = run(home, "calendar", "add", "Swim", "2026-12-07 07:00", "--repeat", "weekly", "--alert", "10")
code, out = run(home, "calendar", "edit", "Swim", "--title", "Swim (pool B)", "--following", "2026-12-21")
check(code == 0 and "from 2026-12-21 on" in out, f"edit from a date on → {out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-07", "35")
swims = [l for l in out.splitlines() if "Swim" in l]
check([l.split("  ")[1].split(" (repeats)")[0] for l in swims] == ["Swim", "Swim", "Swim (pool B)", "Swim (pool B)", "Swim (pool B)"], f"two before, the rest renamed → {swims}")
code, out = run(home, "calendar", "delete", "Swim (pool B)", "--following", "2027-01-04")
check(code == 0, f"delete from a date on → {out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-07", "60")
check(out.count("Swim") == 4, f"four left → {out.count('Swim')}")
stored = [dav("GET", h)[1] for h in hrefs() if "Swim" in dav("GET", h)[1]]
check(any("BEGIN:VALARM" in x and "TRIGGER:-PT10M" in x for x in stored), "the alert is in the event")
code, out = run(home, "calendar", "delete", "Swim", "--following=2026-12-07")
check(code == 0, f"delete starting at the first occurrence → {out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-07", "35")
check(all("  Swim (repeats)" not in line for line in out.splitlines()), "no occurrences remain in the original series")

print("== delete here")
code, out = run(home, "calendar", "delete", "Dentist")
check(code == 0, f"delete → {out!r}")
check(not any("Dentist" in dav("GET", h)[1] for h in hrefs()), "gone from the server")
code, out = run(home, "calendar", "agenda", "2026-12-07", "10")
check("Dentist" not in out, "and here")

print("== time zones: entered in Eastern, shown in Pacific")
code, out = run(home, "calendar", "add", "East call", "2026-12-16 12:00", "--tz", "America/New_York")
check(code == 0, f"add with --tz → {out.splitlines()[0] if out else out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-16", "1", "--tz", "America/Los_Angeles")
check("09:00–10:00  East call" in out, f"noon Eastern is 9:00 Pacific → {out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-16", "1")
check("17:00–18:00  East call" in out, f"and 17:00 UTC → {out!r}")
east = [h for h in hrefs() if "East call" in dav("GET", h)[1]]
check(east and "DTSTART;TZID=America/New_York:20261216T120000" in dav("GET", east[0])[1], "kept in its own zone on the server")

print("== more calendars on the server")
code, out = run(home, "calendar", "new-calendar", "test", "Work", "--color", "#16a34a")
check(code == 0, f"new calendar → {out!r}")
code, out = run(home, "calendar", "list")
check("Work [test]" in out and "Calendar [test]" in out, f"both listed → {out!r}")
code, out = run(home, "calendar", "add", "Planning", "2026-12-17 10:00", "--calendar", "Work")
code, out = run(home, "calendar", "agenda", "2026-12-17", "1")
check("Planning [Work]" in out, f"an event in it → {out!r}")
code, out = run(home, "calendar", "move", "Planning", "--to", "Calendar")
check(code == 0, f"move to another calendar → {out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-17", "1")
check("Planning [Calendar]" in out and "[Work]" not in out, f"now in the other one → {out!r}")
moved = [h for h in hrefs() if "Planning" in dav("GET", h)[1]]
check(len(moved) == 1 and moved[0].startswith(CAL), f"on the server: only in the new calendar → {moved}")
code, out = run(home, "calendar", "delete-calendar", "Work", "--remove-contents")
check(code == 0, f"delete calendar → {out!r}")
code, out = run(home, "calendar", "list")
check("Work" not in out, "gone")

print("== subscriptions (read only)")
import http.server, functools
feed_dir = tempfile.mkdtemp(prefix="thurn-feed-")
with open(os.path.join(feed_dir, "holidays.ics"), "w") as f:
    f.write("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//e2e//EN\r\nBEGIN:VEVENT\r\nUID:h1\r\nSUMMARY:Winter Holiday\r\nDTSTART;VALUE=DATE:20261225\r\nDTEND;VALUE=DATE:20261226\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:h2\r\nSUMMARY:New Year\r\nDTSTART;VALUE=DATE:20270101\r\nDTEND;VALUE=DATE:20270102\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *a):
        pass
with serve(functools.partial(Quiet, directory=feed_dir)) as srv:
    feed = f"http://127.0.0.1:{srv.server_address[1]}/holidays.ics"
    code, out = run(home, "calendar", "subscribe", "Holidays", feed, "--color", "#dc2626")
    check(code == 0 and "subscribed to Holidays (1 fetched)" in out, f"subscribe → {out!r}")
    code, out = run(home, "calendar", "list")
    check("Holidays [subscription] (read only)" in out, f"listed read only → {out!r}")
    code, out = run(home, "calendar", "agenda", "2026-12-24", "10")
    check("Fri 2026-12-25 all day  Winter Holiday [Holidays]" in out and "New Year [Holidays]" in out, f"its events → {out!r}")
    code, out = run(home, "calendar", "edit", "Winter Holiday", "--title", "Mine now")
    check(code != 0 and "read only" in out, f"can't be changed → {out!r}")
    code, out = run(home, "calendar", "unsubscribe", "Holidays")
    code, out = run(home, "calendar", "agenda", "2026-12-24", "10")
    check("Holiday" not in out, "unsubscribed: gone")
shutil.rmtree(feed_dir)

print("== import and export")
imp = os.path.join(home, "in.ics")
with open(imp, "w") as f:
    f.write("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:imp-1\r\nSUMMARY:Imported one\r\nDTSTART:20261218T150000Z\r\nDTEND:20261218T160000Z\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:imp-2\r\nSUMMARY:Imported two\r\nDTSTART;VALUE=DATE:20261219\r\nDTEND;VALUE=DATE:20261220\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
code, out = run(home, "calendar", "import", imp, "--calendar", "Calendar")
check(code == 0 and "imported 2 events" in out, f"import → {out!r}")
code, out = run(home, "calendar", "import", imp, "--calendar", "Calendar")
code, out = run(home, "calendar", "agenda", "2026-12-18", "2")
check(out.count("Imported one") == 1 and out.count("Imported two") == 1, f"again: updated, not doubled → {out!r}")
exp = os.path.join(home, "out.ics")
code, out = run(home, "calendar", "export", "Calendar", exp)
text = open(exp).read() if os.path.exists(exp) else ""
check(code == 0 and "SUMMARY:Imported one" in text and "X-WR-CALNAME:Calendar" in text and "X-THURN" not in text, "export")

print("== dedicated lists and calendar homes")
code, out = run(home, "calendar", "homes", "test")
check(code == 0 and "/test/" in out, f"writable home → {out!r}")
target = out.split()[0]
code, out = run(home, "calendar", "new-task-list", "test", "Errands", "--home", target + "wrong/")
check(code != 0, "refuse unadvertised calendar home")
code, out = run(home, "calendar", "new-task-list", "test", "Errands", "--home", target)
check(code == 0 and "Tasks" in out, f"task-only creation → {out!r}")
code, out = run(home, "calendar", "browse", "test")
check("Errands" in out and "Events and tasks" in out, f"browse both kinds → {out!r}")
code, out = run(home, "calendar", "task-add", "Pick up", "--calendar", "Errands")
check(code == 0, f"write VTODO → {out!r}")
code, out = run(home, "calendar", "task-add", "Part", "--calendar", "Errands", "--parent", "Pick up", "--order", "-2")
check(code == 0 and "  [ ] Part" in run(home, "calendar", "tasks")[1], f"nested VTODO → {out!r}")
code, out = run(home, "calendar", "task-edit", "Part", "--notes", "Keep me", "--title", "Stop")
check(code == 0 and "  [ ] Stop" in run(home, "calendar", "tasks")[1], f"edit nested task → {out!r}")
code, out = run(home, "calendar", "task-delete", "Stop")
check(code == 0 and "Stop" not in run(home, "calendar", "tasks")[1], f"remove nested task → {out!r}")
code, out = run(home, "calendar", "add", "Wrong kind", "2027-01-05", "--calendar", "Errands")
check(code != 0, "no event in task-only list")
code, out = run(home, "calendar", "task-add", "Queued", "--calendar", "Errands", "--offline")
check(code == 0 and "[pending create] Queued" in run(home, "calendar", "tasks")[1], f"offline create → {out!r}")
op = out.split()[-1]
check("SUMMARY:Queued" in run(home, "calendar", "task-queue", "--show", op)[1], "pending task survives restart")
check(run(home, "calendar", "task-queue", "--discard", op)[0] == 0, "undo before sync")
run(home, "calendar", "task-edit", "Pick up", "--title", "Pick up today", "--offline")
run(home, "calendar", "sync")
check("Pick up today" in run(home, "calendar", "tasks")[1] and not run(home, "calendar", "task-queue")[1], "pending edit committed after restart")
def task_command(*args):
    code, out = run(home, "calendar", *args)
    assert code == 0, (args, out)
    return out


undo = task_command("task-queue", "--history").split()[0]
task_command("task-queue", "--undo", undo)
assert "Pick up today" not in task_command("tasks")
# Simulate losing the acknowledgement after a server accepted a create.
# Recovery must use the UID and original fields, even at a different href.
lost = task_command("task-add", "Receipt", "--calendar", "Errands", "--offline").split()[-1]
with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
    raw = db.execute("SELECT draft FROM task_ops WHERE op=?", (lost,)).fetchone()[0]
    url = db.execute("SELECT url FROM calendars WHERE name='Errands'").fetchone()[0]
    db.execute("UPDATE task_ops SET state='sending',lease=0 WHERE op=?", (lost,))
assert url.startswith(DAV + "/")
location = url[len(DAV):].rstrip("/") + "/other.ics"
assert dav("PUT", location, raw, {"Content-Type": "text/calendar", "If-None-Match": "*"})[0] == 201
task_command("sync")
assert task_command("tasks").count("Receipt") == 1 and not task_command("task-queue")
assert lost in task_command("task-queue", "--history")
task_command("task-queue", "--undo", lost)
assert "Receipt" not in task_command("tasks")
print("PASS accepted create reconciled by UID after lost acknowledgement")
parent_op = task_command("task-add", "Box", "--calendar", "Errands", "--offline").split()[-1]
task_command("task-add", "Lid", "--calendar", "Errands", "--offline", "--parent", "Box")
assert run(home, "calendar", "task-queue", "--discard", parent_op)[0] != 0
task_command("sync")
assert not task_command("task-queue")
before = task_command("tasks", "--ids", "--calendar", "Errands")
assert "  [ ] Lid" in before, before
task_command("new-task-list", "test", "Destination", "--home", target)
task_command("task-move", "Box", "--to", "Destination", "--offline")
# Stop at the parent acknowledgement, then resume in a new process.
with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
    child, = db.execute("SELECT op FROM task_delivery WHERE prerequisite IS NOT NULL").fetchone()
    db.execute("UPDATE task_delivery SET retry_at=unixepoch()+600 WHERE op=?", (child,))
task_command("sync")
with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
    assert db.execute("SELECT op, prerequisite FROM task_delivery").fetchall() == [(child, None)]
    db.execute("UPDATE task_delivery SET retry_at=0 WHERE op=?", (child,))
assert "Box" in task_command("tasks", "--calendar", "Destination")
task_command("sync")
after = task_command("tasks", "--ids", "--calendar", "Destination")
assert "Box" not in task_command("tasks", "--calendar", "Errands")
assert [r.split()[0] for r in before.splitlines() if "Box" in r or "Lid" in r] == [r.split()[0] for r in after.splitlines()], (before, after)
assert "  [ ] Lid" in after and not task_command("task-queue"), after
task_command("delete-calendar", "Destination", "--remove-contents")
print("PASS queued hierarchy, conditional DAV subtree move, stable IDs and post-sync undo")
code, out = run(home, "calendar", "pause", "Errands")
check(code == 0, "pause local sync without unsubscribing")
run(home, "calendar", "sync")
check("Errands" in run(home, "calendar", "browse", "test")[1], "paused list still exists remotely")
check("Pick up" not in run(home, "calendar", "tasks")[1], "paused tasks hidden")
code, out = run(home, "calendar", "resume", "Errands")
check(code == 0 and "Pick up" in run(home, "calendar", "tasks")[1], "resume restores list")
code, out = run(home, "calendar", "delete-calendar", "Errands", "--remove-contents")
check(code == 0, f"remove test list → {out!r}")
print("== tasks")
code, out = run(home, "calendar", "task-add", "Buy milk", "--due", "2026-12-20")
check(code == 0 and "added task Buy milk" in out, f"task-add → {out!r}")
code, out = run(home, "calendar", "task-add", "File taxes")
code, out = run(home, "calendar", "tasks")
check(out.splitlines() == ["[ ] Buy milk (due Sun 2026-12-20) [Calendar]", "[ ] File taxes [Calendar]"], f"tasks → {out!r}")
code, out = run(home, "calendar", "task-done", "Buy milk")
code, out = run(home, "calendar", "tasks")
check(out.splitlines() == ["[ ] File taxes [Calendar]"], f"done ones hidden → {out!r}")
code, out = run(home, "calendar", "tasks", "--all")
check("[x] Buy milk" in out, "and listed with --all")
milk = next(h for h in hrefs() if "Buy milk" in dav("GET", h)[1])
completed = dav("GET", milk)[1]
check("STATUS:COMPLETED" in completed and "PERCENT-COMPLETE:100" in completed
      and any(line.startswith("COMPLETED:") and line.endswith("Z") for line in completed.splitlines()),
      "completed VTODO has all three indicators and UTC time")
remote = completed.replace("SUMMARY:Buy milk", "SUMMARY:Buy milk\r\nRELATED-TO:parent\r\nX-CLIENT:preserve")
check(dav("PUT", milk, remote, {"Content-Type": "text/calendar"})[0] in (200, 201, 204), "second client edits task")
code, out = run(home, "calendar", "task-done", "Buy milk", "--undo")
check(code != 0 and "changed elsewhere" in out and "STATUS:COMPLETED" in dav("GET", milk)[1],
      "reopening from a stale task revision leaves the remote edit alone")
run(home, "calendar", "sync")
code, out = run(home, "calendar", "task-done", "Buy milk", "--undo")
opened = dav("GET", milk)[1]
check(code == 0 and "STATUS:NEEDS-ACTION" in opened and "PERCENT-COMPLETE:0" in opened
      and "COMPLETED:" not in opened and "RELATED-TO:parent" in opened and "X-CLIENT:preserve" in opened,
      "reopening after sync preserves the other client’s task fields")
code, out = run(home, "calendar", "agenda", "2026-12-20", "1")
check("Buy milk" not in out, "tasks aren't events")

print("== no mail")
for start in ["2026-12-29 10:00", "2026-12-30 11:00"]:
    code, out = run(home, "calendar", "add", "Planning", start)
    check(code == 0, f"created Planning on {start}")
for action in ["delete", "cancel"]:
    code, out = run(home, "calendar", action, "Planning")
    check(code != 0 and "multiple events" in out, f"{action} requires a unique title")
code, out = run(home, "calendar", "agenda", "2026-12-29", "2")
check(out.count("Planning") == 2, "both events survived the ambiguous commands")
code, out = run(home, "unknown-command")
check(code != 0, "unknown commands return a failure status")
cache = os.path.join(home, "data", "outbox")
check(not os.path.exists(cache) or not os.listdir(cache), "nothing queued to send")

# Duplicate UIDs across accounts must resolve against the selected destination’s DAV credentials.
code, out = run(home, "account", "add", "other@example.com", "--name", "other",
                "--imap-host", "127.0.0.1", "--imap-port", str(DOVECOT_IMAP), "--imap-security", "plain",
                "--smtp-host", "none", "--user", "other", "--password-cmd", PASSWORD_COMMAND, "--caldav-url", DAV + "/", "--no-test")
check(code == 0, f"configured the destination account → {out!r}")
code, out = run(home, "calendar", "new-calendar", "other", "Travel")
check(code == 0, f"created destination calendar → {out!r}")
with open(imp) as f:
    updated = f.read().replace("SUMMARY:Imported one", "SUMMARY:Imported one updated")
with open(imp, "w", newline="\r\n") as f:
    f.write(updated)
for _ in range(2):
    code, out = run(home, "calendar", "import", imp, "--calendar", "Travel")
    check(code == 0 and "imported 2 events" in out, f"imported into the selected calendar → {out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-18", "1")
check(out.count("Imported one updated [Travel]") == 1 and out.count("Imported one [Calendar]") == 1,
      f"reimport updated the selected copy and preserved the original → {out!r}")
code, out = run(home, "calendar", "delete-calendar", "Travel", "--remove-contents")
check(code == 0, f"removed test calendar → {out!r}")
code, out = run(home, "calendar", "agenda", "2026-12-18", "1")
check("Imported one [Calendar]" in out and "[Travel]" not in out, "removing the destination preserves the original")

shutil.rmtree(home)
check.finish()
