"""Test folder subscriptions and subscribed-only sync on Dovecot (IMAP LSUB/SUBSCRIBE)
and Stalwart (JMAP isSubscribed).

Usage: python3 -I -u scripts/e2e_subscriptions.py
"""
import os, subprocess, sys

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


def sql(home, query):
    return subprocess.run(["sqlite3", os.path.join(home, "data/thurn.db"), query], capture_output=True, text=True).stdout


def local_folders(home, account):
    db = os.path.join(home, "data/thurn.db")
    out = subprocess.run(["sqlite3", db, f"select name from folders where account = '{account}'"], capture_output=True, text=True).stdout
    return set(out.split("\n")) - {""}


def subs(home, account):
    _, out = run(home, "folder", "subscriptions", account)
    return {l[4:].split("  (")[0]: l.startswith("[x]") for l in out.splitlines() if l.startswith("[")}


def suite(label, home, account, folder):
    print(f"== {label}")
    run(home, "folder", "subscribed-only", account, "off")
    run(home, "folder", "unsubscribe", account, folder)
    run(home, "sync", "--once")
    s = subs(home, account)
    check(s.get(folder) is False and s.get("INBOX") is True, f"listed with their state ({len(s)} folders, {folder} unsubscribed)")
    check(folder in local_folders(home, account), "all folders shown while 'only subscribed' is off")

    # A fresh index defaults to subscribed folders.
    sql(home, f"delete from account_state where account = '{account}' and key = 'subscribed_only'")
    run(home, "sync", "--once")
    check(folder not in local_folders(home, account) and "INBOX" in local_folders(home, account), f"only subscribed by default: {folder} gone, INBOX stays")

    run(home, "folder", "subscribed-only", account, "on")
    run(home, "sync", "--once")
    check(folder not in local_folders(home, account) and "INBOX" in local_folders(home, account), f"only subscribed: {folder} gone, INBOX stays")

    sent = sql(home, f"select name from folders where account = '{account}' and special = 'sent'").strip()
    run(home, "folder", "unsubscribe", account, sent)
    run(home, "sync", "--once")
    check(sent and sent in local_folders(home, account), f"{sent or 'Sent'} stays though unsubscribed (sending needs it)")
    run(home, "folder", "subscribe", account, sent)

    code, out = run(home, "folder", "subscribe", account, folder)
    check(code == 0 and subs(home, account).get(folder) is True, f"subscribe → {out}")
    run(home, "sync", "--once")
    check(folder in local_folders(home, account), f"{folder} back after subscribing")

    run(home, "folder", "unsubscribe", account, folder)
    run(home, "folder", "subscribed-only", account, "off")
    run(home, "sync", "--once")
    check(folder in local_folders(home, account), "everything again with 'only subscribed' off")
    # Restore the folder subscription for later suites.
    run(home, "folder", "subscribe", account, folder)
    run(home, "folder", "subscribed-only", account, "on")


suite("IMAP (Dovecot)", f"{CACHE}/home", "test", "Studio")
suite("JMAP (Stalwart)", f"{CACHE}/home-jmap", "jtest", "Studio")
print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
