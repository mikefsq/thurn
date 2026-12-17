"""Simulate a malformed Exchange BODYSTRUCTURE response with a Dovecot proxy. An empty
multipart with size -1 must allow header sync and subsequent body retrieval.

Usage: python3 -I -u scripts/e2e_quirks.py   (requires running test servers)
"""
import asyncio, glob, imaplib, os, re, shutil, subprocess, sys, threading, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CACHE, CLI as THURN

HOME = os.path.join(CACHE, "home-quirks")
PROXY_PORT = 31144
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


BROKEN = re.compile(rb'\("application" "x-thurn-broken" [^\n]*?"[^"]*" \d+ NIL NIL NIL NIL\)', re.I)
EXCHANGE = b'("multipart" "parallel" ("boundary" "----NextPart_1623449011576.0004288999") NIL NIL "7BIT" -1 NIL NIL NIL NIL)'


async def pipe(reader, writer, rewrite):
    try:
        while data := await reader.readline():
            writer.write(rewrite(data))
            await writer.drain()
    except (ConnectionError, asyncio.IncompleteReadError):
        pass
    finally:
        writer.close()


def from_server(line):
    line = line.replace(b"COMPRESS=DEFLATE", b"X-NO-COMPRESS")  # The proxy edits plaintext IMAP responses.
    if b"BODYSTRUCTURE" in line:
        line = BROKEN.sub(EXCHANGE, line)
    return line


async def handle(cr, cw):
    sr, sw = await asyncio.open_connection("127.0.0.1", 31143)
    await asyncio.gather(pipe(sr, cw, from_server), pipe(cr, sw, lambda d: d))


def run_proxy(loop):
    asyncio.set_event_loop(loop)
    loop.run_until_complete(asyncio.start_server(handle, "127.0.0.1", PROXY_PORT))
    loop.run_forever()


threading.Thread(target=run_proxy, args=(asyncio.new_event_loop(),), daemon=True).start()
time.sleep(0.3)

shutil.rmtree(os.path.join(CACHE, "vmail/quirk"), ignore_errors=True)
time.sleep(0.3)
c = imaplib.IMAP4("127.0.0.1", 31143)
c.login("quirk", "pass")
for i in range(1, 121):
    if i == 60:
        body = (b"Content-Type: application/x-thurn-broken\r\n\r\nodd one\r\n")
    else:
        body = b"Content-Type: text/plain\r\n\r\nplain unique-q" + str(i).encode() + b"\r\n"
    msg = (f"From: S{i} <s{i}@example.com>\r\nTo: quirk@example.com\r\nSubject: q {i}\r\n"
           f"Message-ID: <q{i}@example.com>\r\nDate: Mon, 01 Jun 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\n").encode() + body
    c.append("INBOX", None, imaplib.Time2Internaldate(time.time()), msg)
c.logout()

shutil.rmtree(HOME, ignore_errors=True)
os.makedirs(HOME)
with open(os.path.join(HOME, "config.toml"), "w") as fh:
    fh.write(f'''[[account]]
name = "quirk"
[[account.identity]]
address = "quirk@example.com"
[account.imap]
host = "127.0.0.1"
port = {PROXY_PORT}
security = "plain"
user = "quirk"
[account.auth]
method = "password"
password = "pass"
[account.sync]
bodies = "all"
attachments = "none"
''')
os.chmod(os.path.join(HOME, "config.toml"), 0o600)
env = dict(os.environ, THURN_HOME=HOME)


def run(*args):
    p = subprocess.run([THURN, *args], env=env, capture_output=True, text=True, timeout=180)
    return p.returncode, p.stdout + p.stderr


print("1. Exchange's unreadable BODYSTRUCTURE (header chunk with one bad message)")
code, out = run("sync", "--once")
log = open(os.path.join(HOME, "data/thurn.log")).read()
check("retrying in pieces" in log and "without their structure" in log, "bad chunk retried in pieces, bad piece without structure")
code, out = run("search", "q")
check(len([l for l in out.splitlines() if l.strip()]) == 120, f"all 120 headers are in ({len(out.splitlines())})")
files = [p for p in glob.glob(os.path.join(HOME, "data/mail/quirk/INBOX/*/*"))]
odd = [p for p in files if b"odd one" in open(p, "rb").read()]
check(len(files) == 120 and odd, f"all bodies downloaded, the odd one whole ({len(files)} files)")
check("UID 60: structure unreadable" in log and log.count("downloading it whole") == 1,
      "only the bad message is downloaded whole (the rest still leave attachments on the server)")
check("Unreadable IMAP response [reference " in log and "* 60 FETCH" not in log and "NextPart_1623449011576" not in log,
      "IMAP diagnostics retain a reference without the server response")
code, out = run("search", "unique-q61")
check("q 61" in out, "messages after the bad one are searchable")

print("2. second sync is quiet")
before = len(open(os.path.join(HOME, "data/thurn.log")).read())
code, out = run("sync", "--once")
after = open(os.path.join(HOME, "data/thurn.log")).read()[before:]
check("ERROR" not in after and "WARN" not in after, "no errors or warnings once synced")

print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
