"""Test JMAP operations against Stalwart and verify changes through IMAP on the same
mailbox.

Usage: scripts/testserver.sh seed 2000 && python3 -I -u scripts/e2e_jmap.py
"""
import imaplib, os, re, shutil, subprocess, sys, time

from functools import partial

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_lib as lib
from e2e_lib import Checks, STALWART_IMAP, add_flag, compose, files, find, imap, server_flags, profile_env
from test_paths import CACHE, CLI as THURN

HOME = os.path.join(CACHE, "home-jmap")
MAIL = os.path.join(HOME, "data/mail/jtest")
check = Checks()
mailpit = partial(lib.mailpit, timeout=5)


def thurn(*args, answer="", **edits):
    return compose(HOME, *args, answer=answer, timeout=120, **edits)


print("1. initial JMAP sync")
t = time.time()
out = thurn("sync", "--once")
inbox = files(MAIL, "INBOX")
check(len(inbox) > 1000, f"INBOX Maildir has {len(inbox)} files ({time.time() - t:.1f}s)")
check(all(",U=" in os.path.basename(p) for p in inbox), "file names carry the per-folder number")
check("#1234" in thurn("search", "unique-token-1234"), "body search")

print("2. act like mutt")
m1, m2, m3 = "m1991@example.com", "m1986@example.com", "m1981@example.com"
p1, p2, p3 = find(MAIL, "INBOX", m1), find(MAIL, "INBOX", m2), find(MAIL, "INBOX", m3)
check(None not in (p1, p2, p3), "found the three test messages")
add_flag(p1, "F")
os.remove(p2)
shutil.copy(p3, os.path.join(MAIL, "Studio/cur/1701.M1P1.laptop:2,S"))
os.remove(p3)
with open(os.path.join(MAIL, "Drafts/new/1702.M2P1.laptop"), "w") as fh:
    fh.write("From: test@example.com\r\nTo: x@example.org\r\nSubject: draft from mutt\r\n"
             "Message-ID: <draft-jmap@example.com>\r\n\r\nhello\r\n")
thurn("sync", "--once")
m = imap(STALWART_IMAP)
check("\\Flagged" in (server_flags(m, "INBOX", m1) or ""), "flag set in Maildir reached the server")
trash = [f for f in ("Deleted Items", "Trash") if server_flags(m, f, m2)]
check(server_flags(m, "INBOX", m2) is None and trash, f"deleted file → server trash ({trash})")
check(server_flags(m, "INBOX", m3) is None and server_flags(m, "Studio", m3) is not None, "moved file → server Studio")
check(server_flags(m, "Drafts", "draft-jmap@example.com") is not None, "new draft uploaded to Drafts")
check(len([p for p in files(MAIL, "Studio") if "1701.M1P1.laptop" in p]) == 1, "moved file adopted, not downloaded twice")
check(len([p for p in files(MAIL, "Drafts") if "draft from mutt" in open(p).read()]) == 1, "draft adopted, not downloaded twice")

print("3. server-side change comes back as a rename")
m.select("INBOX")
_, d = m.uid("SEARCH", None, 'HEADER Message-ID "m1971@example.com"')
m.uid("STORE", d[0].split()[0], "+FLAGS", "(\\Flagged)")
t = time.time()
thurn("sync", "--once")
p = find(MAIL, "INBOX", "m1971@example.com")
check(p is not None and re.search(r":2,\w*F", p) is not None, f"server flag → file renamed ({time.time() - t:.2f}s incremental)")

print("4. lose the index: rebuild without downloading")
os.remove(os.path.join(HOME, "data/thurn.db"))
out = thurn("sync", "--once")
check("downloading" not in out, "no re-download after rebuild")
check("#1234" in thurn("search", "unique-token-1234"), "search works after rebuild")

print("5. live: EventSource push and the Maildir watcher")
env = profile_env(HOME)
proc = lib.sync_daemon(THURN, env)


def pushed(msgid, secs):
    m.append("INBOX", None, imaplib.Time2Internaldate(time.time()),
             f"From: Push <p@example.org>\r\nTo: test@example.com\r\nSubject: pushed-jmap\r\nMessage-ID: <{msgid}>\r\n\r\nhi\r\n".encode())
    t = time.time()
    while time.time() - t < lib.scaled(secs):
        time.sleep(0.2)
        if find(MAIL, "INBOX", msgid):
            return True


# Push stream connects beside first check, with no signal. Probe until one arrives (poll is 1m).
probe = 0
while not pushed(f"push-probe-{probe}-{time.time()}@example.org", 3) and probe < 10:
    probe += 1
t = time.time()
got = pushed("push-jmap@example.org", 10)
check(got, f"new server mail arrived via push in {time.time() - t:.1f}s")
p = find(MAIL, "INBOX", "m1961@example.com")
add_flag(p, "F")
t, ok = time.time(), False
while not ok and time.time() - t < lib.scaled(8):
    time.sleep(0.2)
    ok = "\\Flagged" in (server_flags(m, "INBOX", "m1961@example.com") or "")
proc.terminate()
check(ok, f"local rename reached the server in {time.time() - t:.1f}s")

print("6. send via JMAP submission")
mailpit("/messages", "DELETE")
out = thurn("reply", m1, answer="y\n", body="Thanks via JMAP.\n", to="carol@example.org", bcc="secret@example.org")
check("sent to 2 recipients" in out, f"reply sent ({out.strip().splitlines()[-2] if out.strip() else out!r})")
deadline = time.monotonic() + lib.scaled(15)
msgs = mailpit("/messages")["messages"]
while not msgs and time.monotonic() < deadline:
    time.sleep(0.25)
    msgs = mailpit("/messages")["messages"]
check(len(msgs) == 1 and msgs[0]["From"]["Address"] == "test@example.com", "relayed by the server")
raw = mailpit(f"/message/{msgs[0]['ID']}/raw") if msgs else ""
check(bool(raw) and "secret@example.org" not in raw.split("\r\nFrom: ", 1)[-1], "no Bcc header in what was sent")
thurn("sync", "--once")
m.select('"Sent Items"')
_, d = m.uid("SEARCH", None, 'HEADER Bcc "secret@example.org"')
check(len(d[0].split()) == 1, "Sent copy (with Bcc) filed once in Sent Items")
check("\\Answered" in (server_flags(m, "INBOX", m1) or ""), "original flagged Answered")
_, d = m.select('"Drafts"')
_, d = m.uid("SEARCH", None, 'SUBJECT "Thanks via JMAP"')
check(not d[0].split(), "temporary submission draft removed")

check.finish()
