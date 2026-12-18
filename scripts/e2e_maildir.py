"""Simulate an external Maildir client changing flags, moving and deleting messages, and
creating drafts. Verify Dovecot state after sync, index rebuilds without repeat
downloads, and live file notifications.

Usage: python3 -I scripts/e2e_maildir.py   (after scripts/testserver.sh seed)
"""
import os, re, shutil, sqlite3, subprocess, sys, time
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from e2e_lib import Checks, add_flag, files, find, imap, server_flags
from test_paths import CACHE, CLI as THURN

HOME = os.path.join(CACHE, "home")
MAIL = os.path.join(HOME, "data/mail/test")
ENV = dict(os.environ, THURN_HOME=HOME)
check = Checks()


def sync():
    t = time.time()
    out = subprocess.run([THURN, "sync", "--once"], env=ENV, capture_output=True, text=True, timeout=60)
    if out.stderr.strip():
        print(out.stderr.strip())
    return out.stdout, time.time() - t


print("1. initial sync")
out, secs = sync()
inbox = files(MAIL, "INBOX")
check(len(inbox) > 3000, f"INBOX Maildir has {len(inbox)} files ({secs:.1f}s)")
check(all(re.search(r"\.thurn,U=\d+", os.path.basename(p)) for p in inbox), "thurn file names carry the UID")

print("2. act like mutt")
m1, m2, m3 = "m4991@example.com", "m4986@example.com", "m4981@example.com"
p1, p2, p3 = find(MAIL, "INBOX", m1, limit=2000), find(MAIL, "INBOX", m2, limit=2000), find(MAIL, "INBOX", m3, limit=2000)
check(None not in (p1, p2, p3), "found the three test messages")
add_flag(p1, "F")
os.remove(p2)
config_file = Path(HOME) / "config.toml"
original = config_file.read_text()
try:
    config_file.write_text(original.replace("[account.sync]", '[account.folders]\ntrash = "Unavailable test trash"\n[account.sync]', 1))
    sync()
    m = imap()
    check(server_flags(m, "INBOX", m2) is not None, "missing Trash leaves the original on the server")
    m.logout()
finally:
    config_file.write_text(original)
shutil.copy(p3, os.path.join(MAIL, "Studio/cur/1701.M1P1.laptop:2,S"))
os.remove(p3)
with open(os.path.join(MAIL, "Drafts/new/1702.M2P1.laptop"), "w") as fh:
    fh.write("From: test@example.com\r\nTo: x@example.com\r\nSubject: draft from mutt\r\n"
             "Message-ID: <draft-e2e@example.com>\r\n\r\nhello\r\n")
out, secs = sync()
print("   " + "\n   ".join(l for l in out.splitlines() if "local" in l or "uploaded" in l))

m = imap()
check("\\Flagged" in (server_flags(m, "INBOX", m1) or ""), "flag set in Maildir reached the server")
check(server_flags(m, "INBOX", m2) is None and server_flags(m, "Trash", m2) is not None, "deleted file → server Trash")
check(server_flags(m, "INBOX", m3) is None and server_flags(m, "Studio", m3) is not None, "moved file → server Studio")
check(server_flags(m, "Drafts", "draft-e2e@example.com") is not None, "new draft uploaded to Drafts")
check(len([p for p in files(MAIL, "Studio") if "1701.M1P1.laptop" in p]) == 1, "moved file adopted, not downloaded twice")
check(len([p for p in files(MAIL, "Drafts") if "draft" in open(p).read()]) == 1, "draft adopted, not downloaded twice")

# Reset the local UID epoch, then scan twice to expose accidental reuploads.
m.select("Drafts")
draft_search = 'HEADER Message-ID "draft-e2e@example.com"'
before = m.uid("SEARCH", None, draft_search)[1][0].split()
with sqlite3.connect(os.path.join(HOME, "data/thurn.db")) as db:
    db.execute("UPDATE folders SET uidvalidity = uidvalidity + 1 WHERE name = 'Drafts' AND account = 'test'")
sync()
sync()
m.select("Drafts")
after = m.uid("SEARCH", None, draft_search)[1][0].split()
check(before and before == after, "UIDVALIDITY reset relinks the adopted draft without another upload")

print("3. server-side change comes back as a rename")
m.select("INBOX")
_, data = m.uid("SEARCH", None, 'HEADER Message-ID "m4971@example.com"')
m.uid("STORE", data[0].split()[0], "+FLAGS", "(\\Flagged)")
sync()
p = find(MAIL, "INBOX", "m4971@example.com", limit=2000)
check(p is not None and re.search(r":2,\w*F", p) is not None, "server flag → Maildir file renamed with F")

print("4. lose the index: rebuild without downloading")
os.remove(os.path.join(HOME, "data/thurn.db"))
out, secs = sync()
downloads = [l for l in out.splitlines() if "downloading" in l]
check(not downloads, f"no re-download after rebuild ({secs:.1f}s) {downloads}")
s = subprocess.run([THURN, "search", "unique-token-4321"], env=ENV, capture_output=True, text=True).stdout
check("#4321" in s, "body search works after rebuild")

print("5. live: watcher pushes a mutt change while thurn runs")
proc = subprocess.Popen([THURN, "sync"], env=ENV, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
time.sleep(3)
p = find(MAIL, "INBOX", "m4961@example.com", limit=2000)
add_flag(p, "F")
ok = False
for _ in range(30):
    time.sleep(0.2)
    if "\\Flagged" in (server_flags(m, "INBOX", "m4961@example.com") or ""):
        ok = True
        break
proc.terminate()
check(ok, "flag reached the server within 6s of the rename")

check.finish()
