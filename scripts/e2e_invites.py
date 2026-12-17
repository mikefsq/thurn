"""Test invitation delivery through Mailpit and calendar storage in Radicale. Verify
cross-account replies, sender identity, cancellations, and responses to outgoing
invitations. Sending requires an explicit action.

Usage: python3 -I -u scripts/e2e_invites.py
"""
import base64, imaplib, json, os, re, shutil, subprocess, sys, tempfile, time, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CLI as THURN

DAV = "http://127.0.0.1:31232"
CAL = "/test/calendar/"
MAILPIT = "http://127.0.0.1:31080/api/v1"
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def run(*args):
    p = subprocess.run([THURN, *args], env=dict(os.environ, THURN_HOME=home, TZ="UTC"), capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=300)
    return p.returncode, (p.stdout + p.stderr).strip()


def dav(method, path, body=None, headers=None):
    req = urllib.request.Request(DAV + path, data=body.encode() if body else None, method=method)
    req.add_header("Authorization", "Basic " + base64.b64encode(b"other:pass" if path.startswith("/other/") else b"test:pass").decode())
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        with urllib.request.urlopen(req) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def hrefs():
    return collection_hrefs(CAL) + collection_hrefs("/other/calendar/")

def collection_hrefs(path):
    _, listing = dav("PROPFIND", path, '<?xml version="1.0"?><propfind xmlns="DAV:"><prop><getetag/></prop></propfind>', {"Depth": "1"})
    return re.findall(r"<(?:\w+:)?href>([^<]+\.ics)</", listing)


def mailpit(path, method="GET"):
    req = urllib.request.Request(MAILPIT + path, method=method)
    with urllib.request.urlopen(req) as r:
        body = r.read()
    return json.loads(body) if body[:1] in (b"{", b"[") else body.decode()


def sent():
    """Messages Mailpit got: [(summary, raw)]"""
    out = []
    for m in mailpit("/messages")["messages"]:
        out.append((m, mailpit(f"/message/{m['ID']}/raw")))
    return out


def deliver(user, msgid, subject, frm, to, ics, method, vouched=True):
    # Auto-apply requires a DMARC pass from the account’s trusted test server.
    domain = frm.rsplit("@", 1)[1].rstrip(">")
    auth = f"Authentication-Results: mx.test.example; dmarc=pass header.from={domain}\r\n" if vouched else ""
    msg = (f"{auth}From: {frm}\r\nTo: {to}\r\nSubject: {subject}\r\nMessage-ID: <{msgid}>\r\nDate: Wed, 02 Dec 2026 10:00:00 +0000\r\n"
           f"MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n{subject}\r\n"
           f"--b\r\nContent-Type: text/calendar; method={method}; charset=utf-8\r\n\r\n{ics}\r\n--b--\r\n")
    m = imaplib.IMAP4("127.0.0.1", 31143)
    m.login(user, "pass")
    m.append("INBOX", None, imaplib.Time2Internaldate(time.time()), msg.encode())
    m.logout()


def ics(method, uid, seq, summary, attendees, organizer="mailto:alice@example.com", extra=""):
    lines = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//e2e//EN", f"METHOD:{method}", "BEGIN:VEVENT", f"UID:{uid}", f"SEQUENCE:{seq}",
             f"SUMMARY:{summary}", "DTSTART:20261210T220000Z", "DTEND:20261210T230000Z", f"ORGANIZER;CN=Alice:{organizer}"]
    lines += [f"ATTENDEE;{a}" for a in attendees]
    lines += [extra, "END:VEVENT", "END:VCALENDAR"] if extra else ["END:VEVENT", "END:VCALENDAR"]
    return "\r\n".join(lines) + "\r\n"


# Use separate DAV homes to detect cross-account invitation updates.
status, body = dav("MKCOL", "/other/calendar/", '<mkcol xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><set><prop><resourcetype><collection/><C:calendar/></resourcetype><displayname>Work</displayname></prop></set></mkcol>', {"Content-Type": "application/xml"})
if status not in (201, 405):
    raise RuntimeError(f"Cannot prepare the second calendar: {status} {body}")
for h in hrefs():
    dav("DELETE", h)
mailpit("/messages", "DELETE")
for user in ("test", "other"):
    m = imaplib.IMAP4("127.0.0.1", 31143)
    m.login(user, "pass")
    for box, q in (("INBOX", 'SUBJECT "e2e-invite"'), ("Sent", 'SUBJECT "Board meeting"'), ("Sent", 'SUBJECT "Review"'), ("Sent", 'SUBJECT "Offsite"')):
        m.select(box)
        _, d = m.search(None, q)
        for n in d[0].split():
            m.store(n, "+FLAGS", "(\\Deleted)")
        m.expunge()
    m.logout()

home = tempfile.mkdtemp(prefix="thurn-inv-")
with open(os.path.join(home, "config.toml"), "w") as f:
    f.write("""[[account]]
name = "gmail"
trusted_auth = "test.example"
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
save_sent = "client"
[account.auth]
method = "password"
password = "pass"
[account.sync]
headers = "30d"
[account.cal]
url = "http://127.0.0.1:31232/"
user = "test"
password = "pass"

[[account]]
name = "primary"
trusted_auth = "test.example"
[[account.identity]]
address = "boss@second.example"
name = "The Boss"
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
method = "password"
password = "pass"
[account.sync]
headers = "30d"
[account.cal]
url = "http://127.0.0.1:31232/"
user = "other"
password = "pass"
""")
os.chmod(os.path.join(home, "config.toml"), 0o600)

print("== an invitation to the gmail address, stored in its own calendar")
deliver("test", "inv1@example.com", "e2e-invite Board meeting", "Alice <alice@example.com>", "test@example.com",
        ics("REQUEST", "board-e2e", 0, "Board meeting", ["CN=Test User;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:test@example.com", "PARTSTAT=ACCEPTED:mailto:bob@example.com"]), "REQUEST")
code, out = run("sync", "--once")
code, out = run("calendar", "sync")
code, out = run("invite", "show", "inv1@example.com")
check(code == 0 and "for you as: Test User <test@example.com> [gmail]" in out, f"show → {out!r}")
check(not mailpit("/messages")["messages"], "nothing sent by just reading it")
code, out = run("invite", "add", "inv1@example.com", "--calendar", "Calendar")
check(code == 0, f"save invitation before answering → {out!r}")
code, out = run("invite", "accept", "inv1@example.com", "--calendar", "Calendar")
check(code == 0 and "sent from test@example.com" in out, f"accept → {out!r}")
stored = [dav("GET", h)[1] for h in hrefs()]
check(len(stored) == 1 and "Board meeting" in stored[0], "in the receiving account’s calendar")
flat0 = stored[0].replace("\r\n ", "") if stored else ""
check("METHOD" not in flat0 and "X-THURN-ACCOUNT:gmail" in flat0 and re.search(r"ATTENDEE;[^\n]*PARTSTAT=ACCEPTED[^\n]*:mailto:test@example.com", flat0) is not None,
      "stored without METHOD, with your answer and the identity it came to:\n" + flat0)
msgs = sent()
check(len(msgs) == 1, f"one answer sent ({len(msgs)})")
if msgs:
    m, raw = msgs[0]
    check(m["From"]["Address"] == "test@example.com" and m["To"][0]["Address"] == "alice@example.com", f"from the invited address (gmail), to the organizer: {m['From']['Address']} → {m['To'][0]['Address']}")
    flat = raw.replace("\r\n ", "")
    check("method=\"REPLY\"" in raw or "method=REPLY" in raw, "an iTIP REPLY")
    check("PARTSTAT=ACCEPTED:mailto:test@example.com" in flat and "bob@example.com" not in flat.split("BEGIN:VCALENDAR")[1], "only your answer goes back")
    check("Accepted: Board meeting" in m["Subject"], f"subject: {m['Subject']}")

run("sync", "--once")
m = imaplib.IMAP4("127.0.0.1", 31143)
m.login("test", "pass")
m.select("Sent")
_, d = m.search(None, 'SUBJECT "Accepted: Board meeting"')
m.logout()
check(len(d[0].split()) >= 1, "the answer is filed in Sent (of the invited account)")

print("== changing your answer later (from the calendar event)")
mailpit("/messages", "DELETE")
code, out = run("invite", "decline", "inv1@example.com")
check(code == 0 and "updated in Calendar" in out, f"decline → {out!r}")
msgs = sent()
check(len(msgs) == 1 and msgs[0][0]["From"]["Address"] == "test@example.com" and "PARTSTAT=DECLINED" in msgs[0][1].replace("\r\n ", ""), "declined, still from the gmail address")
check(len(hrefs()) == 1, "still one event (updated, not added twice)")

print("== answering from the calendar event itself")
mailpit("/messages", "DELETE")
code, out = run("calendar", "answer", "Board meeting", "maybe")
check(code == 0 and "Tentative sent from test@example.com" in out, f"answer maybe → {out!r}")
msgs = sent()
check(len(msgs) == 1 and msgs[0][0]["From"]["Address"] == "test@example.com" and "PARTSTAT=TENTATIVE" in msgs[0][1].replace("\r\n ", ""), "from the address it was sent to")
check("PARTSTAT=TENTATIVE" in dav("GET", hrefs()[0])[1].replace("\r\n ", "") if hrefs() else False, "and in the event")

def refuse_change(message):
    run("sync", "--once")
    mailpit("/messages", "DELETE")
    before = {h: dav("GET", h)[1] for h in hrefs()}
    code, out = run("invite", "apply", message)
    check(code != 0 and "confirm" in out and before and before == {h: dav("GET", h)[1] for h in hrefs()} and not sent(),
          f"unverified {message} leaves all events intact without sending mail → {out!r}")


print("== a cancellation from the organizer")
deliver("test", "fake-inv2@example.com", "e2e-invite Canceled: Board meeting", "Alice <alice@example.com>", "test@example.com",
        ics("CANCEL", "board-e2e", 1, "Board meeting", ["CN=Test User:mailto:test@example.com"], extra="STATUS:CANCELLED"), "CANCEL", vouched=False)
refuse_change("fake-inv2@example.com")
deliver("test", "inv2@example.com", "e2e-invite Canceled: Board meeting", "Alice <alice@example.com>", "test@example.com",
        ics("CANCEL", "board-e2e", 1, "Board meeting", ["CN=Test User:mailto:test@example.com"], extra="STATUS:CANCELLED"), "CANCEL")
run("sync", "--once")
mailpit("/messages", "DELETE")
# Both calendars have the same UID. Only mail from gmail has this trusted server.
saved = hrefs()[0]
before = dav("GET", saved)[1]
other = "/other/calendar/same.ics"
check(dav("PUT", other, before, {"Content-Type": "text/calendar"})[0] == 201, "same UID in Work")
run("calendar", "sync")
code, out = run("invite", "apply", "inv2@example.com", "--calendar", "Work")
check(code != 0 and other in hrefs(), "cannot remove an event from an unrelated calendar")
config = os.path.join(home, "config.toml")
with open(config) as f:
    original = f.read()
with open(config, "w") as f:
    f.write(original.replace('name = "primary"\ntrusted_auth = "test.example"', 'name = "primary"\ntrusted_auth = "other.example"')
            + 'mail_accounts = ["gmail"]\n')
code, out = run("invite", "apply", "inv2@example.com", "--calendar", "Work")
check(code == 0 and other not in hrefs() and dav("GET", saved)[1] == before and not sent(),
      f"verified in the receiving account and removed only from the associated calendar → {out!r}")
with open(config, "w") as f:
    f.write(original)
code, out = run("invite", "apply", "inv2@example.com")
check(code == 0 and "removed from Calendar" in out, f"apply cancel → {out!r}")
check(not hrefs(), "gone from the calendar")
check(not mailpit("/messages")["messages"], "nothing sent for a cancellation")

print("== an Outlook invitation: base64, an .ics attachment, Outlook's own time zone")
import base64 as b64
outlook_ics = "\r\n".join(["BEGIN:VCALENDAR", "METHOD:REQUEST", "PRODID:Microsoft Exchange Server 2010", "VERSION:2.0",
    "BEGIN:VTIMEZONE", "TZID:Customized Time Zone", "BEGIN:STANDARD", "DTSTART:16010101T020000", "TZOFFSETFROM:-0700", "TZOFFSETTO:-0800",
    "RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=1SU;BYMONTH=11", "END:STANDARD", "BEGIN:DAYLIGHT", "DTSTART:16010101T020000", "TZOFFSETFROM:-0800",
    "TZOFFSETTO:-0700", "RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=2SU;BYMONTH=3", "END:DAYLIGHT", "END:VTIMEZONE",
    "BEGIN:VEVENT", "ORGANIZER;CN=Dana Lee:mailto:dana@corp.example", "ATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;CN=test@example.com:mailto:test@example.com",
    "DESCRIPTION;LANGUAGE=en-US:Microsoft Teams meeting", "UID:040000008200E00074C5B7101A82E0080000000-e2e", "SUMMARY;LANGUAGE=en-US:Budget review",
    "DTSTART;TZID=Customized Time Zone:20261216T093000", "DTEND;TZID=Customized Time Zone:20261216T103000", "CLASS:PUBLIC", "PRIORITY:5",
    "DTSTAMP:20261202T180000Z", "TRANSP:OPAQUE", "STATUS:CONFIRMED", "SEQUENCE:0", "LOCATION;LANGUAGE=en-US:Microsoft Teams Meeting",
    "X-MICROSOFT-CDO-BUSYSTATUS:TENTATIVE", "END:VEVENT", "END:VCALENDAR"]) + "\r\n"
enc = b64.encodebytes(outlook_ics.encode()).decode().replace("\n", "\r\n")
outlook = ("From: Dana Lee <dana@corp.example>\r\nTo: test@example.com\r\nSubject: e2e-invite Budget review\r\nMessage-ID: <outlook1@corp.example>\r\n"
           "Date: Wed, 02 Dec 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n"
           "--m\r\nContent-Type: multipart/alternative; boundary=a\r\n\r\n--a\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Join the meeting</p>\r\n"
           f"--a\r\nContent-Type: text/calendar; charset=utf-8; method=REQUEST\r\nContent-Transfer-Encoding: base64\r\n\r\n{enc}\r\n--a--\r\n"
           f"--m\r\nContent-Type: application/ics; name=invite.ics\r\nContent-Disposition: attachment; filename=invite.ics\r\nContent-Transfer-Encoding: base64\r\n\r\n{enc}\r\n--m--\r\n")
m = imaplib.IMAP4("127.0.0.1", 31143)
m.login("test", "pass")
m.append("INBOX", None, imaplib.Time2Internaldate(time.time()), outlook.encode())
m.logout()
run("sync", "--once")
code, out = run("invite", "show", "outlook1@corp.example")
check(code == 0 and "Budget review (REQUEST)" in out and "when: Wed 2026-12-16 17:30" in out, f"title and time from Outlook's file (09:30 Pacific = 17:30 UTC) → {out!r}")
check("organizer: Dana Lee <dana@corp.example>" in out, "organizer")

print("== a repeating invitation: one time answered, changed, canceled")
deliver("test", "ser1@example.com", "e2e-invite Weekly sync", "Alice <alice@example.com>", "test@example.com",
        ics("REQUEST", "weekly-e2e", 0, "Weekly sync", ["CN=Test User;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:test@example.com"], extra="RRULE:FREQ=WEEKLY;COUNT=4"), "REQUEST")
run("sync", "--once")
code, out = run("invite", "add", "ser1@example.com", "--calendar", "Calendar")
check(code == 0, f"save invitation before answering → {out!r}")
code, out = run("invite", "accept", "ser1@example.com", "--calendar", "Calendar")
check(code == 0 and "sent from test@example.com" in out, f"accept the series → {out!r}")
mailpit("/messages", "DELETE")
code, out = run("calendar", "answer", "Weekly sync", "decline", "--on", "2026-12-17")
check(code == 0 and "Declined (this time) sent from test@example.com" in out, f"decline one time → {out!r}")
msgs = sent()
flat = msgs[0][1].replace("\r\n ", "") if msgs else ""
check(len(msgs) == 1 and "RECURRENCE-ID:20261217T220000Z" in flat and "PARTSTAT=DECLINED" in flat, "the reply names that time")
weekly = [dav("GET", h)[1].replace("\r\n ", "") for h in hrefs() if "Weekly sync" in dav("GET", h)[1]]
w = weekly[0] if weekly else ""
check(w.count("BEGIN:VEVENT") == 2 and "RECURRENCE-ID:20261217T220000Z" in w and "RRULE:FREQ=WEEKLY;COUNT=4" in w, "an exception for that time; the series stays")
series = [b for b in w.split("BEGIN:VEVENT")[1:] if "RECURRENCE-ID" not in b.split("END:VEVENT")[0]]
check(series and "PARTSTAT=ACCEPTED" in series[0].split("END:VEVENT")[0], "the other times stay accepted")
code, out = run("calendar", "agenda", "2026-12-10", "28")
check(out.count("Weekly sync") == 4, f"still 4 times in the calendar → {out.count('Weekly sync')}")
deliver("test", "ser2@example.com", "e2e-invite Weekly sync moved", "Alice <alice@example.com>", "test@example.com",
        ics("REQUEST", "weekly-e2e", 1, "Weekly sync (moved)", ["CN=Test User;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:test@example.com"],
            extra="RECURRENCE-ID:20261224T220000Z").replace("DTSTART:20261210T220000Z", "DTSTART:20261224T180000Z").replace("DTEND:20261210T230000Z", "DTEND:20261224T190000Z"), "REQUEST")
run("sync", "--once")
code, out = run("invite", "add", "ser2@example.com")
check(code == 0 and "that time updated in Calendar" in out, f"a change to one time merges in → {out!r}")
code, out = run("calendar", "agenda", "2026-12-10", "28")
check("Thu 2026-12-24 18:00–19:00  Weekly sync (moved)" in out and out.count("Weekly sync") == 4, f"moved, series kept → {out!r}")
deliver("test", "ser3@example.com", "e2e-invite Weekly sync canceled once", "Alice <alice@example.com>", "test@example.com",
        ics("CANCEL", "weekly-e2e", 2, "Weekly sync", ["CN=Test User:mailto:test@example.com"], extra="RECURRENCE-ID:20261231T220000Z"), "CANCEL")
run("sync", "--once")
code, out = run("invite", "apply", "ser3@example.com")
check(code == 0 and "that time removed from Calendar" in out, f"one time canceled → {out!r}")
code, out = run("calendar", "agenda", "2026-12-10", "28")
check(out.count("Weekly sync") == 3 and "2026-12-31" not in out, f"three times left → {out!r}")
mailpit("/messages", "DELETE")

print("== your own event: invite people from the primary identity")
code, out = run("calendar", "add", "Planning", "2026-12-17 10:00", "2026-12-17 11:00", "--calendar", "Work")
code, out = run("calendar", "invite", "Planning", "--from", "boss@second.example", "--to", "Bob <bob@example.com>, carol@example.com")
check(code == 0 and "invited bob@example.com, carol@example.com from boss@second.example" in out, f"invite (not sent yet) → {out!r}")
check(not mailpit("/messages")["messages"], "nothing sent until asked")
code, out = run("calendar", "invite", "Planning", "--from", "boss@second.example", "--to", "Bob <bob@example.com>, carol@example.com", "--send")
check(code == 0 and "invitation sent to bob@example.com, carol@example.com from boss@second.example" in out, f"send → {out.splitlines()[-1] if out else out!r}")
msgs = sent()
check(len(msgs) == 1, f"one invitation message ({len(msgs)})")
if msgs:
    m, raw = msgs[0]
    flat = raw.replace("\r\n ", "")
    check(m["From"]["Address"] == "boss@second.example" and sorted(t["Address"] for t in m["To"]) == ["bob@example.com", "carol@example.com"], "from the chosen identity, to the invitees")
    check("method=\"REQUEST\"" in raw or "method=REQUEST" in raw, "an iTIP REQUEST")
    check("ORGANIZER;CN=\"The Boss\":mailto:boss@second.example" in flat and "RSVP=TRUE:mailto:carol@example.com" in flat, "organizer and invitees in it")
    check("X-THURN" not in raw and "SCHEDULE-AGENT" not in raw, "no private lines in what goes out")
ev = [dav("GET", h)[1] for h in hrefs() if "Planning" in dav("GET", h)[1]]
check(ev and "SCHEDULE-AGENT=CLIENT" in ev[0], "stored so the server sends nothing itself")

print("== an answer comes back")
uid = re.search(r"UID:(\S+)", ev[0]).group(1) if ev else "x"
deliver("other", "fake-rep1@example.com", "e2e-invite Accepted: Planning", "Bob <bob@example.com>", "boss@second.example",
        ics("REPLY", uid, 0, "Planning", ["CN=Bob;PARTSTAT=ACCEPTED:mailto:bob@example.com"], organizer="mailto:boss@second.example"), "REPLY", vouched=False)
refuse_change("fake-rep1@example.com")
deliver("other", "rep1@example.com", "e2e-invite Accepted: Planning", "Bob <bob@example.com>", "boss@second.example",
        ics("REPLY", uid, 0, "Planning", ["CN=Bob;PARTSTAT=ACCEPTED:mailto:bob@example.com"], organizer="mailto:boss@second.example"), "REPLY")
run("sync", "--once")
mailpit("/messages", "DELETE")
code, out = run("invite", "apply", "rep1@example.com")
check(code == 0 and "Bob accepted" in out, f"apply reply → {out!r}")
ev = [dav("GET", h)[1] for h in hrefs() if "Planning" in dav("GET", h)[1]]
flat = ev[0].replace("\r\n ", "") if ev else ""
check(re.search(r"ATTENDEE;[^\n]*PARTSTAT=ACCEPTED[^\n]*:mailto:bob@example.com", flat) is not None, "Bob's answer in the event")
check(re.search(r"ATTENDEE;[^\n]*PARTSTAT=NEEDS-ACTION[^\n]*:mailto:carol@example.com", flat) is not None, "Carol hasn't answered")
check(not mailpit("/messages")["messages"], "nothing sent for an answer")

print("== canceling your event")
code, out = run("calendar", "cancel", "Planning")
check(code == 0 and "cancellation sent" in out and "deleted Planning" in out, f"cancel → {out!r}")
msgs = sent()
check(len(msgs) == 1 and ("method=\"CANCEL\"" in msgs[0][1] or "method=CANCEL" in msgs[0][1]) and msgs[0][0]["From"]["Address"] == "boss@second.example", "a CANCEL from the same identity")
check(not [h for h in hrefs() if "Planning" in dav("GET", h)[1]], "gone from the calendar")

def event_text(summary):
    for h in hrefs():
        t = dav("GET", h)[1]
        if f"SUMMARY:{summary}" in t.replace("\r\n ", ""):
            return h, t.replace("\r\n ", "")
    return None, ""


print("== an answer with a comment (and an HTML version)")
mailpit("/messages", "DELETE")
# The response tracker deliberately ignores past events.
review_date = time.strftime("%Y-%m-%d", time.gmtime(time.time() + 7 * 86400))
review_day = review_date.replace("-", "")
deliver("test", "rev1@example.com", "e2e-invite Review", "Alice <alice@example.com>", "test@example.com",
        ics("REQUEST", "review-e2e", 0, "Review", ["CN=Test User;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:test@example.com"]).replace("20261210T2", review_day + "T1"), "REQUEST")
run("sync", "--once")
code, out = run("invite", "add", "rev1@example.com", "--calendar", "Calendar")
check(code == 0, f"save invitation before answering → {out!r}")
code, out = run("invite", "accept", "rev1@example.com", "--calendar", "Calendar", "--comment", "Running a bit late")
check(code == 0 and "sent from test@example.com" in out, f"accept with a comment → {out!r}")
msgs = sent()
flat = msgs[0][1].replace("\r\n ", "") if msgs else ""
check("COMMENT:Running a bit late" in flat, "COMMENT in the reply")
check("text/html" in flat and "text/plain" in flat and "Running a bit late" in flat.split("BEGIN:VCALENDAR")[0], "text and HTML parts, the comment in them")

print("== an answer given on another device")
h, t = event_text("Review")
changed = t.replace("PARTSTAT=ACCEPTED", "PARTSTAT=DECLINED")
code, _ = dav("PUT", h, changed, {"Content-Type": "text/calendar"}) if h else (0, "")
check(code in (201, 204), f"changed on the server (as another device would) → {code}")
run("calendar", "sync")
mailpit("/messages", "DELETE")
code, out = run("calendar", "elsewhere")
check(code == 0 and out.count("on another device") == 1 and "“Review” (Calendar): declined on another device" in out and "send from test@example.com" in out, f"found → {out!r}")
check(not mailpit("/messages")["messages"], "nothing sent by finding it")
code, out = run("calendar", "elsewhere", "send", "1")
check(code == 0 and "Declined sent from test@example.com" in out, f"send it → {out!r}")
msgs = sent()
check(len(msgs) == 1 and msgs[0][0]["From"]["Address"] == "test@example.com" and "PARTSTAT=DECLINED" in msgs[0][1].replace("\r\n ", ""), "from the invited address")
code, out = run("calendar", "elsewhere")
check(code == 0 and out == "", f"asked once → {out!r}")

print("== proposing a new time")
mailpit("/messages", "DELETE")
code, out = run("calendar", "propose", "Review", f"{review_date}T15:00", f"{review_date}T16:00", "--comment", "Afternoon works better")
check(code == 0 and "new time proposed to alice@example.com from test@example.com" in out, f"propose → {out!r}")
msgs = sent()
flat = msgs[0][1].replace("\r\n ", "") if msgs else ""
check(len(msgs) == 1 and ("method=\"COUNTER\"" in flat or "method=COUNTER" in flat) and "METHOD:COUNTER" in flat, "an iTIP COUNTER")
check(f"DTSTART:{review_day}T150000Z" in flat and f"DTEND:{review_day}T160000Z" in flat and "COMMENT:Afternoon works better" in flat, "with the proposed time and comment")
_, t = event_text("Review")
check(f"DTSTART:{review_day}T120000Z" in t, "your copy keeps its time until the organizer moves it")

print("== delegating")
mailpit("/messages", "DELETE")
code, out = run("calendar", "delegate", "Review", "Dan <dan@example.com>", "--comment", "Dan covers for me")
check(code == 0 and "passed on to dan@example.com; alice@example.com told from test@example.com" in out, f"delegate → {out!r}")
msgs = sent()
to_alice = [r.replace("\r\n ", "") for m, r in msgs if m["To"][0]["Address"] == "alice@example.com"]
to_dan = [r.replace("\r\n ", "") for m, r in msgs if m["To"][0]["Address"] == "dan@example.com"]
check(len(msgs) == 2 and all(m["From"]["Address"] == "test@example.com" for m, _ in msgs), f"two messages from the invited address ({len(msgs)})")
check(to_alice and "METHOD:REPLY" in to_alice[0] and re.search(r"PARTSTAT=DELEGATED[^\n]*:mailto:test@example.com", to_alice[0]) and 'DELEGATED-TO="mailto:dan@example.com"' in to_alice[0], "the organizer gets DELEGATED (to Dan)")
check(to_dan and "METHOD:REQUEST" in to_dan[0] and 'DELEGATED-FROM="mailto:test@example.com"' in to_dan[0], "Dan gets the invitation")
_, t = event_text("Review")
check("PARTSTAT=DELEGATED" in t and "mailto:dan@example.com" in t, "the event says so")

print("== a new time proposed for your event")
mailpit("/messages", "DELETE")
run("calendar", "add", "Offsite", "2026-12-18 09:00", "2026-12-18 10:00", "--calendar", "Work")
code, out = run("calendar", "invite", "Offsite", "--from", "boss@second.example", "--to", "Bob <bob@example.com>", "--send")
check(code == 0 and "invitation sent" in out, f"invited → {out.splitlines()[-1] if out else out!r}")
_, t = event_text("Offsite")
off_uid = re.search(r"UID:(\S+)", t).group(1) if t else "x"
seq0 = int(re.search(r"SEQUENCE:(\d+)", t).group(1)) if t else 0
counter = ics("COUNTER", off_uid, 1, "Offsite", ["CN=Bob;PARTSTAT=TENTATIVE:mailto:bob@example.com"], organizer="mailto:boss@second.example", extra="COMMENT:Mornings are hard")
counter = counter.replace("DTSTART:20261210T220000Z", "DTSTART:20261218T140000Z").replace("DTEND:20261210T230000Z", "DTEND:20261218T150000Z")
deliver("other", "ctr1@example.com", "e2e-invite New time proposed: Offsite", "Bob <bob@example.com>", "boss@second.example", counter, "COUNTER")
run("sync", "--once")
mailpit("/messages", "DELETE")
code, out = run("invite", "take-time", "ctr1@example.com")
check(code == 0 and "proposed by Bob <bob@example.com>: Mornings are hard" in out and "moved to the proposed time" in out, f"take it → {out!r}")
code, out = run("calendar", "agenda", "2026-12-18", "1")
check("14:00–15:00  Offsite" in out, f"moved → {out!r}")
msgs = sent()
flat = msgs[0][1].replace("\r\n ", "") if msgs else ""
check(len(msgs) == 1 and msgs[0][0]["From"]["Address"] == "boss@second.example" and "METHOD:REQUEST" in flat and "DTSTART:20261218T140000Z" in flat and f"SEQUENCE:{seq0 + 1}" in flat, "the update goes to everyone, from the event's address")
deliver("other", "ctr2@example.com", "e2e-invite New time proposed again: Offsite", "Bob <bob@example.com>", "boss@second.example",
        counter.replace("20261218T14", "20261218T17").replace("20261218T15", "20261218T18"), "COUNTER")
run("sync", "--once")
mailpit("/messages", "DELETE")
code, out = run("invite", "keep-time", "ctr2@example.com", "--comment", "Afternoon is taken")
check(code == 0 and "proposal declined; bob@example.com told from boss@second.example" in out, f"say no → {out!r}")
msgs = sent()
flat = msgs[0][1].replace("\r\n ", "") if msgs else ""
check(len(msgs) == 1 and "METHOD:DECLINECOUNTER" in flat and "COMMENT:Afternoon is taken" in flat and msgs[0][0]["To"][0]["Address"] == "bob@example.com", "a DECLINECOUNTER to Bob")
code, out = run("calendar", "agenda", "2026-12-18", "1")
check("14:00–15:00  Offsite" in out, "the event stays")

print("== free/busy (Radicale has no scheduling: a clear answer)")
code, out = run("calendar", "busy", "--calendar", "Calendar", "--as", "boss@second.example", "--who", "bob@example.com", "--day", "2026-12-18")
check(code != 0 and "free/busy" in out, f"busy → {out!r}")

print("== applying arrived mail automatically (never sends)")
deliver("test", "lun1@example.com", "e2e-invite Lunch", "Alice <alice@example.com>", "test@example.com",
        ics("REQUEST", "lunch-e2e", 0, "Lunch", ["CN=Test User;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:test@example.com"]).replace("20261210T2", "20261214T1"), "REQUEST")
run("sync", "--once")
code, out = run("invite", "add", "lun1@example.com", "--calendar", "Calendar")
check(code == 0, f"save invitation before answering → {out!r}")
run("invite", "accept", "lun1@example.com", "--calendar", "Calendar")
code, out = run("calendar", "auto-apply")
check(code != 0 and "auto_apply" in out, f"off unless turned on → {out!r}")
with open(os.path.join(home, "config.toml"), "a") as f:
    f.write("\n[calendar]\nauto_apply = true\n")
code, out = run("calendar", "auto-apply")
check(code == 0 and out == "", f"what was already there is left alone → {out!r}")
mailpit("/messages", "DELETE")
deliver("test", "lun2@example.com", "e2e-invite Lunch (room 4)", "Alice <alice@example.com>", "test@example.com",
        ics("REQUEST", "lunch-e2e", 1, "Lunch (room 4)", ["CN=Test User;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:test@example.com"]).replace("20261210T2", "20261214T1"), "REQUEST")
deliver("other", "rep2@example.com", "e2e-invite Accepted: Offsite", "Bob <bob@example.com>", "boss@second.example",
        ics("REPLY", off_uid, seq0 + 1, "Offsite", ["CN=Bob;PARTSTAT=ACCEPTED:mailto:bob@example.com"], organizer="mailto:boss@second.example"), "REPLY")
deliver("test", "spoof@example.com", "e2e-invite Canceled: Lunch", "Mallory <mallory@example.com>", "test@example.com",
        ics("CANCEL", "lunch-e2e", 5, "Lunch", ["CN=Test User:mailto:test@example.com"], organizer="mailto:mallory@example.com"), "CANCEL")
# A matching organizer address alone cannot authorize an update.
deliver("test", "forged@example.com", "e2e-invite Canceled: Lunch", "Alice <alice@example.com>", "test@example.com",
        ics("CANCEL", "lunch-e2e", 6, "Lunch", ["CN=Test User:mailto:test@example.com"], extra="STATUS:CANCELLED"), "CANCEL", vouched=False)
run("sync", "--once")
code, out = run("calendar", "auto-apply")
check(code == 0 and "Lunch (room 4): updated in Calendar" in out and "Offsite: Bob accepted" in out, f"applied → {out!r}")
_, t = event_text("Lunch (room 4)")
check(re.search(r"PARTSTAT=ACCEPTED[^\n]*:mailto:test@example.com", t) is not None, "the update keeps your answer (same time)")
_, t = event_text("Offsite")
check(re.search(r"PARTSTAT=ACCEPTED[^\n]*:mailto:bob@example.com", t) is not None, "Bob's answer in your event")
check(event_text("Lunch (room 4)")[0] is not None, "a cancellation from someone who isn't the organizer, or whose sender the server didn't confirm, is ignored")
check(not mailpit("/messages")["messages"], "nothing sent")
deliver("test", "lun3@example.com", "e2e-invite Canceled: Lunch", "Alice <alice@example.com>", "test@example.com",
        ics("CANCEL", "lunch-e2e", 2, "Lunch", ["CN=Test User:mailto:test@example.com"], extra="STATUS:CANCELLED"), "CANCEL")
run("sync", "--once")
code, out = run("calendar", "auto-apply")
check(code == 0 and "Lunch: removed from Calendar" in out, f"the organizer's cancellation → {out!r}")
check(not mailpit("/messages")["messages"], "still nothing sent")

print("== the record of calendar mail")
code, out = run("calendar", "activity")
check(code == 0 and "out Answer: Board meeting — sent" in out, f"answers sent are recorded → {out[-1500:]!r}")
check("in  Cancellation: Lunch — applied automatically" in out, "auto-applied cancellations are recorded")
check("Invitation:" in out and "— sent [" in out, "invitations sent are recorded")

if os.environ.get("THURN_KEEP"):
    print(f"kept {home}")
else:
    shutil.rmtree(home)
print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
