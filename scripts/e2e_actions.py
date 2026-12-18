"""Verify deletion, archiving, moves, and attachments on Dovecot (IMAP) and Stalwart
(JMAP). Check server state over IMAP.

Usage: scripts/testserver.sh seed 2000 && python3 -I -u scripts/e2e_actions.py
"""
import glob, os, shutil, sys, tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from e2e_lib import Checks, DOVECOT_IMAP, STALWART_IMAP, imap, locations, run
from test_paths import CACHE, CLI as THURN
from scan_fixture import scan_message

check = Checks()


def where(port, msgid):
    with imap(port) as conn:
        return [name for name, _ in locations(conn, msgid)]


def local_files(home, account, folder, msgid):
    hits = []
    for p in glob.glob(os.path.join(home, "data/mail", account, folder, "*", "*")):
        with open(p, "rb") as fh:
            if f"Message-ID: <{msgid}>".encode() in fh.read(3000):
                hits.append(p)
    return hits


def suite(label, home, account, port, trash):
    print(f"== {label}")
    run(home, "sync", "--once")
    for verb, typo in (("forward", "--attach"), ("reply", "--al")):
        code, out = run(home, verb, typo, "missing@example.com")
        check(code != 0 and f"unknown option {typo}" in out, f"{verb} rejects {typo}")
    code, out = run(home, "delete", "m1991@example.com")
    check(code == 0 and "moved to Trash" in out, f"delete → {out}")
    check(where(port, "m1991@example.com") == [trash], f"server: only in {trash}")
    check(len(local_files(home, account, trash, "m1991@example.com")) == 1, "local file followed to Trash")
    code, out = run(home, "sync", "--once")
    check("downloading" not in out or trash not in out, "no re-download into Trash")
    tf = local_files(home, account, trash, "m1991@example.com")
    check(len(tf) == 1 and ",U=" in os.path.basename(tf[0]), "file matched to its new server number")

    code, out = run(home, "move", "m1986@example.com", "Studio")
    check(code == 0 and "moved to Studio" in out, f"move → {out}")
    check(where(port, "m1986@example.com") == ["Studio"], "server: in Studio")
    code, out = run(home, "archive", "m1981@example.com")
    check(code != 0 and "no Archive folder" in out, "archive without an Archive folder is refused")

    code, out = run(home, "delete", "m1991@example.com")
    check(code == 0 and "deleted permanently" in out, f"delete in Trash → {out}")
    check(where(port, "m1991@example.com") == [], "server: gone")
    check(not local_files(home, account, trash, "m1991@example.com"), "local file gone")

    code, out = run(home, "attachments", "invite1@example.com")
    check(code == 0 and "text/calendar" in out, f"attachments listed: {out.splitlines()[:1]}")
    d = tempfile.mkdtemp(prefix="thurn-att-")
    config = os.path.join(home, "config.toml")
    with open(config) as fh:
        original = fh.read()
    with open(config, "w") as fh:
        fh.write('[filters]\nvirus="auto"\n' + original)
    try:
        scan_message(THURN, home, "invite1@example.com")
        code, out = run(home, "attachments", "invite1@example.com", "--save", "1", d)
    finally:
        with open(config, "w") as fh:
            fh.write(original)
    check(code == 0 and os.listdir(d) == ["attachment.ics"], f"attachment saved: {os.listdir(d)}")
    shutil.rmtree(d)


suite("IMAP (Dovecot)", f"{CACHE}/home", "test", DOVECOT_IMAP, "Trash")
suite("JMAP (Stalwart)", f"{CACHE}/home-jmap", "jtest", STALWART_IMAP, "Deleted Items")
check.finish()
