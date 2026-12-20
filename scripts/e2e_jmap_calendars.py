"""Exercise JMAP calendars through account setup and the real calendar CLI."""
import json
import sqlite3
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from threading import Event

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from e2e_lib import QuietHandler, serve, profile_env
from test_paths import CLI

CORE = "urn:ietf:params:jmap:core"
CAL = "urn:ietf:params:jmap:calendars"
TASKS = "urn:ietf:params:jmap:tasks"
MAIL = "urn:ietf:params:jmap:mail"
PRINCIPALS = "urn:ietf:params:jmap:principals"


class Server(QuietHandler):
    def do_GET(self):
        base = f"http://127.0.0.1:{self.server.server_port}"
        core = dict(maxSizeUpload=100000, maxConcurrentUpload=1, maxSizeRequest=100000,
                    maxConcurrentRequests=1, maxCallsInRequest=8, maxObjectsInGet=1,
                    maxObjectsInSet=1, collationAlgorithms=[])
        caps = {CORE: core, MAIL: {}}
        primary = {MAIL: "mail"}
        if self.server.supported:
            caps[CAL] = {}
            primary[CAL] = "schedule"
            caps[PRINCIPALS] = {}
            primary[PRINCIPALS] = "directory"
        accounts = {key: dict(name=key, isPersonal=True, isReadOnly=self.server.readonly, accountCapabilities={cap: {}})
                    for cap, key in primary.items()}
        if self.server.supported:
            accounts["directory"]["accountCapabilities"][PRINCIPALS]["currentUserPrincipalId"] = "me"
            accounts["schedule"]["accountCapabilities"][PRINCIPALS + ":owner"] = dict(accountIdForPrincipal="directory", principalId="me")
            if self.server.forbid_create:
                accounts["schedule"]["accountCapabilities"][CAL]["mayCreateCalendar"] = False
        if hasattr(self.server, "todo"):
            caps[TASKS] = {}
            primary[TASKS] = "todo"
            accounts["todo"] = dict(name="tasks", isPersonal=True, isReadOnly=False,
                                    accountCapabilities={TASKS: {"mayCreateTaskList": True}} if self.server.dual else {})
        if self.server.shared:
            accounts["team"] = dict(name="Team", isPersonal=False, isReadOnly=False, accountCapabilities={CAL: {}})
        self.reply(dict(capabilities=caps, accounts=accounts, primaryAccounts=primary, username="test",
                        apiUrl=base+"/api", downloadUrl=base+"/d", uploadUrl=base+"/u",
                        eventSourceUrl=base+"/events", state="session"))

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        calls = request["methodCalls"]
        if len(calls) > 1:
            assert [c[0] for c in calls] == ["Calendar/get", "CalendarEvent/get"]
            assert calls[1][1]["ids"] == [] and calls[0][2] != calls[1][2]
            self.server.pairs += 1
        responses = [self.call(request, *call) for call in calls]
        if getattr(self.server, "hold", None) == calls[0][0]:
            self.server.hold = None
            self.server.ready.set()
            assert self.server.resume.wait(12)
        self.reply(dict(methodResponses=responses, sessionState="session"))

    def call(self, request, method, args, tag):
        if args["accountId"] == "todo":
            self.server.calls.append(method)
            assert TASKS in request["using"] and self.server.dual
            result = dict(accountId="todo", state=str(self.server.task_version))
            todos = [self.server.todo, *self.server.children]
            ids = [t["id"] for t in todos]
            if method == "TaskList/get":
                result["list"] = [dict(id="one", name="Inbox", isDefault=True,
                                       myRights=dict(mayReadItems=True, mayWrite=True)),
                                  dict(id="two", name="Deferred", myRights=dict(mayReadItems=True, mayWrite=True))]
            elif method == "Task/get":
                result["list"] = [t for t in todos if t["id"] in args["ids"]]
            elif method == "Task/query":
                pos = args["position"]
                result.update(queryState="q", ids=ids[pos:pos + args["limit"]], position=pos)
            elif method == "Task/changes":
                result.update(oldState=args["sinceState"], newState=result["state"], hasMoreChanges=False,
                              created=[], updated=ids, destroyed=[])
            elif method == "Task/set":
                assert args["ifInState"] == result["state"]
                update = args["update"]["a"]
                assert update in ({"progress": "completed"}, {"taskListIds": {"two": True}},
                                  {"taskListIds": {"one": True}}, {"title": "Local title"})
                self.server.todo.update(update)
                self.server.task_version += 1
                result.update(updated={"a": None}, newState=str(self.server.task_version))
            else:
                raise AssertionError(method)
            return [method, result, tag]
        if args["accountId"] == "directory":
            assert PRINCIPALS in request["using"]
            if self.server.no_directory:
                return ["error", {"type": "unknownMethod"}, tag]
            if method == "Principal/get":
                remote = dict(name="Team", isPersonal=False, isReadOnly=False, accountCapabilities={CAL:{}})
                result = dict(accountId="directory", list=[dict(id=i, name="Alex", email="alex@example.org",
                    accounts={"team":remote}, type="individual") for i in args["ids"]])
            else:
                assert method == "Principal/query"
                result = dict(accountId="directory", ids=["person"])
            return [method, result, tag]
        if args["accountId"] == "team":
            assert (self.server.shared or self.server.outside) and CAL in request["using"]
            result = dict(accountId="team", state="same")
            if method == "Calendar/get":
                result["list"] = [dict(id="Work", name="Team calendar", isSubscribed=self.server.subscribed, isDefault=True,
                                       isVisible=self.server.visible, myRights={"mayReadItems": True, "mayWriteOwn": True, "mayDelete": True}),
                                  dict(id="Other", name="Optional", isSubscribed=False, myRights={"mayReadItems": True})]
                if "ids" in args:
                    result["list"] = [c for c in result["list"] if c["id"] in args["ids"]]
            elif method == "Calendar/set":
                assert args["ifInState"] == "same" and args["accountId"] == "team"
                join = args["update"]["Work"]["isSubscribed"]
                assert args["update"] == {"Work":{"isSubscribed":join}}
                if not self.server.ignore_subscription:
                    self.server.shared = self.server.subscribed = join
                result.update(updated={"Work":None})
            elif method == "CalendarEvent/get":
                assert self.server.subscribed
                result["list"] = [dict(id="series", uid="team", title="Shared event", calendarIds={"Work": True},
                                       start="2026-10-20T09:00:00", duration="PT30M")] if args["ids"] else []
            elif method == "CalendarEvent/query":
                result.update(queryState="same", ids=[] if args.get("position") else ["series"], position=args.get("position", 0))
            else:
                raise AssertionError(method)
            return [method, result, tag]
        assert CAL in request["using"] and args["accountId"] == "schedule"
        s = self.server
        s.calls.append(method)
        result = dict(accountId="schedule", state=str(s.version))
        if method == "Calendar/get":
            if getattr(s, "fail_refresh", False):
                s.fail_refresh = False
                return ["error", {"type": "serverFail"}, tag]
            result.update(state=s.books, list=[
                dict(id=x, name=s.names[x], isDefault=x == getattr(s, "default_id", "Work"), isSubscribed=x != "Home" or not s.hide_home,
                     myRights=s.rights.get(x, {"mayReadItems": True, "mayShare": True, "mayDelete": True, "mayWriteAll": x != "Home" or not s.home_readonly}),
                     shareWith=s.shares) for x in args.get("ids", s.names)])
        elif method == "ParticipantIdentity/get":
            result["list"] = [dict(id="p", calendarAddress="mailto:test@example.org")]
        elif method == "Calendar/set":
            assert args["ifInState"] == s.books
            if "create" in args:
                s.names["extra"] = args["create"]["calendar"]["name"]
                s.fail_refresh = True
                result["created"] = {"calendar": {"id": "extra"}}
            elif "onSuccessSetIsDefault" in args:
                if not s.ignore_default:
                    s.default_id = args["onSuccessSetIsDefault"]
                    result["updated"] = {s.default_id: {"isDefault": True}}
            elif "update" in args:
                s.names["extra"] = args["update"]["extra"]["name"]
                result["updated"] = {"extra": None}
            else:
                assert args["destroy"] == ["extra"]
                if not args["onDestroyRemoveEvents"]:
                    result["notDestroyed"] = {"extra": {"type": "calendarHasEvent"}}
                    return [method, result, tag]
                del s.names["extra"]
                result["destroyed"] = ["extra"]
            s.books += "*"
        elif method == "CalendarEvent/set":
            assert not s.readonly and args["sendSchedulingMessages"] is False
            if "ifInState" in args:
                assert args["ifInState"] == str(s.version)
            if "create" in args:
                (key, item), = args["create"].items()
                event_id = "new" if key == "event" else key
                assert item["version"] == "2.0" and "iCalendar" not in item
                s.events[event_id] = dict(item, id=event_id)
                result["created"] = {key: {"id": event_id}}
            elif "update" in args:
                (key, patch), = args["update"].items()
                item = s.events[key]
                for path, value in patch.items():
                    *parents, leaf = [p.replace("~1", "/").replace("~0", "~") for p in path.split("/")]
                    obj = item
                    for part in parents:
                        obj = obj[part]
                    if value is None:
                        obj.pop(leaf, None)
                    else:
                        obj[leaf] = value
                result["updated"] = {key: None}
            else:
                key, = args["destroy"]
                del s.events[key]
                result["destroyed"] = [key]
            s.version += 1
            result["newState"] = str(s.version)
        elif method == "CalendarEvent/query":
            keys = [key for key, event in s.events.items() if not args.get("filter") or event["uid"] == args["filter"]["uid"]]
            pos = (keys.index(args["anchor"]) + args["anchorOffset"]
                   if "anchor" in args else args.get("position", 0))
            ids = keys[pos:pos+args["limit"]]
            result.update(ids=ids, position=pos if "anchor" in args else 0, queryState=str(s.version))
        elif method == "CalendarEvent/get":
            s.fetched.extend(args["ids"])
            result["list"] = [s.events[x] for x in args["ids"] if x in s.events and not s.incomplete]
        elif method == "CalendarEvent/changes" and s.version == 2:
            result.update(oldState="1", newState="2", created=[], updated=["series"],
                          destroyed=["day"], hasMoreChanges=False)
        elif method == "CalendarEvent/changes":
            method, result = "error", {"type": "cannotCalculateChanges"}
        else:
            raise AssertionError(method)
        return [method, result, tag]


with tempfile.TemporaryDirectory() as home, serve(Server) as server:
    def run(*args, success=True, profile=home):
        r = subprocess.run([CLI, *args], env=profile_env(profile),
                           stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
        out = r.stdout + r.stderr
        assert (r.returncode == 0) == success, out
        return out

    server.shared = server.outside = server.ignore_subscription = False
    server.visible = True
    server.rights = {}
    server.forbid_create = False
    server.no_directory = False
    server.shares = {"person": {"mayReadItems": True}}
    server.names = {"Work":"Work", "Home":"Home"}
    server.books = "books"
    server.home_readonly = False
    server.hide_home = False
    server.readonly = True
    server.version = 1
    server.supported = True
    server.pairs = 0
    server.calls = []
    server.fetched = []
    server.incomplete = False
    server.events = {
        "series": {"@type": "Event", "id": "series", "uid": "uid-series", "calendarIds": {"Work": True},
                   "title": "Weekly check-in", "start": "2026-10-20T09:00:00", "timeZone": "Europe/Paris",
                   "duration": "PT30M", "example.org:custom": "preserved", "recurrenceRules": [{"frequency": "weekly", "count": 4}],
                   "recurrenceOverrides": {"2026-11-03T09:00:00": {"start": "2026-11-03T11:00:00"},
                                           "2026-11-10T09:00:00": {"excluded": True}}},
        "day": {"@type": "Event", "id": "day", "uid": "uid-day", "calendarIds": {"Home": True},
                "title": "Holiday", "start": "2026-10-21T00:00:00", "showWithoutTime": True, "duration": "P1D"},
    }
    run("account", "add", "test@example.org", "--name", "local", "--incoming", "jmap",
        "--jmap-url", f"http://127.0.0.1:{server.server_port}", "--jmap-calendars",
        "--auth", "token", "--password-cmd", "printf fixture", "--no-test")
    assert "2 events in 2 calendars" in run("calendar", "sync")
    assert server.pairs == 1
    assert "read only" in run("calendar", "list")

    # Hold one response until another process has committed to the same
    # profile. Exercise equivalent snapshots, a newer winner, and a stale
    # empty listing that must never prune the newly readable calendars.
    for race in ("same", "newer", "empty"):
        server.books += "*"
        server.ready, server.resume = Event(), Event()
        server.hold = "Calendar/get" if race == "empty" else "CalendarEvent/query"
        if race == "empty":
            server.names = {}
        pairs = server.pairs
        with ThreadPoolExecutor(1) as worker:
            first = worker.submit(run, "calendar", "sync")
            try:
                assert server.ready.wait(10), race
                if race != "same":
                    server.books += "*"
                    server.names = {"Work":race, "Home":"Home"}
                run("calendar", "sync")
            finally:
                server.resume.set()
            assert "0 changes" in first.result()
        assert server.pairs - pairs == (2 if race == "same" else 3)
        assert server.names["Work"] + " [" in run("calendar", "list")
    server.names["Work"] = "Work"
    server.books = "books"
    run("calendar", "sync")
    print("PASS overlapping JMAP calendar sync across processes")
    # IDs and sync states are scoped to each JMAP account. Discover a new
    # owner even when the primary account is unchanged, then revoke access.
    server.shared = True
    server.subscribed = False
    assert "2 events in 2 calendars" in run("calendar", "sync", "local")
    with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
        team = "SELECT id, details, visible FROM calendars WHERE url='jmap-account:team:Work'"
        team_id, details, _ = db.execute(team).fetchone()
        assert json.loads(details)["subscribed"] is False and json.loads(details)["owned"] is None
        db.execute("UPDATE calendars SET visible=0 WHERE id=?", (team_id,))
    server.subscribed = True
    choices = run("calendar", "browse", "local")
    assert "Optional [Team] available" in choices and "Team calendar [Team] subscribed" in choices, choices
    assert "3 events in 3 calendars" in run("calendar", "sync", "local")
    assert "Shared event" in run("calendar", "show", "team", "--calendar", "Team calendar")
    assert "Weekly check-in" in run("calendar", "show", "uid-series", "--calendar", "Work")
    assert "Optional" not in run("calendar", "list")
    run("calendar", "delete-calendar", "Team calendar", success=False)
    server.subscribed = False
    assert "2 events in 2 calendars" in run("calendar", "sync")
    with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
        cid, details, visible = db.execute(team).fetchone()
        assert cid == team_id and not visible and not json.loads(details)["subscribed"]
        assert not db.execute("SELECT 1 FROM events WHERE calendar=?", (cid,)).fetchone()
    server.subscribed = True
    for active in [True, False, True, False]:
        server.shared = active
        expected = "3 events in 3 calendars" if active else "2 events in 2 calendars"
        assert expected in run("calendar", "sync")
    # A legacy primary URL must migrate in place, carrying its per-device preferences.
    with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
        cid, details = db.execute("SELECT id, details FROM calendars WHERE url='jmap-account:schedule:Work'").fetchone()
        meta = json.loads(details)
        assert meta["principal"] == meta["owner"] == "me" and meta["primary"] and meta["default_calendar"]
        assert meta["rights"]["create_calendar"] is False  # read-only account
        db.execute("UPDATE calendars SET url=replace(url,'jmap-account:schedule:', 'jmap-calendar:'),visible=0")
        db.execute("UPDATE account_state SET key='jmap.calendar.snapshot' WHERE key='jmap.calendar.snapshot:schedule'")
    run("calendar", "sync")
    with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
        assert db.execute("SELECT id,visible,sync_enabled FROM calendars WHERE url='jmap-account:schedule:Work'").fetchone() == (cid, 0, 1)
    # Simulate a pre-upgrade cache with the right revision but no usable RRULE.
    database = next(Path(home).rglob("thurn.db"))
    state_key = "jmap.calendar.snapshot:schedule"
    legacy = json.dumps(["schedule", "books", "1", True])
    original = "SELECT id, calendar, etag, jmap_json FROM events WHERE url='series'"
    with sqlite3.connect(database) as db:
        before = db.execute(original).fetchone()
        db.execute("UPDATE events SET data='old projection' WHERE url='series'")
        db.execute("UPDATE account_state SET value=? WHERE key=?", (legacy, state_key))
    server.calls.clear()
    server.fetched.clear()
    run("calendar", "sync")
    assert server.calls == ["Calendar/get", "CalendarEvent/get"] and not server.fetched
    with sqlite3.connect(database) as db:
        assert db.execute(original).fetchone() == before
        projected = db.execute("SELECT data FROM events WHERE url='series'").fetchone()[0]
        assert projected.count("RRULE:") == 1 and "RECURRENCE-ID" in projected, projected
        assert db.execute("SELECT value FROM account_state WHERE key=?", (state_key,)).fetchone()[0] != legacy
    assert "0 changes" in run("calendar", "sync")
    agenda = run("calendar", "agenda", "2026-10-19", "25", "--tz", "UTC")
    assert all(x in agenda for x in ["Holiday", "07:00", "08:00", "10:00"]), agenda
    assert agenda.count("Weekly check-in") == 3, agenda
    with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
        raw = db.execute("select jmap_json from events where url='series'").fetchone()[0]
        assert json.loads(raw) == server.events["series"]
    assert "VALUE=DATE" in run("calendar", "show", "uid-day")
    # A missing original needs just that event. A failed fetch must leave both
    # the other cached projections and the old checkpoint intact for retry.
    with sqlite3.connect(database) as db:
        db.execute("UPDATE account_state SET value=? WHERE key=?", (legacy, state_key))
        db.execute("UPDATE events SET data='old projection' WHERE url='series'")
        db.execute("UPDATE events SET jmap_json=NULL WHERE url='day'")
    server.incomplete = True
    assert "Incomplete CalendarEvent/get" in run("calendar", "sync", success=False)
    with sqlite3.connect(database) as db:
        assert db.execute("SELECT data FROM events WHERE url='series'").fetchone()[0] == "old projection"
        assert db.execute("SELECT value FROM account_state WHERE key=?", (state_key,)).fetchone()[0] == legacy
    server.incomplete = False
    run("calendar", "sync")
    assert server.fetched == ["day", "day"], server.fetched
    assert "CalendarEvent/query" not in server.calls and not any(c.endswith("/set") for c in server.calls)
    assert "0 changes" in run("calendar", "sync")
    # A full listing must replace old projections even when event etags match.
    with sqlite3.connect(database) as db:
        db.execute("UPDATE account_state SET value=? WHERE key=?", (json.dumps(["schedule", "old", "1"]), state_key))
        db.execute("UPDATE events SET data='old projection' WHERE url='series'")
    run("calendar", "sync")
    assert "CalendarEvent/query" in server.calls
    exported = run("calendar", "export", "Work")
    assert exported.count("RRULE:") == 1 and "RECURRENCE-ID" in exported
    ics = Path(home) / "roundtrip.ics"
    ics.write_text(exported)
    server.calls.clear()
    for args in [
        ("add", "New event", "2026-10-21", "--calendar", "Home"),
        ("edit", "Weekly check-in", "--title", "Edited"),
        ("edit", "Weekly check-in", "--following", "2026-10-27", "--title", "Edited"),
        ("move", "Weekly check-in", "--to", "Home"),
        ("delete", "Weekly check-in"),
        ("delete", "Weekly check-in", "--on", "2026-10-27"),
        ("import", str(ics), "--calendar", "Work"),
        ("new-calendar", "local", "Another"),
        ("delete-calendar", "Work"),
        ("cancel", "Weekly check-in"),
    ]:
        message = run("calendar", *args, success=False).lower()
        assert "read only" in message or "read-only" in message, (args, message)
    assert not any(call.endswith("/set") for call in server.calls), server.calls
    assert "0 changes" in run("calendar", "sync")
    # During an upgrade, the delta takes precedence over outdated cached copies.
    with sqlite3.connect(database) as db:
        db.execute("UPDATE account_state SET value=? WHERE key=?", (legacy, state_key))
        db.execute("UPDATE events SET jmap_json=NULL")
    server.calls.clear()
    server.fetched.clear()
    server.version = 2
    del server.events["day"]
    server.events["series"].update(title="Team meeting", calendarIds={"Home": True})
    server.incomplete = True
    assert "Incomplete CalendarEvent/get" in run("calendar", "sync", success=False)
    assert "Weekly check-in" in run("calendar", "show", "uid-series", "--calendar", "Work")
    assert "Holiday" in run("calendar", "show", "uid-day")
    server.incomplete = False
    assert "1 events in 2 calendars" in run("calendar", "sync")
    assert "CalendarEvent/changes" in server.calls and "CalendarEvent/query" not in server.calls
    assert server.fetched == ["series", "series"], server.fetched
    assert "Team meeting" in run("calendar", "show", "uid-series", "--calendar", "Home")
    run("calendar", "show", "uid-series", "--calendar", "Work", success=False)
    server.supported = False
    assert CAL in run("calendar", "sync", success=False)
    assert CAL in run("account", "add", "other@example.org", "--name", "unsupported", "--incoming", "jmap",
                      "--jmap-url", f"http://127.0.0.1:{server.server_port}", "--jmap-calendars",
                      "--password-cmd", "printf fixture", success=False)
    assert "unsupported" not in (Path(home) / "config.toml").read_text()
    assert "Team meeting" in run("calendar", "show", "uid-series")
    run("calendar", "new-calendar", "local", "Example", success=False)
    server.supported = True
    server.version = 3
    server.events.clear()
    assert "0 events in 2 calendars" in run("calendar", "sync")
    server.readonly = False
    server.home_readonly = True
    with sqlite3.connect(next(Path(home).rglob("thurn.db"))) as db:
        db.execute("update account_state set value=? where key=?", (json.dumps(["schedule", "books", "3"]), "jmap.calendar.snapshot:schedule"))
    server.calls.clear()
    run("calendar", "sync")
    assert "CalendarEvent/query" not in server.calls
    assert "read only" in run("calendar", "add", "Forbidden", "2026-10-21", "--calendar", "Home", success=False)
    server.home_readonly = False
    server.books = "new books"
    run("calendar", "sync")
    assert "read only" not in run("calendar", "list")
    with sqlite3.connect(database) as db:
        assert json.loads(db.execute("SELECT details FROM calendars LIMIT 1").fetchone()[0])["rights"]["create_calendar"] is None
    assert "Alex <alex@example.org> · View Only" in run("calendar", "sharing", "local", "Work")
    server.no_directory = True
    assert "person" in run("calendar", "sharing", "local", "Work")
    server.shares = {"me": {"mayReadItems": True}}
    assert "No other grants reported" in run("calendar", "sharing", "local", "Work")
    server.rights["Work"] = {"mayReadItems": True, "mayShare": False}
    assert "Sharing list unavailable" in run("calendar", "sharing", "local", "Work")
    server.shares = None
    assert "Sharing list unavailable" in run("calendar", "sharing", "local", "Work")
    server.rights.clear()
    run("calendar", "add", "Writable series", "2026-10-20 09:00", "--tz", "Europe/Paris",
        "--repeat", "weekly", "--calendar", "Work")
    item = server.events["new"]
    assert item["title"] == "Writable series" and item["calendarIds"] == {"Work": True}
    assert item["timeZone"] == "Europe/Paris" and item["recurrenceRule"]["frequency"] == "weekly"
    item["example.org:custom"] = {"serverOnly": True}
    server.version += 1
    assert "changed on the server" in run("calendar", "edit", "Writable series", "--title", "Stale", success=False)
    run("calendar", "sync")
    run("calendar", "edit", "Writable series", "--title", "Updated series")
    assert item["title"] == "Updated series" and item["example.org:custom"] == {"serverOnly": True}
    server.rights["Work"] = {"mayReadItems": True, "mayUpdatePrivate": True}
    server.books += "*"
    run("calendar", "sync")
    run("calendar", "edit", "Updated series", "--alert", "15")
    assert item["alerts"]
    run("calendar", "edit", "Updated series", "--title", "Not private", success=False)
    assert item["title"] == "Updated series"
    run("calendar", "edit", "Updated series", "--alert", "none")
    server.rights.clear()
    server.books += "*"
    run("calendar", "sync")
    server.calls.clear()
    server.forbid_create = True
    run("calendar", "new-calendar", "local", "Not allowed", success=False)
    server.forbid_create = False
    run("calendar", "delete-calendar", "Work", success=False)
    server.rights["Home"] = {"mayReadItems": True, "mayUpdatePrivate": True}
    run("calendar", "move", "Updated series", "--to", "Home", success=False)
    # Keep the other membership out of local title matching. An edit
    # still needs rights there, but removing just Work must succeed.
    server.hide_home = True
    server.books += "*"
    item["calendarIds"]["Home"] = True
    server.version += 1
    run("calendar", "sync")
    assert "each calendar" in run("calendar", "edit", "Updated series", "--title", "No", success=False)
    assert not any(c.endswith("/set") for c in server.calls)
    run("calendar", "delete", "Updated series")
    assert item["calendarIds"] == {"Home": True}
    server.calls.clear()
    server.hide_home = False
    server.books += "*"
    item["calendarIds"] = {"Work": True}
    server.rights.clear()
    server.rights["Work"] = {"mayReadItems": True, "mayWriteOwn": True}
    item["participants"] = {"p": {"isOwner": True, "calendarAddress": "mailto:other@example.org"}}
    server.version += 1
    run("calendar", "sync")
    run("calendar", "delete", "Updated series", success=False)
    assert "ParticipantIdentity/get" in server.calls and not any(c.endswith("/set") for c in server.calls)
    del item["participants"]
    server.version += 1
    run("calendar", "sync")
    run("calendar", "move", "Updated series", "--to", "Home")
    server.rights.clear()
    assert item["calendarIds"] == {"Home": True}
    run("calendar", "delete", "Updated series", "--on", "2026-10-27")
    assert item["recurrenceOverrides"]["2026-10-27T09:00:00"]["excluded"]
    run("calendar", "edit", "Updated series", "--following", "2026-11-03", "--title", "Successor")
    assert server.events["successor"]["title"] == "Successor"
    run("calendar", "delete", "Successor")
    server.calls.clear()
    assert "schedule" in run("calendar", "homes", "local")
    run("calendar", "new-calendar", "local", "Wrong", "--home", "nonexistent", success=False)
    run("calendar", "new-task-list", "local", "No VTODO", success=False)
    assert "Calendar/set" not in server.calls
    # A background refresh discovers the server-side create after the
    # foreground refresh failed. Removing it must also forget its receipt.
    run("calendar", "new-calendar", "local", "Another", success=False)
    run("calendar", "sync", "local")
    with sqlite3.connect(database) as db:
        pending = "SELECT value FROM account_state WHERE key GLOB 'calendar.created.*'"
        assert db.execute(pending).fetchall() == [("jmap-account:schedule:extra",)]
    run("calendar", "delete-calendar", "Another", "--remove-contents")
    with sqlite3.connect(database) as db:
        assert not db.execute(pending).fetchone()
    server.calls.clear()
    run("calendar", "new-calendar", "local", "Another", success=False)
    assert "extra" in server.names and not server.fail_refresh
    run("calendar", "new-calendar", "local", "Another")
    assert server.calls.count("Calendar/set") == 1
    server.rights["extra"] = {"mayReadItems": True, "mayWriteAll": True, "mayDelete": False}
    server.calls.clear()
    run("calendar", "delete-calendar", "Another", success=False)
    assert "Calendar/set" not in server.calls
    server.rights.clear()
    run("calendar", "rename-calendar", "Another", "Renamed")
    run("calendar", "default-calendar", "Work")
    config = next(Path(home).rglob("config.toml"))
    local_default = config.read_bytes()
    server.ignore_default = True
    run("calendar", "provider-default", "Renamed", success=False)
    server.ignore_default = False
    run("calendar", "provider-default", "Renamed")
    assert server.default_id == "extra" and config.read_bytes() == local_default
    run("calendar", "delete-calendar", "Renamed", "--remove-contents", success=False)
    run("calendar", "provider-default", "Work")
    run("calendar", "delete-calendar", "Renamed", success=False)
    assert server.names["extra"] == "Renamed"
    run("calendar", "delete-calendar", "Renamed", "--remove-contents")
    server.rights["Home"] = {"mayReadItems": True, "mayWriteOwn": True}
    item["participants"] = {"p": {"isOwner": True, "calendarAddress": "mailto:test@example.org"}}
    server.version += 1
    run("calendar", "sync")
    server.calls.clear()
    run("calendar", "delete", "Updated series")
    assert "ParticipantIdentity/get" in server.calls
    assert not server.events

    # The server omits the owner until a directory-backed subscription succeeds.
    server.no_directory = False
    server.subscribed = server.shared = False
    server.outside = True
    email = ["--email", "alex@example.org"]
    assert "Team calendar" not in run("calendar", "browse", "local")
    assert "Team calendar" in run("calendar", "browse", "local", *email)
    assert "Team calendar" not in run("calendar", "browse", "local", "--email", "wrong@example.org")
    run("calendar", "join", "local", "Team calendar", *email)
    assert server.shared and server.subscribed
    run("calendar", "pause", "Team calendar")
    run("calendar", "sync")
    assert "sync paused" in run("calendar", "list")
    run("calendar", "show", "team", success=False)
    run("calendar", "leave", "local", "Team calendar", success=False)
    assert server.subscribed
    server.ignore_subscription = True
    run("calendar", "leave", "local", "Team calendar", "--confirm", success=False)
    server.ignore_subscription = False
    run("calendar", "leave", "local", "Team calendar", "--confirm")
    assert not server.shared and "Team calendar" not in run("calendar", "list")
    server.visible = False
    run("calendar", "join", "local", "Team calendar", *email)
    assert "sync paused" in run("calendar", "list")
    run("calendar", "resume", "Team calendar")
    assert "Shared event" in run("calendar", "show", "team")
    with sqlite3.connect(database) as db:
        _, meta, visible = db.execute(team).fetchone()
        # The local hide set before the owner disappeared is still in effect.
        assert not visible and not json.loads(meta)["server_visible"]
        assert db.execute("SELECT count(*) FROM account_state WHERE key LIKE 'calendar.since.%' AND CAST(value AS INTEGER)>0").fetchone()[0]
    server.visible = True
    run("calendar", "sync")
    with sqlite3.connect(database) as db:
        _, meta, visible = db.execute(team).fetchone()
        assert not visible and json.loads(meta)["server_visible"]
    server.no_directory = True
    run("calendar", "browse", "local", *email, success=False)
    assert "Team calendar" in run("calendar", "browse", "local")
    server.children = []
    server.task_version = 1
    server.todo = {"id": "a", "uid": "task-uid", "taskListIds": {"one": True}, "title": "Check list",
                   "@type": "Task", "progress": "needs-action", "example.org:extra": 42}
    server.dual = False
    cfg = Path(home) / "config.toml"
    cfg.write_text(cfg.read_text().replace("\n[[account]]\n", "\n[[account]]\ntasks_enabled = true\n", 1))
    error = run("calendar", "sync", success=False)
    assert "advertise" in error, error
    server.dual = True
    run("calendar", "sync")
    assert "Check list" in run("calendar", "tasks")
    run("calendar", "task-done", "Check list", "--offline")
    server.children = [{"id": "bad", "uid": "bad", "taskListIds": {"two": True}, "title": "Broken", "due": "invalid"}]
    server.task_version += 1
    assert "Deferred" in run("calendar", "sync", success=False)
    assert not run("calendar", "task-queue") and server.todo["progress"] == "completed"
    server.children = []
    server.task_version += 1
    run("calendar", "sync")
    print("PASS malformed JMAP list leaves healthy list writable and recovers on the next snapshot")
    assert "[x] Check list" in run("calendar", "tasks", "--all")
    assert server.todo["example.org:extra"] == 42
    print("PASS JMAP Tasks dual capabilities, scoped snapshot, conditional patch and changes")
    server.calls.clear()
    cfg.write_text(cfg.read_text().replace("\ntasks_enabled = true\n", "\ntasks_enabled = true\nmail_enabled = false\n")
                   .replace("\n[account.cal]\n", "\n[account.cal]\nenabled = false\n"))
    server.todo["title"] = "Tasks alone"
    server.task_version += 1
    run("calendar", "sync")
    assert "Task/changes" in server.calls and all(m.startswith("Task") for m in server.calls), server.calls
    assert "[x] Tasks alone" in run("calendar", "tasks", "--all")
    print("PASS JMAP task-only sync with mail and event calendars disabled")
    before = run("calendar", "tasks", "--all", "--ids").split()[0]
    run("calendar", "task-move", "Tasks alone", "--to", "Deferred")
    assert before in run("calendar", "tasks", "--all", "--ids", "--calendar", "Deferred")
    op = run("calendar", "task-queue", "--history").split()[0]
    run("calendar", "task-queue", "--undo", op)
    assert before in run("calendar", "tasks", "--all", "--ids", "--calendar", "Inbox")
    run("calendar", "task-edit", "Tasks alone", "--offline", "--title", "Local title")
    server.todo["description"] = "External notes"
    server.task_version += 1
    run("calendar", "sync")
    assert server.todo["description"] == "External notes" and server.todo["title"] == "Local title"
    assert server.todo["example.org:extra"] == 42
    print("PASS JMAP stable moves, reversal and disjoint offline merge")
    server.children = [{"@type": "Task", "id": "b", "uid": "child-uid", "title": "Nested",
                        "taskListIds": {"one": True}, "relatedTo": {"task-uid": {"relation": {"parent": True}}}}]
    server.task_version += 1
    run("calendar", "sync")
    outline = run("calendar", "tasks", "--all")
    assert "  [ ] Nested" in outline, outline
    with tempfile.TemporaryDirectory() as fresh:
        other_cfg = Path(fresh) / "config.toml"
        other_cfg.touch(mode=0o600)
        other_cfg.write_text(cfg.read_text())
        run("calendar", "sync", profile=fresh)
        assert run("calendar", "tasks", "--all", profile=fresh) == outline
    print("PASS JMAP hierarchy beneath completed parent from incremental and fresh sync")
print("PASS: JMAP calendar setup, recurring events, time zones, writes, stale edits, read-only access, changes and recovery")
