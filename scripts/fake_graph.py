"""In-memory Microsoft Graph calendar fixture for a single user. Supports daily
and weekly UTC recurrences with modified or deleted occurrences, and
sendMail with a MIME message (kept; GET /_sent lists them).

usage: python3 -I scripts/fake_graph.py PORT   (prints "ready" when up)
GET /_log: what was asked of it; POST /_reset: empty again.
"""
import base64, json, re, sys, uuid
from datetime import datetime, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

EXT = "String {00020329-0000-0000-C000-000000000046} Name thurn-ical"
state = {}
log = []


def reset():
    state.clear()
    state["calendars"] = {}
    state["events"] = {}
    state["sent"] = []
    state["refuse_send"] = False
    log.clear()


reset()


def ts(s):
    return datetime.strptime(s.split(".")[0].rstrip("Z"), "%Y-%m-%dT%H:%M:%S")


def fmt(d):
    return d.strftime("%Y-%m-%dT%H:%M:%S.0000000")


def instances(ev):
    """(original start, instance) for a series in UTC."""
    rec = ev.get("recurrence")
    if not rec:
        return []
    p, r = rec["pattern"], rec["range"]
    step = timedelta(days=p.get("interval", 1) * (7 if p["type"] == "weekly" else 1))
    n = r.get("numberOfOccurrences", 10)
    start, end = ts(ev["start"]["dateTime"]), ts(ev["end"]["dateTime"])
    out = []
    for i in range(n):
        o = start + step * i
        key = f"{ev['id']}_{o.strftime('%Y%m%d')}"
        if key in ev.get("_deleted", []):
            continue
        ex = ev.get("_exceptions", {}).get(key)
        inst = {"id": key, "occurrenceId": f"OID.{ev['id']}.{o.date()}", "type": "exception" if ex else "occurrence", "seriesMasterId": ev["id"], "originalStart": o.strftime("%Y-%m-%dT%H:%M:%SZ"),
                "subject": ev["subject"], "start": {"dateTime": fmt(o), "timeZone": "UTC"}, "end": {"dateTime": fmt(o + (end - start)), "timeZone": "UTC"},
                "isAllDay": False, "location": ev.get("location", {}), "body": ev.get("body", {}), "attendees": ev.get("attendees", []), "organizer": ev.get("organizer", {}),
                "isOrganizer": ev.get("isOrganizer", True)}
        if ex:
            inst.update(ex)
        inst["changeKey"] = ev.get("_versions", {}).get(key, "1")
        out.append((o, public(inst)))
    return out


def new_event(cal, body):
    eid = "ev-" + uuid.uuid4().hex[:8]
    ev = {"id": eid, "iCalUId": "ical-" + eid, "changeKey": "1", "_cal": cal, "type": "seriesMaster" if body.get("recurrence") else "singleInstance",
          "isOrganizer": True, "attendees": [], "organizer": {"emailAddress": {"name": "Me", "address": "me@o365.example"}}}
    ev.update(body)
    state["events"][eid] = ev
    return ev


def public(ev):
    e = {k: v for k, v in ev.items() if not k.startswith("_")}
    if not ev.get("_untagged"):
        e["@odata.etag"] = f'W/"{ev["id"]}-{ev["changeKey"]}"'
    return e


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, obj=None):
        body = json.dumps(obj).encode() if obj is not None else b""
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return json.loads(self.rfile.read(n) or b"{}") if n else {}

    def route(self, method):
        u = urlparse(self.path)
        path, q = u.path, parse_qs(u.query)
        if path == "/_log":
            return self.send(200, log)
        if path == "/_reset":
            reset()
            return self.send(200, {})
        if path == "/_sent":
            return self.send(200, state["sent"])
        if path == "/_fault":
            state.update(self.body())
            return self.send(200, {})
        if path == "/_refuse_send":
            state["refuse_send"] = True
            return self.send(200, {})
        if path == "/_untagged":
            state["events"][self.body()["id"]]["_untagged"] = True
            return self.send(200, {})
        if path == "/_seed":
            data = self.body()
            for c in data.get("calendars", []):
                state["calendars"][c["id"]] = c
            for e in data.get("events", []):
                state["events"][e["id"]] = e
            return self.send(200, {})
        if self.headers.get("Authorization") != "Bearer test-token":
            return self.send(401, {"error": {"message": "no token"}})
        if path == "/v1.0/me/sendMail" and method == "POST":
            # Graph accepts MIME submissions as base64 text.
            n = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(n)
            log.append(["sendMail", self.headers.get("Content-Type", ""), len(raw)])
            if state["refuse_send"]:
                return self.send(403, {"error": {"code": "ErrorAccessDenied", "message": "Access is denied."}})
            if not self.headers.get("Content-Type", "").startswith("text/plain"):
                return self.send(415, {"error": {"message": "MIME goes as text/plain base64"}})
            try:
                mime = base64.b64decode(raw, validate=True).decode("utf-8", "replace")
            except Exception:
                return self.send(400, {"error": {"code": "ErrorMimeContentInvalidBase64String", "message": "Invalid base64 string for MIME content."}})
            state["sent"].append(mime)
            fault = state.pop("send_fault", None)
            if fault == "disconnect":
                self.close_connection = True
                return
            if fault == "503":
                return self.send(503)
            return self.send(202)
        if path == "/v1.0/me/contactFolders" and method == "GET":
            return self.send(200, {"value": [{"id": "f1", "displayName": "Work"}]})
        m = re.fullmatch(r"/v1\.0/me/calendars", path)
        if m and method == "GET":
            return self.send(200, {"value": list(state["calendars"].values())})
        if m and method == "POST":
            b = self.body()
            cid = "cal-" + uuid.uuid4().hex[:6]
            state["calendars"][cid] = {"id": cid, "name": b["name"], "canEdit": True, "hexColor": ""}
            log.append(["POST calendar", b["name"]])
            return self.send(201, state["calendars"][cid])
        m = re.fullmatch(r"/v1\.0/me/calendars/([^/]+)/events", path)
        if m and method == "GET":
            evs = [public(e) for e in state["events"].values() if e["_cal"] == m.group(1)]
            return self.send(200, {"value": evs})
        if m and method == "POST":
            b = self.body()
            if state["calendars"][m.group(1)].get("canEdit") is False:
                return self.send(403, {"error": {"message": "read only"}})
            if b.get("transactionId"):
                previous = next((e for e in state["events"].values() if e.get("transactionId") == b["transactionId"]), None)
                if previous:
                    return self.send(200, public(previous))
            ev = new_event(m.group(1), b)
            log.append(["POST event", b])
            return self.send(201, public(ev))
        m = re.fullmatch(r"/v1\.0/me/calendars/([^/]+)/calendarView", path)
        if m:
            lo, hi = ts(q["startDateTime"][0]), ts(q["endDateTime"][0])
            out = []
            for e in state["events"].values():
                if e["_cal"] != m.group(1):
                    continue
                if e.get("recurrence"):
                    out += [i for o, i in instances(e) if lo <= o <= hi]
                else:
                    out.append(dict(public(e), type="singleInstance"))
            return self.send(200, {"value": out})
        m = re.fullmatch(r"/v1\.0/me/events/([^/]+)/instances", path)
        if m:
            ev = state["events"][m.group(1)]
            lo, hi = ts(q["startDateTime"][0]), ts(q["endDateTime"][0])
            return self.send(200, {"value": [i for o, i in instances(ev) if lo <= o <= hi]})
        if path == "/v1.0/me/calendar/getSchedule" and method == "POST":
            b = self.body()
            lo, hi = ts(b["startTime"]["dateTime"]), ts(b["endTime"]["dateTime"])
            out = []
            for who in b["schedules"]:
                items = []
                for e in state["events"].values():
                    people = [a["emailAddress"]["address"].lower() for a in e.get("attendees", [])] + [e.get("organizer", {}).get("emailAddress", {}).get("address", "").lower()]
                    if who.lower() not in people:
                        continue
                    for s0, s1 in ([(o, o + (ts(e["end"]["dateTime"]) - ts(e["start"]["dateTime"]))) for o, _ in instances(e)] if e.get("recurrence") else [(ts(e["start"]["dateTime"]), ts(e["end"]["dateTime"]))]):
                        if s0 < hi and s1 > lo:
                            items.append({"status": e.get("showAs", "busy"), "start": {"dateTime": fmt(s0), "timeZone": "UTC"}, "end": {"dateTime": fmt(s1), "timeZone": "UTC"}})
                out.append({"scheduleId": who, "scheduleItems": items})
            log.append(["getSchedule", b["schedules"]])
            return self.send(200, {"value": out})
        m = re.fullmatch(r"/v1\.0/me/events/([^/]+)/(accept|tentativelyAccept|decline|cancel|forward)", path)
        if m and method == "POST":
            log.append([m.group(2), m.group(1), self.body()])
            if m.group(2) == "cancel":
                state["events"].pop(m.group(1), None)
            return self.send(202)
        m = re.fullmatch(r"/v1\.0/me/events/([^/]+)", path)
        if m:
            eid = m.group(1)
            master = eid.split("_")[0] if "_" in eid else None
            if method == "GET" and eid in state["events"]:
                ev = state["events"][eid]
                data = public(ev)
                if "exceptionOccurrences" in q.get("$expand", []):
                    data = dict(data, exceptionOccurrences=[x for _, x in instances(ev) if x["type"] == "exception"],
                                cancelledOccurrences=[f"OID.{eid}.{datetime.strptime(k.rsplit('_', 1)[1], '%Y%m%d').date()}" for k in ev.get("_deleted", [])])
                return self.send(200, data)
            ev = state["events"].get(master or eid)
            if not ev:
                return self.send(404)
            if method in ("PATCH", "DELETE"):
                versions = ev.setdefault("_versions", {}) if master else ev
                field = eid if master else "changeKey"
                if state.get("race") == eid:
                    del state["race"]
                    versions[field] = str(int(versions.get(field, "1")) + 1)
                    target = ev.setdefault("_exceptions", {}).setdefault(eid, {}) if master else ev
                    target["location"] = {"displayName": "Other client"}
                current = next((x for _, x in instances(ev) if x["id"] == eid), None) if master else public(ev)
                if not current:
                    return self.send(404)
                tag = self.headers.get("If-Match")
                if tag is not None and tag != current.get("@odata.etag"):
                    log.append(["conflict", method, eid, tag])
                    return self.send(412)
                versions[field] = str(int(versions.get(field, "1")) + 1)
            if method == "PATCH":
                b = self.body()
                log.append(["PATCH", eid, b])
                if master:  # Editing an occurrence creates a series exception.
                    state["events"][master].setdefault("_exceptions", {})[eid] = {k: v for k, v in b.items() if k in ("subject", "start", "end", "location")}
                    return self.send(200, {})
                ev = state["events"][eid]
                ev.update(b)
                if "recurrence" in b:
                    ev["type"] = "seriesMaster" if b["recurrence"] else "singleInstance"
                return self.send(200, public(ev))
            if method == "DELETE":
                log.append(["DELETE", eid])
                if master:
                    state["events"][master].setdefault("_deleted", []).append(eid)
                else:
                    state["events"].pop(eid, None)
                return self.send(204)
        self.send(404, {"error": {"message": f"no {method} {path}"}})

    def do_GET(self):
        self.route("GET")

    def do_POST(self):
        self.route("POST")

    def do_PATCH(self):
        self.route("PATCH")

    def do_DELETE(self):
        self.route("DELETE")


srv = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H)
print("ready", flush=True)
srv.serve_forever()
