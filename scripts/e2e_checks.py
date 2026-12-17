"""Test trusted authentication headers, impersonation and lookalike domains, suspicious
attachments, and the is:suspicious and is:dangerous search filters.

Usage: python3 -I -u scripts/e2e_checks.py   (requires running test servers)
"""
import imaplib, os, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CACHE, CLI as THURN
from scan_fixture import install_scanner

HOME = os.path.join(CACHE, "home-checks")
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def mail(msgid, sender, subject, extra="", body="hello", date="Mon, 01 Jun 2026 10:00:00 +0000"):
    return (f"{extra}From: {sender}\r\nTo: Test User <test@example.com>\r\nSubject: {subject}\r\nMessage-ID: <{msgid}>\r\n"
            f"Date: {date}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain\r\n\r\n{body}\r\n").encode()


OURS = "Authentication-Results: mx2.test.example; dkim=pass header.d=bank.example; dmarc=pass header.from=bank.example\r\n"
FORGED = "Authentication-Results: mx.evil.example; dkim=pass header.d=paypal.com; dmarc=pass header.from=paypal.com\r\n"
FAILED = "Authentication-Results: mx1.test.example; dkim=fail; dmarc=fail header.from=bank.example\r\n"
EXE = (b"From: Accounts <ap@supplier.example>\r\nTo: test@example.com\r\nSubject: invoice\r\nMessage-ID: <exe@x>\r\n"
       b"Date: Mon, 01 Jun 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n"
       b"--B\r\nContent-Type: text/plain\r\n\r\nsee attached\r\n--B\r\nContent-Type: application/octet-stream\r\n"
       b"Content-Disposition: attachment; filename=\"invoice.pdf.exe\"\r\n\r\nMZ\r\n--B--\r\n")

shutil.rmtree(os.path.join(CACHE, "vmail/checks"), ignore_errors=True)
time.sleep(0.3)
c = imaplib.IMAP4("127.0.0.1", 31143)
c.login("checks", "pass")
c.create("Sent")
# Seed a known recipient name and address.
c.append("Sent", "(\\Seen)", imaplib.Time2Internaldate(time.time()),
         mail("sent1@x", "Test User <test@example.com>", "plans", body="hi David").replace(b"To: Test User <test@example.com>", b"To: David Boss <david@corp.example>"))
for m in [
    mail("ok@x", "Bank <alerts@bank.example>", "statement", OURS),
    mail("forged@x", "PayPal <service@paypa1.com>", "verify now", FORGED),
    mail("failed@x", "Bank <alerts@bank.example>", "urgent", FAILED),
    mail("ceo@x", "David Boss <david.boss.ceo@personal.example>", "wire today", date="Tue, 02 Jun 2026 10:00:00 +0000"),
    EXE,
]:
    c.append("INBOX", None, imaplib.Time2Internaldate(time.time()), m)
c.logout()

shutil.rmtree(HOME, ignore_errors=True)
os.makedirs(HOME)
with open(os.path.join(HOME, "config.toml"), "w") as fh:
    fh.write('[filters]\nvirus="console"\n[[account]]\nname = "checks"\ntrusted_auth = "test.example"\n[[account.identity]]\naddress = "test@example.com"\n'
             '[account.imap]\nhost = "127.0.0.1"\nport = 31143\nsecurity = "plain"\nuser = "checks"\n'
             '[account.auth]\nmethod = "password"\npassword = "pass"\n')
os.chmod(os.path.join(HOME, "config.toml"), 0o600)
env = dict(os.environ, THURN_HOME=HOME)
subprocess.run([THURN, "sync", "--once"], env=env, capture_output=True, timeout=120)


def run(*args):
    p = subprocess.run([THURN, *args], env=env, capture_output=True, text=True, timeout=60)
    return p.stdout + p.stderr


print("1. authentication: only your server's results count")
out = run("show", "ok@x")
check("[ok]  Sender verified by your server (DMARC pass for bank.example)" in out, "your server's DMARC pass is shown")
out = run("show", "forged@x")
check("verified" not in out, "a 'pass' written by another server is ignored")
check("[BAD] This email comes from paypa1.com, which looks like paypal.com but is a different site" in out, f"lookalike domain ({[l for l in out.splitlines() if l.startswith('[')]})")
out = run("show", "failed@x")
check("[BAD] This email failed the sender check (DMARC)" in out, "DMARC failure from your server")

print("2. people and attachments")
out = run("show", "ceo@x")
check("[!]   This email from David Boss is coming from david.boss.ceo@personal.example, but their mail has come from david@corp.example in the past" in out,
      f"a colleague's name from a new address ({[l for l in out.splitlines() if l.startswith('[')]})")
out = run("show", "exe@x")
check("[BAD] The filename invoice.pdf.exe ends in .exe. The .pdf before it is part of the name." in out, "program disguised as a PDF")
check("[!]   This is the first email from anyone at supplier.example" in out, "first message from anyone at a new domain")

print("3. search the results")
hits = run("search", "is:dangerous")
check("verify now" in hits and "urgent" in hits and "invoice" in hits and "statement" not in hits, f"is:dangerous ({hits.count(chr(10))} lines)")
hits = run("search", "is:new-sender")
check("invoice" in hits and "statement" in hits and "plans" not in hits, f"is:new-sender ({hits.count(chr(10))} lines)")
hits = run("search", "is:suspicious")
check("wire today" in hits and "statement" not in hits, "is:suspicious includes the CEO fraud")

print("4. local filters (stand-ins for bogofilter and clamscan on PATH)")
import tempfile
fake = tempfile.mkdtemp(prefix="thurn-fakefilters-")
with open(os.path.join(fake, "bogofilter"), "w") as fh:
    fh.write("""#!/bin/sh
# Emulate Bogofilter’s training and classification command lines.
dir=$2; mode=$3; file=$5
case $mode in
  -T) if grep -q VIAGRA "$file"; then echo "S 0.999000"; exit 0; else echo "H 0.010000"; exit 1; fi ;;
  *) echo "$mode $(grep -m1 '^Subject:' "$file")" >> "$dir/trained.log"; exit 0 ;;
esac
""")
os.chmod(os.path.join(fake, "bogofilter"), 0o755)
os.symlink(shutil.which("grep"), os.path.join(fake, "grep"))
install_scanner(fake)
c = imaplib.IMAP4("127.0.0.1", 31143)
c.login("checks", "pass")
c.create("Junk")
now = time.time()
c.append("INBOX", None, imaplib.Time2Internaldate(now), mail("spam1@x", "Deals <d@deals.example>", "cheap pills", body="VIAGRA now"))
virus = EXE.replace(b"<exe@x>", b"<virus@x>").replace(b"Subject: invoice", b"Subject: scan me").replace(b"MZ", b"X5O!P%@AP EICAR-TEST")
c.append("INBOX", None, imaplib.Time2Internaldate(now), virus)
c.append("Junk", None, imaplib.Time2Internaldate(now), mail("junk1@x", "Spammer <s@spam.example>", "junk one", body="buy"))
c.append("INBOX", "(\\Seen)", imaplib.Time2Internaldate(now - 5 * 86400), mail("ham1@x", "Friend <f@friend.example>", "old read", body="lunch?"))
c.logout()
fenv = dict(env, PATH=fake)
subprocess.run([THURN, "sync", "--once"], env=fenv, capture_output=True, timeout=120)
out = subprocess.run([THURN, "check"], env=fenv, capture_output=True, text=True, timeout=120).stdout
check(out.startswith("filtered ") and "no active filters" not in out, f"thurn check runs the filters ({out.strip()})")
trained = open(os.path.join(HOME, "data/bogofilter/trained.log")).read() if os.path.exists(os.path.join(HOME, "data/bogofilter/trained.log")) else ""
check("-s Subject: junk one" in trained and "-n Subject: old read" in trained and "cheap pills" not in trained,
      f"trained on Junk (spam) and old read mail (ham) only: {trained.splitlines()}")
check("cheap pills" in run("search", "is:spam") and "lunch" not in run("search", "is:spam"), "is:spam")
check("scan me" in run("search", "is:virus"), "is:virus")
out = subprocess.run([THURN, "show", "virus@x"], env=fenv, capture_output=True, text=True, timeout=60).stdout
check("[BAD] Virus found: " in out and "ClamAV detected Test-Signature" in out, "virus shown with the other findings")
out = subprocess.run([THURN, "show", "spam1@x"], env=fenv, capture_output=True, text=True, timeout=60).stdout
check("[!]   Bogofilter marked this message as spam. Score: 1.00" in out, f"spam verdict shown ({[l for l in out.splitlines() if l.startswith('[')]})")
out = subprocess.run([THURN, "check"], env=dict(env, PATH=os.path.join(fake, "absent")), capture_output=True, text=True, timeout=120).stdout
check("no active filters" in out, "without the programs: nothing to do, no error")
shutil.rmtree(fake)

print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
