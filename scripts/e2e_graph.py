"""Test Microsoft 365 calendars against the in-memory Graph server. Cover read-only
calendars, Windows time zones, recurrence exceptions, and Exchange meeting replies.
Verify that invitations to another identity retain that identity when answered.
Send mail through Graph: when set up for it, and when Microsoft refuses SMTP.

Usage: python3 -I -u scripts/e2e_graph.py. Uses THURN_FIXTURE_CLI or builds
with --features graph-fixture --target-dir target/fixture.
"""
import imaplib, json, os, socket, socketserver, subprocess, sys, threading, time, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import fixture
from fixture import ROOT

THURN = fixture.fixture_cli()

MAILPIT = "http://127.0.0.1:31080/api/v1"
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


s = socket.socket()
s.bind(("127.0.0.1", 0))
port = s.getsockname()[1]
s.close()
fake = subprocess.Popen([sys.executable, "-I", os.path.join(ROOT, "scripts/fake_graph.py"), str(port)], stdout=subprocess.PIPE, text=True)
fake.stdout.readline()
GRAPH = f"http://127.0.0.1:{port}"


def g(path, body=None, method=None):
    req = urllib.request.Request(GRAPH + path, data=json.dumps(body).encode() if body is not None else None, method=method or ("POST" if body is not None else "GET"))
    req.add_header("Content-Type", "application/json")
    with urllib.request.urlopen(req) as r:
        b = r.read()
    return json.loads(b) if b else None


def mailpit(path, method="GET"):
    req = urllib.request.Request(MAILPIT + path, method=method)
    with urllib.request.urlopen(req) as r:
        b = r.read()
    return json.loads(b) if b[:1] in (b"{", b"[") else b.decode()


profile = fixture.fixture_profile()
home = profile.name


class RefusingSmtp(socketserver.StreamRequestHandler):
    """An SMTP server that won't take mail without sign-in, the way
    Microsoft 365 answers when SMTP sending is turned off."""
    def handle(self):
        self.wfile.write(b"220 stub ESMTP\r\n")
        for line in self.rfile:
            verb = line[:4].upper()
            if verb in (b"EHLO", b"HELO"):
                self.wfile.write(b"250-stub\r\n250 8BITMIME\r\n")
            elif verb == b"MAIL":
                self.wfile.write(b"530 5.7.57 Client not authenticated to send mail\r\n")
            elif verb == b"QUIT":
                self.wfile.write(b"221 bye\r\n")
                return
            else:
                self.wfile.write(b"250 ok\r\n")


stub = socketserver.ThreadingTCPServer(("127.0.0.1", 0), RefusingSmtp)
stub_port = stub.server_address[1]
threading.Thread(target=stub.serve_forever, daemon=True).start()


def compose(account, **edits):
    """Write and send a message with the test editor (answers y to Send)."""
    env = fixture.environment(home, port, "test-token", TZ="UTC",
               EDITOR=f"{sys.executable} -I {os.path.join(ROOT, 'scripts/fake_editor.py')}", **{f"FAKE_{k.upper()}": v for k, v in edits.items()})
    env.pop("VISUAL", None)
    p = subprocess.run([THURN, "compose", account], env=env, input="y\n", capture_output=True, text=True, timeout=120)
    return (p.stdout + p.stderr).strip()



def run(*args):
    env = fixture.environment(home, port, "test-token", TZ="UTC")
    p = subprocess.run([THURN, *args], env=env, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=300)
    return p.returncode, (p.stdout + p.stderr).strip()


with open(os.path.join(home, "config.toml"), "w") as f:
    f.write("""[[account]]
name = "o365"
[[account.identity]]
address = "me@o365.example"
name = "Me"
[account.imap]
host = "127.0.0.1"
port = 31143
security = "plain"
user = "other"
[account.smtp]
host = "127.0.0.1"
port = 31025
security = "plain"
save_sent = "server"
[account.auth]
method = "oauth2"
provider = "microsoft"
[account.cal]

[[account]]
name = "gmail"
[[account.identity]]
address = "test@example.com"
name = "Test User"
[account.imap]
host = "127.0.0.1"
port = 31143
security = "plain"
user = "test"
[account.smtp]
host = "127.0.0.1"
port = 31025
security = "plain"
save_sent = "server"
[account.auth]
method = "password"
password = "pass"
[account.sync]
headers = "30d"

[[account]]
name = "o365graph"
[[account.identity]]
address = "me2@o365.example"
[account.imap]
host = "127.0.0.1"
port = 31143
security = "plain"
user = "other"
[account.auth]
method = "oauth2"
provider = "microsoft"
[account.dav]

[[account]]
name = "o365fallback"
[[account.identity]]
address = "me3@o365.example"
[account.imap]
host = "127.0.0.1"
port = 31143
security = "plain"
user = "other"
[account.smtp]
host = "127.0.0.1"
port = SMTP_STUB_PORT
security = "plain"
[account.auth]
method = "oauth2"
provider = "microsoft"
""".replace("SMTP_STUB_PORT", str(stub_port)))
os.chmod(os.path.join(home, "config.toml"), 0o600)

g("/_seed", {
    "calendars": [{"id": "cal-main", "name": "Calendar", "canEdit": True, "hexColor": "#1e66f5"},
                  {"id": "cal-team", "name": "Team (shared)", "canEdit": False, "hexColor": ""},
                  {"id": "cal-archive", "name": "Archive", "canEdit": True, "hexColor": ""}],
    "events": [
        {"id": "ev-dentist", "_cal": "cal-main", "iCalUId": "uid-dentist", "type": "singleInstance", "subject": "Dentist", "changeKey": "1",
         "start": {"dateTime": "2026-12-11T08:30:00.0000000", "timeZone": "Pacific Standard Time"}, "end": {"dateTime": "2026-12-11T09:15:00.0000000", "timeZone": "Pacific Standard Time"},
         "isAllDay": False, "location": {"displayName": "Main St"}, "body": {"contentType": "html", "content": "<p>Bring <b>forms</b></p>"}, "isOrganizer": True, "attendees": []},
        {"id": "ev-standup", "_cal": "cal-main", "iCalUId": "uid-standup", "type": "seriesMaster", "subject": "Stand-up", "changeKey": "1",
         "start": {"dateTime": "2026-12-07T17:00:00.0000000", "timeZone": "UTC"}, "end": {"dateTime": "2026-12-07T17:15:00.0000000", "timeZone": "UTC"}, "isAllDay": False,
         "recurrence": {"pattern": {"type": "weekly", "interval": 1, "daysOfWeek": ["monday"]}, "range": {"type": "numbered", "startDate": "2026-12-07", "numberOfOccurrences": 4}},
         "_exceptions": {"ev-standup_20261214": {"start": {"dateTime": "2026-12-14T18:00:00.0000000", "timeZone": "UTC"}, "end": {"dateTime": "2026-12-14T18:15:00.0000000", "timeZone": "UTC"}, "subject": "Stand-up (late)"}},
         "_deleted": ["ev-standup_20261221"], "isOrganizer": True, "attendees": []},
        {"id": "ev-budget", "_cal": "cal-main", "iCalUId": "uid-budget", "type": "singleInstance", "subject": "Budget review", "changeKey": "1",
         "start": {"dateTime": "2026-12-16T09:30:00.0000000", "timeZone": "Eastern Standard Time"}, "end": {"dateTime": "2026-12-16T10:30:00.0000000", "timeZone": "Eastern Standard Time"},
         "isAllDay": False, "isOrganizer": False, "organizer": {"emailAddress": {"name": "Dana Lee", "address": "dana@corp.example"}},
         "attendees": [{"emailAddress": {"name": "Me", "address": "me@o365.example"}, "status": {"response": "none"}}]},
        {"id": "ev-party", "_cal": "cal-team", "iCalUId": "uid-party", "type": "singleInstance", "subject": "Holiday party", "changeKey": "1",
         "start": {"dateTime": "2026-12-18T00:00:00.0000000", "timeZone": "UTC"}, "end": {"dateTime": "2026-12-19T00:00:00.0000000", "timeZone": "UTC"}, "isAllDay": True, "attendees": []},
    ],
})
mailpit("/messages", "DELETE")

print("== reading")
code, out = run("calendar", "sync")
check(code == 0 and "4 events in 3 calendars" in out, f"sync → {out!r}")
code, out = run("calendar", "list")
check("Calendar [o365]" in out and "Team (shared) [o365] (read only)" in out, f"calendars, the shared one read only → {out!r}")
code, out = run("calendar", "agenda", "2026-12-07", "28")
lines = out.splitlines()
expect = [
    "Mon 2026-12-07 17:00–17:15  Stand-up (repeats) [Calendar]",
    "Fri 2026-12-11 16:30–17:15  Dentist @ Main St [Calendar]",
    "Mon 2026-12-14 18:00–18:15  Stand-up (late) (repeats) [Calendar]",
    "Wed 2026-12-16 14:30–15:30  Budget review [Calendar]",
    "Fri 2026-12-18 all day  Holiday party [Team (shared)]",
    "Mon 2026-12-28 17:00–17:15  Stand-up (repeats) [Calendar]",
]
check(lines == expect, "agenda (Windows zones, a moved time, a removed time):\n      " + "\n      ".join(lines))

print("== writing")
log_before = g("/_log")
code, out = run("calendar", "move", "Stand-up", "--to", "Archive")
check(code != 0 and "exceptions" in out, f"move preserves series with exceptions → {out!r}")
check(g("/_log") == log_before, "refused move made no changes to either calendar")
code, out = run("calendar", "add", "Planning", "2026-12-17 10:00", "2026-12-17 11:00", "--calendar", "Calendar", "--tz", "America/New_York")
check(code == 0, f"add → {out.splitlines()[0] if out else out!r}")
posted = [x for x in g("/_log") if x[0] == "POST event"]
check(posted and posted[-1][1]["subject"] == "Planning" and posted[-1][1]["start"] == {"dateTime": "2026-12-17T10:00:00", "timeZone": "America/New_York"}, f"POSTed with its zone: {posted[-1][1]['start'] if posted else None}")
code, out = run("calendar", "agenda", "2026-12-17", "1")
check("15:00–16:00  Planning [Calendar]" in out, f"and shown → {out!r}")
code, out = run("calendar", "edit", "Dentist", "--location", "Elm St")
check(code == 0 and any(x[0] == "PATCH" and x[1] == "ev-dentist" and x[2]["location"]["displayName"] == "Elm St" for x in g("/_log")), f"edit → PATCH ({out!r})")
check(all("body" not in x[2] for x in g("/_log") if x[0] == "PATCH" and x[1] == "ev-dentist"), "the description (HTML on the server) is left alone")
for event, title, args in [("ev-dentist", "Dentist", []), ("ev-standup_20261228", "Stand-up", ["--on", "2026-12-28"])]:
    g("/_fault", {"race": event})
    code, out = run("calendar", "edit", title, *args, "--location", "Mine")
    check(code != 0 and "changed on the server" in out and g("/_log")[-1][:3] == ["conflict", "PATCH", event],
          f"concurrent edit preserved for {event} → {out!r}")
    code, out = run("calendar", "delete", title, *args)
    check(code != 0 and "--overwrite" in out, "Exchange deletion requires explicit confirmation")
    code, out = run("calendar", "delete", title, *args, "--overwrite")
    check(code != 0 and "changed on the server" in out and g("/_log")[-1][:3] == ["conflict", "DELETE", event],
          "also send the original version to servers enforcing DELETE conditions")
run("calendar", "sync")
code, out = run("calendar", "agenda", "2026-12-07", "28")
check(out.count("Other client") == 2, "both concurrent edits survived")
g("/_untagged", {"id": "ev-dentist"})
run("calendar", "sync")
code, out = run("calendar", "edit", "Dentist", "--location", "Mine")
check(code != 0 and "--overwrite" in out, f"changeKey alone never authorizes a write → {out!r}")
code, out = run("calendar", "edit", "Dentist", "--location", "Mine", "--overwrite")
check(code == 0, f"explicit overwrite → {out!r}")
code, out = run("calendar", "delete", "Stand-up", "--on", "2026-12-28", "--overwrite")
check(code == 0 and ["DELETE", "ev-standup_20261228"] in g("/_log"), f"delete one time → DELETE that instance ({out!r})")
code, out = run("calendar", "agenda", "2026-12-07", "28")
check(out.count("Stand-up") == 2, f"two times left → {out.count('Stand-up')}")
code, out = run("calendar", "edit", "Stand-up", "--title", "Stand-up (new room)", "--following", "2026-12-14")
check(code == 0, f"edit from a date on → {out!r}")
log = g("/_log")
shorten = next(i for i, x in enumerate(log) if x[0] == "PATCH" and x[1] == "ev-standup" and x[2].get("recurrence", {}).get("range", {}).get("numberOfOccurrences") == 1)
created = next(i for i, x in enumerate(log) if x[0] == "POST event" and x[1]["subject"] == "Stand-up (new room)" and x[1]["recurrence"]["range"]["numberOfOccurrences"] == 3)
check(created < shorten, "the successor is created before the original is shortened")
check(sum(x[0] == "DELETE" for x in log[created:shorten]) == 2, "both future cancellations are copied before shortening")
code, out = run("calendar", "edit", "Holiday party", "--title", "Mine")
check(code != 0 and "read only" in out, f"the shared calendar is read only → {out!r}")

print("== Exchange receives the meeting after the last sync")
g("/_seed", {"events": [{
    "id": "late-meeting", "_cal": "cal-main", "iCalUId": "late-uid", "subject": "New meeting",
    "type": "singleInstance", "changeKey": "1", "isOrganizer": False,
    "organizer": {"emailAddress": {"address": "host@example.org"}},
    "start": {"dateTime": "2026-12-16T20:00:00", "timeZone": "UTC"},
    "end": {"dateTime": "2026-12-16T21:00:00", "timeZone": "UTC"},
}]})
ics = os.path.join(home, "forwarded.ics")
with open(ics, "w") as f:
    f.write("BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nUID:late-uid\nSUMMARY:Fw: New meeting\n"
            "ORGANIZER:mailto:host@example.org\nDTSTART:20261216T200000Z\nDTEND:20261216T210000Z\nEND:VEVENT\nEND:VCALENDAR\n")
before_import = g("/_log")
code, out = run("calendar", "import", ics, "--calendar", "Calendar")
check(code != 0 and "already exists in Microsoft 365" in out and before_import == g("/_log"),
      f"uncached meeting prevents a duplicate or an update → {out!r}")
code, out = run("calendar", "show", "late-uid")
check(code == 0 and "SUMMARY:New meeting" in out, "original meeting now cached")

print("== a meeting sent to the Microsoft 365 address: answered through Exchange")
code, out = run("calendar", "answer", "Budget review", "accept")
check(code == 0 and "sent by Microsoft 365" in out, f"accept → {out!r}")
check(any(x[0] == "accept" and x[1] == "ev-budget" and x[2].get("sendResponse") is True for x in g("/_log")), "Graph accept with sendResponse")
code, out = run("calendar", "answer", "Budget review", "maybe", "--no-response")
check(code == 0 and any(x[0] == "tentativelyAccept" and x[2] == {"sendResponse": False} for x in g("/_log")), f"record answer without response email → {out!r}")
check(not mailpit("/messages")["messages"], "thurn sent no mail itself")
code, out = run("calendar", "answer", "Budget review", "decline", "--comment", "Out that week")
check(code == 0 and any(x[0] == "decline" and x[2].get("comment") == "Out that week" for x in g("/_log")), f"a comment goes with the answer ({out!r})")
code, out = run("calendar", "propose", "Budget review", "2026-12-16T20:00", "2026-12-16T21:00", "--comment", "Later?")
prop = [x for x in g("/_log") if x[0] == "tentativelyAccept" and "proposedNewTime" in x[2]]
check(code == 0 and "new time proposed by Microsoft 365" in out and prop and prop[-1][2]["proposedNewTime"]["start"]["dateTime"] == "2026-12-16T20:00:00", f"a new time proposed through Exchange ({out!r})")
code, out = run("calendar", "delegate", "Budget review", "dan@example.com")
check(code == 0 and any(x[0] == "forward" and x[1] == "ev-budget" for x in g("/_log")), f"delegated: Exchange forwards it ({out!r})")
check(not mailpit("/messages")["messages"], "still no mail from thurn itself")
code, out = run("calendar", "busy", "--calendar", "Calendar", "--as", "me@o365.example", "--who", "me@o365.example, nobody@example.com", "--day", "2026-12-16")
check(code == 0 and any(x[0] == "getSchedule" for x in g("/_log")) and "nobody@example.com: free" in out and "me@o365.example: busy" in out, f"free/busy through Exchange → {out!r}")

print("== an invitation received by gmail cannot update the Microsoft 365 calendar")
ics = "\r\n".join(["BEGIN:VCALENDAR", "VERSION:2.0", "METHOD:REQUEST", "BEGIN:VEVENT", "UID:gm-inv-1", "SEQUENCE:0", "SUMMARY:Coffee chat",
                   "DTSTART:20261222T190000Z", "DTEND:20261222T193000Z", "ORGANIZER;CN=Alice:mailto:alice@example.com",
                   "ATTENDEE;CN=Test User;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:test@example.com", "ATTENDEE;PARTSTAT=ACCEPTED:mailto:bob@example.com", "END:VEVENT", "END:VCALENDAR"]) + "\r\n"
msg = ("From: Alice <alice@example.com>\r\nTo: test@example.com\r\nSubject: e2e-graph Coffee chat\r\nMessage-ID: <gm-inv-1@example.com>\r\nDate: Wed, 02 Dec 2026 10:00:00 +0000\r\n"
       f"MIME-Version: 1.0\r\nContent-Type: text/calendar; method=REQUEST; charset=utf-8\r\n\r\n{ics}")
m = imaplib.IMAP4("127.0.0.1", 31143)
m.login("test", "pass")
m.select("INBOX")
_, d = m.search(None, 'SUBJECT "e2e-graph"')
for n in d[0].split():
    m.store(n, "+FLAGS", "(\\Deleted)")
m.expunge()
m.append("INBOX", None, imaplib.Time2Internaldate(time.time()), msg.encode())
m.logout()
run("sync", "--once")
code, out = run("invite", "accept", "gm-inv-1@example.com", "--calendar", "Calendar")
check(code != 0 and "No matching writable calendar in gmail" in out, f"cross-account invitation refused → {out!r}")
check(not any(x[0] == "POST event" and x[1]["subject"] == "Coffee chat" for x in g("/_log")), "no event created in the other account")
check(not mailpit("/messages")["messages"], "no reply sent")

print("== your own meeting in the Microsoft 365 calendar")
code, out = run("calendar", "invite", "Planning", "--from", "me@o365.example", "--to", "bob@example.com", "--send")
check(code == 0 and "invitations sent by Microsoft 365 (o365) to bob@example.com" in out, f"invite → {out!r}")
check(any(x[0] == "PATCH" and x[2].get("attendees", [{}])[0].get("emailAddress", {}).get("address") == "bob@example.com" for x in g("/_log")), "attendees set on the event (Exchange sends)")
code, out = run("calendar", "cancel", "Planning")
check(code == 0 and "cancellation sent by Microsoft 365" in out, f"cancel → {out!r}")

print("== sending through Microsoft Graph")
before = len(mailpit("/messages")["messages"])
out = compose("o365graph", to="bob@example.com", bcc="hidden@example.com", subject="graph-e2e", body="through Graph\n")
sent = g("/_sent")
check("sent to 2 recipients from me2@o365.example (through Microsoft Graph; Exchange keeps the copy in Sent Items)" in out and "next sync" not in out, f"sent (Exchange files the Sent copy) → {out[-300:]!r}")
check(len(sent) == 1 and "Subject: graph-e2e" in sent[0] and "through Graph" in sent[0], "Graph got the MIME message")
check(len(sent) == 1 and sent[0].startswith("Bcc: hidden@example.com") and "bob@example.com" in sent[0], "Bcc given back to Graph as a header")
check(any(x[0] == "sendMail" and x[1].startswith("text/plain") for x in g("/_log")), "as base64 text/plain")
check(len(mailpit("/messages")["messages"]) == before, "nothing through SMTP")

print("== Microsoft refuses SMTP: sent through Graph instead")
out = compose("o365fallback", to="carol@example.com", subject="fallback-e2e", body="SMTP said no\n")
sent = g("/_sent")
check("sent to 1 recipient from me3@o365.example (through Microsoft Graph" in out and "no Sent folder" not in out, f"sent, no second Sent copy → {out[-300:]!r}")
check(len(sent) == 2 and "Subject: fallback-e2e" in sent[1], "through Graph after the SMTP refusal")

for fault in ["503", "disconnect"]:
    count = len(g("/_sent"))
    g("/_fault", {"send_fault": fault})
    out = compose("o365graph", to="dan@example.com", subject=f"lost-{fault}", body="once\n")
    check("Delivery unconfirmed" in out and len(g("/_sent")) == count + 1, f"{fault} after acceptance → {out[-300:]!r}")

print("== Graph refuses: not sent, kept in Drafts")
g("/_refuse_send", {})
out = compose("o365graph", to="dan@example.com", subject="refused-e2e", body="no\n")
check("not sent" in out and "Microsoft 365 refused access" in out, f"refused → {out[-400:]!r}")
check(len(g("/_sent")) == 4, "nothing more sent")

print("== Connection Doctor: Microsoft 365 contacts and calendars through Graph")
code, out = run("doctor")
lines = out.splitlines()
line = lambda acct, what: next((l for l in lines if l.split()[1:2] == [acct] and what in l), "")
check(line("o365", "Calendars (Microsoft Graph)").startswith("ok "), f"calendars through Graph → {line('o365', 'Calendars')!r}")
check(line("o365graph", "Contacts (Microsoft Graph)").startswith("ok "), f"contacts through Graph → {line('o365graph', 'Contacts')!r}")
check(line("o365graph", "Sending (Microsoft Graph)").startswith("ok "), f"sending permission → {line('o365graph', 'Sending')!r}")
check("CalDAV" not in out and "CardDAV" not in out and ".well-known" not in out, "no DAV server guessed from the address's domain")

stub.shutdown()
fake.terminate()
profile.cleanup()
print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
