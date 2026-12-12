"""Test JMAP operations against Stalwart and verify changes through IMAP on the same
mailbox.

Usage: scripts/testserver.sh seed 2000 && python3 -I -u scripts/e2e_jmap.py
"""
import imaplib, json, os, re, shutil, subprocess, sys, time, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CACHE, ROOT, CLI as THURN

HOME = os.path.join(CACHE, "home-jmap")
MAIL = os.path.join(HOME, "data/mail/jtest")
EDITOR = f"python3 -I {os.path.join(ROOT, 'scripts/fake_editor.py')}"
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def thurn(*args, answer="", **edits):
    env = dict(os.environ, THURN_HOME=HOME, EDITOR=EDITOR, **{f"FAKE_{k.upper()}": v for k, v in edits.items()})
    env.pop("VISUAL", None)
    p = subprocess.run([THURN, *args], env=env, input=answer, capture_output=True, text=True, timeout=120)
    return p.stdout + p.stderr


def imap():
    m = imaplib.IMAP4("127.0.0.1", 31243)
    m.login("test", "pass")
    return m


def server_flags(m, folder, msgid):
    m.select(f'"{folder}"')
    _, d = m.uid("SEARCH", None, f'HEADER Message-ID "{msgid}"')
    uids = d[0].split()
    if not uids:
        return None
    _, d = m.uid("FETCH", uids[0], "(FLAGS)")
    return d[0].decode()


def files(folder):
    out = []
    for sub in ("cur", "new"):
        d = os.path.join(MAIL, folder, sub)
        out += [os.path.join(d, f) for f in os.listdir(d)] if os.path.isdir(d) else []
    return out


def find(folder, msgid):
    for p in files(folder):
        with open(p, "rb") as fh:
            if f"Message-ID: <{msgid}>".encode() in fh.read(3000):
                return p
    return None


def add_flag(p, letter):
    if ":2," in os.path.basename(p):
        base, info = p.rsplit(":2,", 1)
        new = base + ":2," + "".join(sorted(set(info + letter)))
    else:
        new = p.replace("/new/", "/cur/") + ":2," + letter
    os.rename(p, new)


def mailpit(path, method="GET"):
    req = urllib.request.Request("http://127.0.0.1:31080/api/v1" + path, method=method)
    with urllib.request.urlopen(req, timeout=5) as r:
        body = r.read()
    return json.loads(body) if body[:1] == b"{" else body.decode()


print("1. initial JMAP sync")
t = time.time()
out = thurn("sync", "--once")
inbox = files("INBOX")
check(len(inbox) > 1000, f"INBOX Maildir has {len(inbox)} files ({time.time() - t:.1f}s)")
check(all(",U=" in os.path.basename(p) for p in inbox), "file names carry the per-folder number")
check("#1234" in thurn("search", "unique-token-1234"), "body search")

print("2. act like mutt")
m1, m2, m3 = "m1991@example.com", "m1986@example.com", "m1981@example.com"
p1, p2, p3 = find("INBOX", m1), find("INBOX", m2), find("INBOX", m3)
check(None not in (p1, p2, p3), "found the three test messages")
add_flag(p1, "F")
os.remove(p2)
shutil.copy(p3, os.path.join(MAIL, "Studio/cur/1701.M1P1.laptop:2,S"))
os.remove(p3)
with open(os.path.join(MAIL, "Drafts/new/1702.M2P1.laptop"), "w") as fh:
    fh.write("From: test@example.com\r\nTo: x@example.org\r\nSubject: draft from mutt\r\n"
             "Message-ID: <draft-jmap@example.com>\r\n\r\nhello\r\n")
thurn("sync", "--once")
m = imap()
check("\\Flagged" in (server_flags(m, "INBOX", m1) or ""), "flag set in Maildir reached the server")
trash = [f for f in ("Deleted Items", "Trash") if server_flags(m, f, m2)]
check(server_flags(m, "INBOX", m2) is None and trash, f"deleted file → server trash ({trash})")
check(server_flags(m, "INBOX", m3) is None and server_flags(m, "Studio", m3) is not None, "moved file → server Studio")
check(server_flags(m, "Drafts", "draft-jmap@example.com") is not None, "new draft uploaded to Drafts")
check(len([p for p in files("Studio") if "1701.M1P1.laptop" in p]) == 1, "moved file adopted, not downloaded twice")
check(len([p for p in files("Drafts") if "draft from mutt" in open(p).read()]) == 1, "draft adopted, not downloaded twice")

print("3. server-side change comes back as a rename")
m.select("INBOX")
_, d = m.uid("SEARCH", None, 'HEADER Message-ID "m1971@example.com"')
m.uid("STORE", d[0].split()[0], "+FLAGS", "(\\Flagged)")
t = time.time()
thurn("sync", "--once")
p = find("INBOX", "m1971@example.com")
check(p is not None and re.search(r":2,\w*F", p) is not None, f"server flag → file renamed ({time.time() - t:.2f}s incremental)")

print("4. lose the index: rebuild without downloading")
os.remove(os.path.join(HOME, "data/thurn.db"))
out = thurn("sync", "--once")
check("downloading" not in out, "no re-download after rebuild")
check("#1234" in thurn("search", "unique-token-1234"), "search works after rebuild")

print("5. live: EventSource push and the Maildir watcher")
env = dict(os.environ, THURN_HOME=HOME)
proc = subprocess.Popen([THURN, "sync"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
time.sleep(3)
m.append("INBOX", None, imaplib.Time2Internaldate(time.time()),
         b"From: Push <p@example.org>\r\nTo: test@example.com\r\nSubject: pushed-jmap\r\nMessage-ID: <push-jmap@example.org>\r\n\r\nhi\r\n")
t, got = time.time(), None
while time.time() - t < 10 and not got:
    time.sleep(0.2)
    got = find("INBOX", "push-jmap@example.org")
check(got is not None, f"new server mail arrived via push in {time.time() - t:.1f}s")
p = find("INBOX", "m1961@example.com")
add_flag(p, "F")
ok = False
for _ in range(40):
    time.sleep(0.2)
    if "\\Flagged" in (server_flags(m, "INBOX", "m1961@example.com") or ""):
        ok = True
        break
proc.terminate()
check(ok, "local rename reached the server within 8s")

print("6. send via JMAP submission")
mailpit("/messages", "DELETE")
out = thurn("reply", m1, answer="y\n", body="Thanks via JMAP.\n", to="carol@example.org", bcc="secret@example.org")
check("sent to 2 recipients" in out, f"reply sent ({out.strip().splitlines()[-2] if out.strip() else out!r})")
deadline = time.monotonic() + 15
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

print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
