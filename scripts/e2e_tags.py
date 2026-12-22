"""Verify bidirectional tag sync on Dovecot and Stalwart using IMAP to inspect server
keywords.

Usage: python3 -I -u scripts/e2e_tags.py
"""
import os, subprocess, sys

from functools import partial

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_lib as lib
from e2e_lib import Checks, DOVECOT_IMAP, STALWART_IMAP, imap, search, profile_env
from test_paths import CACHE, CLI as THURN

check = Checks()
run = partial(lib.run, timeout=180)


def server_flags(port, msgid):
    with imap(port) as conn:
        uid = search(conn, "INBOX", f'HEADER Message-ID "{msgid}"')[0]
        return lib.flags(conn, uid), uid


def server_store(port, uid, op, kw):
    m = imap(port)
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
    p = subprocess.Popen([THURN, "sync"], env=profile_env(home), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    import time
    end = time.time() + lib.scaled(60)
    while time.time() < end:
        time.sleep(0.5)
        code, out = run(home, "tag", msgid, "-Personal")
        if "$label1" in out:
            break
    p.terminate()
    p.wait()
    check(out == "tags: $label1 $label2", f"changes made elsewhere arrive → {out}")


suite("IMAP (Dovecot)", f"{CACHE}/home", DOVECOT_IMAP, "m1997@example.com")
suite("JMAP (Stalwart)", f"{CACHE}/home-jmap", STALWART_IMAP, "m1997@example.com")
check.finish()
