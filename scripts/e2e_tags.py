"""Verify bidirectional tag sync on Dovecot and Stalwart using IMAP to inspect server
keywords.

Usage: python3 -I -u scripts/e2e_tags.py
"""
import imaplib, os, subprocess, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CACHE, CLI as THURN

failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def run(home, *args):
    p = subprocess.run([THURN, *args], env=dict(os.environ, THURN_HOME=home), capture_output=True, text=True,
                       stdin=subprocess.DEVNULL, timeout=180)
    return p.returncode, (p.stdout + p.stderr).strip()


def server_flags(port, msgid):
    m = imaplib.IMAP4("127.0.0.1", port)
    m.login("test", "pass")
    m.select("INBOX")
    _, d = m.uid("SEARCH", None, f'HEADER Message-ID "{msgid}"')
    uid = d[0].split()[0]
    _, f = m.uid("FETCH", uid, "(FLAGS)")
    m.logout()
    return f[0].decode(), uid


def server_store(port, uid, op, kw):
    m = imaplib.IMAP4("127.0.0.1", port)
    m.login("test", "pass")
    m.select("INBOX")
    m.uid("STORE", uid, op, f"({kw})")
    m.logout()


def suite(label, home, port, msgid):
    print(f"== {label}")
    run(home, "sync", "--once")
    run(home, "tag", msgid, "-Important", "-Work", "-Personal", "-To Do", "-Later")
    run(home, "sync", "--once")
    code, out = run(home, "tag", msgid, "+Work", "+Later")
    check(code == 0 and out == "tags: $label2 $label5", f"tagged here → {out}")
    run(home, "sync", "--once")
    flags, uid = server_flags(port, msgid)
    check("$label2" in flags and "$label5" in flags, f"the server has them: {flags}")
    code, out = run(home, "search", "tag:$label2")
    check(code == 0 and len(out.splitlines()) >= 1, "search tag:$label2 finds it")
    # Simulate a second client editing IMAP flags directly.
    server_store(port, uid, "+FLAGS", "$label1")
    server_store(port, uid, "-FLAGS", "$label5")
    # Allow a full flag check to pick up the other client’s edit.
    p = subprocess.Popen([THURN, "sync"], env=dict(os.environ, THURN_HOME=home), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    import time
    for _ in range(30):
        time.sleep(1)
        code, out = run(home, "tag", msgid, "-Personal")
        if "$label1" in out:
            break
    p.terminate()
    p.wait()
    check(out == "tags: $label1 $label2", f"changes made elsewhere arrive → {out}")


suite("IMAP (Dovecot)", f"{CACHE}/home", 31143, "m1997@example.com")
suite("JMAP (Stalwart)", f"{CACHE}/home-jmap", 31243, "m1997@example.com")
print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
