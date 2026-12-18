"""Test folder creation, renaming, deletion, emptying, and read status on Dovecot and
Stalwart. Verify the resulting server state over IMAP.

Usage: python3 -I -u scripts/e2e_folders.py
"""
import imaplib, os, subprocess, sys, time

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


def imap(port):
    m = imaplib.IMAP4("127.0.0.1", port)
    m.login("test", "pass")
    return m


def folders(port):
    m = imap(port)
    names = [line.decode().rsplit(' "/" ', 1)[-1].strip('"') for line in m.list()[1]]
    m.logout()
    return names


def count(port, folder, what="ALL"):
    m = imap(port)
    m.select(f'"{folder}"')
    _, d = m.uid("SEARCH", None, what)
    m.logout()
    return len(d[0].split())


def put(port, folder, n, tag):
    m = imap(port)
    for i in range(n):
        msg = f"From: x@example.com\r\nTo: test@example.com\r\nSubject: {tag} {i}\r\nMessage-ID: <{tag}{i}.{time.time()}@x>\r\n\r\nbody\r\n"
        m.append(f'"{folder}"', "", imaplib.Time2Internaldate(time.time()), msg.encode())
    m.logout()


def suite(label, home, account, port, trash):
    print(f"== {label}")
    for f in ["Thurn Test/Sub2", "Thurn Test/Sub", "Thurn Test"]:  # leftovers of an earlier run
        if f in folders(port):
            m = imap(port)
            m.delete(f'"{f}"')
            m.logout()
    run(home, "sync", "--once")

    code, out = run(home, "folder", "new", account, "Thurn Test")
    check(code == 0 and "Thurn Test" in folders(port), f"new → {out}")
    code, out = run(home, "folder", "new", account, "Bad/Name")
    check(code != 0 and "can't contain" in out, f"a name with the separator is refused: {out}")
    run(home, "sync", "--once")
    for cmd, args in [("new", ("Sub", "--in")), ("new", ("Sub", "extra")), ("delete", ("Thurn Test", "--in", "INBOX"))]:
        code, out = run(home, "folder", cmd, account, *args)
        check(code != 0 and "Thurn Test" in folders(port), f"reject invalid {cmd} arguments {args}")
    code, out = run(home, "folder", "new", account, "--in", "Thurn Test", "Sub")
    names = folders(port)
    check(code == 0 and "Thurn Test/Sub" in names and "Thurn Test/--in" not in names, f"new inside → {out}")
    run(home, "sync", "--once")

    code, out = run(home, "folder", "rename", account, "Thurn Test/Sub", "Sub2")
    check(code == 0 and "Thurn Test/Sub2" in folders(port) and "Thurn Test/Sub" not in folders(port), f"rename → {out}")
    run(home, "sync", "--once")
    code, out = run(home, "folder", "rename", account, "INBOX", "Other")
    check(code != 0 and "inbox can't be renamed" in out, f"the inbox can't be renamed: {out}")

    # Seed three unread messages to verify folder-wide mark-as-read.
    put(port, "Thurn Test/Sub2", 3, "unread")
    run(home, "sync", "--once")
    check(count(port, "Thurn Test/Sub2", "UNSEEN") == 3, "three unread on the server")
    code, out = run(home, "folder", "read", account, "Thurn Test/Sub2")
    check(code == 0 and out.startswith("3 marked read"), f"read → {out}")
    run(home, "sync", "--once")
    check(count(port, "Thurn Test/Sub2", "UNSEEN") == 0, "server: all read after the sync")

    code, out = run(home, "folder", "delete", account, "Thurn Test")
    check(code != 0 and "folders inside it" in out, f"a folder with folders inside is kept: {out}")
    code, out = run(home, "folder", "delete", account, trash)
    check(code != 0 and "trash folder" in out, f"the Trash folder can't be deleted: {out}")
    code, out = run(home, "folder", "delete", account, "Thurn Test/Sub2")
    check(code == 0 and "Thurn Test/Sub2" not in folders(port), f"delete → {out}")
    run(home, "sync", "--once")
    code, out = run(home, "folder", "delete", account, "Thurn Test")
    check(code == 0 and "Thurn Test" not in folders(port), f"delete the parent → {out}")
    run(home, "sync", "--once")
    code, out = run(home, "search", "in:Thurn")
    check("Thurn Test" not in out, "gone locally after a sync")

    put(port, trash, 4, "trashed")
    run(home, "sync", "--once")
    n = count(port, trash)
    code, out = run(home, "folder", "empty", account, trash)
    check(code == 0 and count(port, trash) == 0, f"empty {trash} ({n} messages) → {out}")
    code, out = run(home, "folder", "empty", account, "INBOX")
    check(code != 0 and "only Trash and Spam" in out, f"the inbox can't be emptied: {out}")
    code, out = run(home, "sync", "--once")
    code, out = run(home, "search", f"in:{trash.split()[0]}")
    check("trashed" not in out, "local Trash empty too")


suite("IMAP (Dovecot)", f"{CACHE}/home", "test", 31143, "Trash")
suite("JMAP (Stalwart)", f"{CACHE}/home-jmap", "jtest", 31243, "Deleted Items")
print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
