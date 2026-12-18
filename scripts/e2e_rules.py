"""Test inbox rules over IMAP and JMAP and verify server state over IMAP. Existing mail
is processed only when rules run explicitly.

Usage: python3 -I -u scripts/e2e_rules.py
"""
import imaplib, os, shutil, sys, tempfile, time

from functools import partial

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_lib as lib
from e2e_lib import Checks, DOVECOT_IMAP, JMAP_URL, STALWART_IMAP, boxes, flags, imap, locations

check = Checks()
run = partial(lib.run, timeout=300)


def deliver(port, user, msgid, frm, subject, body="hello"):
    msg = f"From: {frm}\r\nTo: test@example.com\r\nSubject: {subject}\r\nMessage-ID: <{msgid}>\r\nDate: {time.strftime('%a, %d %b %Y %H:%M:%S +0000', time.gmtime())}\r\n\r\n{body}\r\n"
    m = imap(port, user)
    m.append("INBOX", None, imaplib.Time2Internaldate(time.time()), msg.encode())
    m.logout()


def where(port, user, msgid):
    with imap(port, user) as conn:
        for name, uid in locations(conn, msgid):
            return name, flags(conn, uid)
    return None, ""


def clean(port, user):
    m = imap(port, user)
    m.create("RulesE2E")
    m.subscribe("RulesE2E")  # The default sync view includes subscribed folders only.
    for name in boxes(m):
        if m.select(f'"{name}"')[0] != "OK":
            continue
        _, d = m.search(None, 'SUBJECT "e2e-rule"')
        for n in d[0].split():
            m.store(n, "+FLAGS", "(\\Deleted)")
        m.expunge()
    m.logout()


RULES = """
[[rule]]
name = "Paid"
when = "body:zebrafinch"
flag = true

[[rule]]
name = "News"
when = 'subject:"e2e-rule news"'
move = "rulese2e"
mark_read = true

[[rule]]
name = "Boss"
when = "from:boss@corp.example"
flag = true
tag = "work"
stop = true

[[rule]]
name = "Never reached for the boss"
when = "from:boss@corp.example"
trash = true

[[rule]]
name = "Junk"
when = 'subject:"e2e-rule spam"'
trash = true

[[rule]]
name = "Off"
when = 'subject:"e2e-rule off"'
trash = true
enabled = false
"""


def suite(label, account_toml, port, user, account_name):
    print(f"== {label}")
    clean(port, user)
    home = tempfile.mkdtemp(prefix="thurn-rules-")
    with open(os.path.join(home, "config.toml"), "w") as f:
        f.write(account_toml + RULES)
    os.chmod(os.path.join(home, "config.toml"), 0o600)
    tag = str(int(time.time()))
    deliver(port, user, f"old-{tag}@e2e", "News <news@list.example>", "e2e-rule news (old)")
    code, out = run(home, "sync", "--once")
    check(code == 0, f"first sync ({out[-200:]!r})")
    check(where(port, user, f"old-{tag}@e2e")[0] == "INBOX", "mail that was already there is left alone")
    for kind, frm, subj in [("news", "News <news@list.example>", "e2e-rule news (new)"), ("boss", "Boss <boss@corp.example>", "e2e-rule from the boss"),
                            ("spam", "x@spam.example", "e2e-rule spam"), ("off", "y@example.com", "e2e-rule off"), ("plain", "z@example.com", "e2e-rule hello")]:
        deliver(port, user, f"{kind}-{tag}@e2e", frm, subj)
    # Leave the body on the server to exercise rules that need an on-demand fetch.
    deliver(port, user, f"paid-{tag}@e2e", "billing@shop.example", "e2e-rule your receipt", "Thanks, invoice zebrafinch is paid.")
    run(home, "sync", "--once")
    box, flags = where(port, user, f"paid-{tag}@e2e")
    check(box == "INBOX" and "\\Flagged" in flags, f"body: rule on new mail → {box} {flags}")
    box, flags = where(port, user, f"news-{tag}@e2e")
    check(box is not None and box.lower().endswith("rulese2e") and "\\Seen" in flags, f"news: moved and read → {box} {flags}")
    box, flags = where(port, user, f"boss-{tag}@e2e")
    check(box == "INBOX" and "\\Flagged" in flags and "work" in flags, f"boss: flagged and tagged, and stop kept it from the next rule → {box} {flags}")
    box, _ = where(port, user, f"spam-{tag}@e2e")
    check(box is not None and "trash" in box.lower() or "deleted" in (box or "").lower(), f"spam: to Trash → {box}")
    check(where(port, user, f"off-{tag}@e2e")[0] == "INBOX", "a rule that's off does nothing")
    check(where(port, user, f"plain-{tag}@e2e")[0] == "INBOX", "other mail stays")
    code, out = run(home, "rules", "try", 'subject:"e2e-rule news"')
    check(code == 0 and ": 1 in the inbox" in out, f"try → {out!r}")
    code, out = run(home, "rules", "run", "--account", account_name, "News")
    check(code == 0 and "News: “e2e-rule news (old)”: mark read, move to rulese2e" in out, f"run now → {out!r}")
    box, flags = where(port, user, f"old-{tag}@e2e")
    check(box is not None and box.lower().endswith("rulese2e"), f"the old one moved too → {box}")
    code, out = run(home, "rules")
    check(code == 0 and "Off (off)" in out and "News: subject:\"e2e-rule news\" → mark read, move to rulese2e" in out, f"list → {out!r}")
    shutil.rmtree(home)


IMAP = f"""[[account]]
name = "imap"
[[account.identity]]
address = "test@example.com"
[account.imap]
host = "127.0.0.1"
port = {DOVECOT_IMAP}
security = "plain"
user = "other"
[account.auth]
method = "password"
password = "pass"
[account.sync]
headers = "7d"
"""
JMAP = f"""[[account]]
name = "jtest"
[[account.identity]]
address = "test@example.com"
[account.jmap]
url = "{JMAP_URL}"
user = "test"
[account.auth]
method = "password"
password = "pass"
[account.sync]
headers = "7d"
"""
suite("IMAP (Dovecot)", IMAP, DOVECOT_IMAP, "other", "imap")
suite("JMAP (Stalwart)", JMAP, STALWART_IMAP, "test", "jtest")

# Invalid rules fail during configuration loading.
home = tempfile.mkdtemp(prefix="thurn-rules-")
with open(os.path.join(home, "config.toml"), "w") as f:
    f.write(IMAP + '\n[[rule]]\nname = "Bad"\nwhen = "is:bogus"\ntrash = true\n')
os.chmod(os.path.join(home, "config.toml"), 0o600)
code, out = run(home, "rules")
check(code != 0 and "rule \"Bad\"" in out, f"a bad search is reported → {out!r}")
shutil.rmtree(home)

check.finish()
