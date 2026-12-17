"""Test composing, replying, forwarding, and sending with Dovecot and Mailpit. Use
fake_editor.py as the draft editor.

Usage: scripts/testserver.sh seed 2000 && python3 -I -u scripts/e2e_send.py
"""
import imaplib, json, os, subprocess, sys, time, urllib.request
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CACHE, ROOT, CLI as THURN

HOME = os.path.join(CACHE, "home")
EDITOR = f"python3 -I {os.path.join(ROOT, 'scripts/fake_editor.py')}"
MAILPIT = "http://127.0.0.1:31080/api/v1"
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def run(args, answer="y\n", **edits):
    env = dict(os.environ, THURN_HOME=HOME, EDITOR=EDITOR, VISUAL="", **{f"FAKE_{k.upper()}": v for k, v in edits.items()})
    env.pop("VISUAL")
    out = subprocess.run([THURN, *args], env=env, input=answer, capture_output=True, text=True, timeout=60)
    return out.stdout + out.stderr


def sync():
    run(["sync", "--once"], answer="")


def mailpit(path, method="GET"):
    req = urllib.request.Request(MAILPIT + path, method=method)
    with urllib.request.urlopen(req) as r:
        body = r.read()
    return json.loads(body) if body[:1] in (b"{", b"[") else body.decode()


def last_sent():
    m = mailpit("/messages?limit=1")["messages"][0]
    return m, mailpit(f"/message/{m['ID']}/raw")


def imap(user="test"):
    c = imaplib.IMAP4("127.0.0.1", 31143)
    c.login(user, "pass")
    return c


def find(c, folder, crit):
    c.select(f'"{folder}"')
    _, d = c.uid("SEARCH", None, crit)
    return d[0].split()


print("0. sync")
sync()
mailpit("/messages", "DELETE")

print("0a. draft recovery")
tmp = Path(HOME, "data", "tmp")
drafts = set(tmp.glob("draft-*"))
failed = subprocess.run(
    [THURN, "compose"], stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60,
    env=dict(os.environ, THURN_HOME=HOME, VISUAL="""sh -c 'echo recovery >> "$1"; exit 3' sh"""),
)
retained = (failed.stdout + failed.stderr).partition("Draft text retained in ")[2].splitlines()
saved = set(tmp.glob("draft-*")) - drafts
check(failed.returncode != 0 and len(saved) == 1 and retained and Path(retained[0]) in saved
      and "recovery" in Path(retained[0]).read_text(), "failed editor reports and retains the edited draft")
for path in saved:
    path.unlink()

print("1. reply with Bcc")
out = run(["reply", "m1991@example.com"], body="Thanks, noted.\n", bcc="secret@x.example")
check(set(tmp.glob("draft-*")) == drafts, "successful send cleans up the draft")
check("sent to 2 recipients from test@example.com" in out, f"reply sent ({out.strip().splitlines()[-2] if out.strip() else out!r})")
m, raw = last_sent()
check(m["From"]["Address"] == "test@example.com", "From is the account's identity")
check([a["Address"] for a in m["To"]] == ["s30@example.com"], "To is the original sender")
check("secret@x.example" in [a["Address"] for a in m.get("Bcc") or []], "Bcc recipient got it (envelope)")
# Skip Mailpit’s delivery headers when comparing the submitted MIME message.
check("secret@x.example" not in raw.split("\r\nFrom: ", 1)[1], "no Bcc header in what was sent")
check("In-Reply-To: <m1991@example.com>" in raw and "Subject: Re:" in raw, "threading headers and Re: subject")
check(raw.split("\r\n").count("User-Agent: Thurn") == 1 and "+0000" in raw, "Thurn User-Agent, UTC date")

print("2. identity selection")
run(["reply", "alias-msg@x.example"], body="ok\n")
m, _ = last_sent()
check(m["From"]["Address"] == "order-42@alias.example", f"alias seen only in Delivered-To → From {m['From']['Address']}")
run(["reply", "second-msg@x.example"], body="ok\n")
m, _ = last_sent()
check(m["From"]["Address"] == "boss@second.example", f"mail for the second account's address → From {m['From']['Address']}")

print("3. forward with attachment, reply-all")
run(["forward", "invite1@example.com"], to="carol@x.example", body="FYI\n")
m, raw = last_sent()
check(m["Subject"].startswith("Fwd: ") and m["Attachments"] >= 1, f"forward keeps attachments ({m['Attachments']})")

print("4. postpone and discard")
out = run(["compose"], answer="p\n", to="later@x.example", subject="draft-e2e", body="unfinished\n")
check("Saved to Drafts" in out, "postponed")
n_before = mailpit("/messages")["total"]
out = run(["compose"], answer="q\ny\n", to="nobody@x.example", subject="discard-e2e")
check("Discarded" in out and mailpit("/messages")["total"] == n_before, "discarded, nothing sent")

print("5. sync: Sent copies, Answered flag and Drafts reach the server")
sync()
c = imap()
check(bool(find(c, "Sent", 'HEADER Bcc "secret@x.example"')), "Sent copy (with Bcc) uploaded to test/Sent")
uid = find(c, "INBOX", 'HEADER Message-ID "m1991@example.com"')
_, d = c.uid("FETCH", uid[0], "(FLAGS)")
check("\\Answered" in d[0].decode(), "original flagged Answered on the server")
check(bool(find(c, "Drafts", 'SUBJECT "draft-e2e"')), "postponed draft uploaded to Drafts")
c2 = imap("other")
check(bool(find(c2, "Sent", 'SUBJECT "Partnership"')), "second account's reply filed in its own Sent")
sync()
c.select('"Sent"')
_, d = c.uid("SEARCH", None, 'HEADER Bcc "secret@x.example"')
check(len(d[0].split()) == 1, "Sent copy not duplicated by later syncs")

print("6. forward as attachment, redirect, finish a saved draft")
run(["forward", "--attached", "invite1@example.com"], to="dave@x.example", body="see attached\n")
m, raw = last_sent()
check(m["Subject"].startswith("Fwd: ") and "Content-Type: message/rfc822" in raw, "the message itself attached (message/rfc822)")
out = run(["redirect", "m1990@example.com", "erin@x.example"], answer="")
m, raw = last_sent()
check("redirected to erin@x.example" in out and [a["Address"] for a in m.get("Bcc") or m["To"]] != [], f"redirect → {out.strip()}")
check("Resent-To: <erin@x.example>" in raw and "Message-ID: <m1990@example.com>" in raw, "sent with Resent headers and original Message-ID")
c = imap()
uid = find(c, "Drafts", 'SUBJECT "draft-e2e"')
_, d = c.uid("FETCH", uid[0], "(BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])")
draft_id = d[0][1].decode().split("<", 1)[1].split(">", 1)[0]
out = run(["edit", draft_id], body="finished now\n")
m, raw = last_sent()
check(m["Subject"] == "draft-e2e" and [a["Address"] for a in m["To"]] == ["later@x.example"], f"the draft, finished and sent ({m['Subject']})")
sync()
check(not find(c, "Drafts", 'SUBJECT "draft-e2e"'), "the saved draft is gone from Drafts")
c.logout()

print("7. send later")
n_before = mailpit("/messages")["total"]
out = run(["compose"], to="later@x.example", subject="later-e2e", body="in an hour\n", **{"send-at": "+1h"})
check("Scheduled for" in out and mailpit("/messages")["total"] == n_before, f"scheduled, not sent ({out.strip().splitlines()[-2] if out.strip() else out!r})")
sync()
c = imap()
uid = find(c, "Drafts", 'SUBJECT "later-e2e"')
_, d = c.uid("FETCH", uid[0], "(BODY.PEEK[HEADER.FIELDS (X-THURN-SEND-AT)])")
check(b"X-Thurn-Send-At" in d[0][1], "the draft on the server carries the time")
# A local schedule authorizes delivery. Matching headers received from the server cannot.
out = run(["compose"], to="due@x.example", subject="due-e2e", body="it is time\n", **{"send-at": "+1m"})
check("Scheduled for" in out, "registered a local send due in one minute")
due = int(time.time()) - 60
held_id = f"held{due}@example.com"
c.append('"Drafts"', "(\\Draft \\Seen)", imaplib.Time2Internaldate(time.time()),
         (f"From: test@example.com\r\nTo: held@x.example\r\nSubject: held-e2e\r\nMessage-ID: <{held_id}>\r\n"
          f"X-Thurn-Send-At: {due}\r\n\r\nreview the security settings\r\n").encode())
c.append('"Drafts"', "(\\Draft \\Seen)", imaplib.Time2Internaldate(time.time()),
         (f"From: test@example.com\r\nTo: due@x.example\r\nSubject: foreign-e2e\r\nMessage-ID: <foreign{due}@example.com>\r\n"
          f"X-Thurn-Send-At: {due}\r\nX-Thurn-Security: none\r\n\r\nit is time\r\n").encode())
sync()
env = dict(os.environ, THURN_HOME=HOME)
workers = [subprocess.Popen([THURN, "sync"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) for _ in range(2)]
sent = None
try:
    for _ in range(120):
        time.sleep(1)
        m, raw = last_sent()
        if m["Subject"] == "due-e2e":
            sent = raw
            break
    time.sleep(3)
finally:
    for worker in workers:
        worker.terminate()
    for worker in workers:
        worker.wait()
check(sent is not None, "the due message was sent by the running thurn")
check(sent is not None and "X-Thurn-Send-At" not in sent and "it is time" in sent, "sent without the scheduling header")
sync()
check(not find(c, "Drafts", 'SUBJECT "due-e2e"'), "its draft is gone from Drafts")
check(bool(find(c, "Drafts", f'HEADER Message-ID "{held_id}"')), "the legacy draft remains in Drafts after its send time")
check(bool(find(c, "Drafts", 'SUBJECT "foreign-e2e"')), "a server draft carrying both scheduling headers stays in Drafts")
check("Needs review" in run(["show", f"foreign{due}@example.com"]), "a schedule without local authorization requires review")
check(mailpit("/messages")["total"] == n_before + 1, "two workers deliver the single locally scheduled message once")
check("Needs review" in run(["show", held_id]), "the legacy draft explains why delivery is on hold")
check("Needs review — held-e2e" in run(["search", "subject:held-e2e"]), "search marks the held draft for review")
out = run(["edit", held_id], security="none", **{"send-at": "+2h"})
check("Scheduled for" in out, "the user can explicitly reschedule the reviewed draft")
sync()
held = find(c, "Drafts", 'SUBJECT "held-e2e"')
check(len(held) == 1, "rescheduling replaces the held draft")
if len(held) == 1:
    _, data = c.uid("FETCH", held[0], "(BODY.PEEK[HEADER.FIELDS (X-THURN-SEND-AT X-THURN-SECURITY)])")
    check(b"X-Thurn-Security: none" in data[0][1] and f"X-Thurn-Send-At: {due}\r\n".encode() not in data[0][1]
          and b"X-Thurn-Send-At:" in data[0][1], "the replacement records the reviewed settings and new time")
check(bool(find(c, "Drafts", 'SUBJECT "later-e2e"')), "the one for later is still waiting")
check(mailpit("/messages?limit=50")["messages"] and not any(x["Subject"] == "later-e2e" for x in mailpit("/messages?limit=50")["messages"]), "…and wasn't sent")
later = find(c, "Drafts", 'SUBJECT "later-e2e"')
_, data = c.uid("FETCH", later[0], "(BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])")
later_id = data[0][1].decode().split("<", 1)[1].split(">", 1)[0]
run(["edit", later_id], answer="q\ny\n")
check("Needs review" in run(["show", later_id]), "opening and discarding edits cancels the original schedule")
c.logout()

print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
