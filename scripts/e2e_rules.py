"""Test inbox rules over IMAP and JMAP and verify server state over IMAP. Existing mail
is processed only when rules run explicitly.

Usage: python3 -I -u scripts/e2e_rules.py
"""
import imaplib, os, re, shutil, subprocess, sys, tempfile, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CLI as THURN

failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def run(home, *args):
    p = subprocess.run([THURN, *args], env=dict(os.environ, THURN_HOME=home), capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=300)
    return p.returncode, (p.stdout + p.stderr).strip()


def imap(port, user):
    m = imaplib.IMAP4("127.0.0.1", port)
    m.login(user, "pass")
    return m


def deliver(port, user, msgid, frm, subject, body="hello"):
    msg = f"From: {frm}\r\nTo: test@example.com\r\nSubject: {subject}\r\nMessage-ID: <{msgid}>\r\nDate: {time.strftime('%a, %d %b %Y %H:%M:%S +0000', time.gmtime())}\r\n\r\n{body}\r\n"
    m = imap(port, user)
    m.append("INBOX", None, imaplib.Time2Internaldate(time.time()), msg.encode())
    m.logout()


def where(port, user, msgid):
    """(folder, flags) of a message on the server, or (None, '')."""
    m = imap(port, user)
    for name in boxes(m):
        if m.select(f'"{name}"')[0] != "OK":
            continue
        _, d = m.uid("SEARCH", None, f'HEADER Message-ID "{msgid}"')
        if d[0].split():
            _, f = m.uid("FETCH", d[0].split()[-1], "(FLAGS)")
            m.logout()
            return name, f[0].decode()
    m.logout()
    return None, ""


def boxes(m):
    out = []
    for b in m.list()[1]:
        s = b.decode()
        flags, _, name = re.match(r'\((.*?)\) (".*?"|NIL) (.+)$', s).groups()
        if "\\Noselect" not in flags:
            out.append(name.strip('"'))
    return out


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


IMAP = """[[account]]
name = "imap"
[[account.identity]]
address = "test@example.com"
[account.imap]
host = "127.0.0.1"
port = 31143
security = "plain"
user = "other"
[account.auth]
method = "password"
password = "pass"
[account.sync]
headers = "7d"
"""
JMAP = """[[account]]
name = "jtest"
[[account.identity]]
address = "test@example.com"
[account.jmap]
url = "http://127.0.0.1:31880"
user = "test"
[account.auth]
method = "password"
password = "pass"
[account.sync]
headers = "7d"
"""
suite("IMAP (Dovecot)", IMAP, 31143, "other", "imap")
suite("JMAP (Stalwart)", JMAP, 31243, "test", "jtest")

# Invalid rules fail during configuration loading.
home = tempfile.mkdtemp(prefix="thurn-rules-")
with open(os.path.join(home, "config.toml"), "w") as f:
    f.write(IMAP + '\n[[rule]]\nname = "Bad"\nwhen = "is:bogus"\ntrash = true\n')
os.chmod(os.path.join(home, "config.toml"), 0o600)
code, out = run(home, "rules")
check(code != 0 and "rule \"Bad\"" in out, f"a bad search is reported → {out!r}")
shutil.rmtree(home)

print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
