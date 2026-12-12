"""Test sender, attachment, substring, and filter queries, including server searches for
messages without local bodies.

Usage: python3 -I -u scripts/e2e_search.py   (requires running test servers)
"""
import os, shutil, subprocess, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CACHE, ROOT, CLI as THURN

HOME = os.path.join(CACHE, "home-search")
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def thurn(home, *args):
    p = subprocess.run([THURN, *args], env=dict(os.environ, THURN_HOME=home), capture_output=True, text=True, timeout=120)
    return p.returncode, (p.stdout + p.stderr).strip()


def hits(home, *query):
    code, out = thurn(home, "search", *query)
    return [l for l in out.splitlines() if l.strip()] if code == 0 else [f"ERROR {out}"]


shutil.rmtree(os.path.join(CACHE, "vmail/srch"), ignore_errors=True)
subprocess.run(["python3", "-I", os.path.join(ROOT, "scripts/seed_maildir.py"), os.path.join(CACHE, "vmail/srch/mail"), "300", "20"],
               check=True, capture_output=True)
# Subscribe the fixture folders so the default folder view includes them.
for box in subprocess.run(["docker", "exec", "thurn-dovecot", "doveadm", "mailbox", "list", "-u", "srch"], capture_output=True, text=True).stdout.split():
    subprocess.run(["docker", "exec", "thurn-dovecot", "doveadm", "mailbox", "subscribe", "-u", "srch", box], capture_output=True)
shutil.rmtree(HOME, ignore_errors=True)
os.makedirs(HOME)
with open(os.path.join(HOME, "config.toml"), "w") as fh:
    fh.write('''[[account]]
name = "srch"
[[account.identity]]
address = "srch@example.com"
[account.imap]
host = "127.0.0.1"
port = 31143
security = "plain"
user = "srch"
[account.auth]
method = "password"
password = "pass"
[account.sync]
bodies = "none"
''')
os.chmod(os.path.join(HOME, "config.toml"), 0o600)
thurn(HOME, "sync", "--once")

print("1. senders, attachment names, substrings")
h = hits(HOME, "from:s7@example")
check(h and all("Sender 7 " in l for l in h), f"from: matches the address, not only the name ({len(h)} hits)")
h = hits(HOME, 'from:"ender 7"')
check(h and all("Sender 7 " in l for l in h), "from: substring of the name")
h = hits(HOME, "filename:r3.pdf")
check(len(h) == 1 and "#3 " in h[0], f"filename: finds the attachment by name, before any body is downloaded ({len(h)})")
h = hits(HOME, "filename:r3")
check(len(h) > 1, f"filename: substring (r3, r30, r33 …: {len(h)})")
h = hits(HOME, "has:attachment")
check(len(h) == 100, f"has:attachment = every third message ({len(h)})")

print("2. filters")
check(len(hits(HOME, "is:unread")) == 51, f"is:unread ({len(hits(HOME, 'is:unread'))})")
h = hits(HOME, "in:studio")
check(h and all("srch/Studio" in l for l in h), f"in:studio ({len(h)})")
check(hits(HOME, "before:2000") == [], "before:2000 finds nothing")
# Of the 50 unread fixtures, 16 have attachments.
check(len(hits(HOME, "has:attachment is:unread")) == 16, f"filters combine ({len(hits(HOME, 'has:attachment is:unread'))})")
check(hits(HOME, "is:bogus")[0].startswith("ERROR"), "unknown filter is an error, not an empty result")

print("3. asking the server (bodies not downloaded)")
check(hits(HOME, "unique-token-150") == [], "body word not found locally (no bodies)")
h = hits(HOME, "--server", "unique-token-150")
check(len(h) == 1 and "#150" in h[0], f"--server finds it ({h})")
h = hits(HOME, "--server", "unique-token-150", "is:read")
check(len(h) == 1, "server hits still pass local filters")

print("4. JMAP server search (Stalwart)")
jh = os.path.join(CACHE, "home-jmap")
thurn(jh, "sync", "--once")
h = hits(jh, "--server", "unique-token-1234")
check(len(h) == 1 and "#1234" in h[0], f"JMAP --server ({h})")

code, folders = thurn(HOME, "folder", "list", "srch")
check(code == 0 and "srch/INBOX" in folders and " unread / " in folders, "browse indexed folders offline")
records = hits(HOME, "--ids", "filename:r3.pdf")
if len(records) == 1 and records[0].split()[0].isdigit():
    code, record = thurn(HOME, "show", "--record", "--local-id", records[0].split()[0])
    check(code == 0 and "Folder: srch/" in record and "Body cached: false" in record, "inspect the header-only index record before fetching")
    code, message = thurn(HOME, "show", "--local-id", records[0].split()[0])
    check(code == 0 and "Subject:" in message and "#3" in message, "open the exact local search result")
else:
    check(False, "search returns a local record identifier")

print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
