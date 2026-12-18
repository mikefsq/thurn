"""Test CardDAV sync, remote edits, groups, imports, deletions, and address completion
against Radicale. Calendar discovery is read-only.

Usage: python3 -I -u scripts/e2e_contacts.py
"""
import base64, os, shutil, subprocess, sys, tempfile, urllib.request
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CACHE, CLI as THURN

DAV = "http://127.0.0.1:31232"
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def run(home, *args, editor=None, umask=-1):
    env = dict(os.environ, THURN_HOME=home)
    if editor:
        env["EDITOR"] = editor
        env.pop("VISUAL", None)
    p = subprocess.run([THURN, *args], env=env, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=120, umask=umask)
    return p.returncode, (p.stdout + p.stderr).strip()


def dav(method, path, body=None, headers=None):
    req = urllib.request.Request(DAV + path, data=body.encode() if body else None, method=method)
    req.add_header("Authorization", "Basic " + base64.b64encode(b"test:pass").decode())
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        with urllib.request.urlopen(req) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


status, listing = dav("PROPFIND", "/test/contacts/", '<?xml version="1.0"?><propfind xmlns="DAV:"><prop><getetag/></prop></propfind>', {"Depth": "1"})
import re
for href in re.findall(r"<(?:\w+:)?href>([^<]+\.vcf)</", listing):
    dav("DELETE", href)
dav("PUT", "/test/contacts/seed.vcf",
    "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:seed\r\nFN:Seed Person\r\nN:Person;Seed;;;\r\nEMAIL;TYPE=WORK:seed@dav.example\r\nEND:VCARD\r\n",
    {"Content-Type": "text/vcard"})

home = tempfile.mkdtemp(prefix="thurn-contacts-")
with open(os.path.join(home, "config.toml"), "w") as f:
    f.write("""[[account]]
name = "test"
[[account.identity]]
address = "test@example.com"
[account.imap]
host = "127.0.0.1"
port = 31143
security = "plain"
user = "test"
[account.auth]
method = "password"
password = "pass"
[account.dav]
url = "http://127.0.0.1:31232/"
""")
os.chmod(os.path.join(home, "config.toml"), 0o600)

print("== sync")
code, out = run(home, "contacts", "sync")
check(code == 0 and "1 contacts in" in out, f"first sync → {out!r}")
code, out = run(home, "contacts", "books")
check("Contacts [test]" in out, f"books → {out!r}")
code, out = run(home, "contacts", "list")
check(out == "Seed Person <seed@dav.example> [Contacts]", f"list → {out!r}")

print("== add, group")
code, out = run(home, "contacts", "add", "Ann Lee", "ann@dav.example", "ann.lee@home.example")
check(code == 0, f"add → {out!r}")
status, listing = dav("PROPFIND", "/test/contacts/", '<?xml version="1.0"?><propfind xmlns="DAV:"><prop><getetag/></prop></propfind>', {"Depth": "1"})
check(listing.count(".vcf") == 2, "the server has the new card")
code, out = run(home, "contacts", "group", "Team", "Ann Lee", "seed@dav.example")
check(code == 0 and "2 members" in out, f"group → {out!r}")
code, out = run(home, "contacts", "list", "team")
check(out == "Team (group, 2 members) [Contacts]", f"group listed → {out!r}")

print("== changed elsewhere")
status, _ = dav("PUT", "/test/contacts/seed.vcf",
    "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:seed\r\nFN:Seed Renamed\r\nN:Renamed;Seed;;;\r\nEMAIL;TYPE=WORK:seed@dav.example\r\nEND:VCARD\r\n",
    {"Content-Type": "text/vcard"})
dav("PUT", "/test/contacts/other.vcf",
    "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:other\r\nFN:Bob Other\r\nEMAIL:bob@dav.example\r\nEND:VCARD\r\n", {"Content-Type": "text/vcard"})
code, out = run(home, "contacts", "sync")
check(code == 0 and "4 contacts" in out, f"sync picks changes up → {out!r}")
code, out = run(home, "contacts", "list", "seed")
check(out.startswith("Seed Renamed"), f"edit made elsewhere arrives → {out!r}")
dav("DELETE", "/test/contacts/other.vcf")
code, out = run(home, "contacts", "sync")
check("3 contacts" in out, f"delete made elsewhere arrives → {out!r}")

print("== private editor files")
tmp = Path(home, "data", "tmp")
(tmp / "keep").mkdir(parents=True, exist_ok=True)
for sibling in (tmp / "other.txt", tmp / "keep" / "file"):
    sibling.write_text("keep")
before = set(tmp.iterdir())
editor = Path(home, "contact-editor")
for name, command, expected in [
    ("cancel", "exit 0", "no change"),
    ("failure", 'echo garbage > "$1"; exit 3', "exited"),
    ("invalid", 'echo garbage > "$1"', "isn't a vCard"),
    ("interrupt", "kill -INT $PPID; kill -INT $$", "exited"),
    ("replace", """sed 's/^FN:.*/FN:Seed Replaced/' "$1" > "$1.new" && mv "$1.new" "$1" """, "saved Seed Replaced"),
]:
    status, original = dav("GET", "/test/contacts/seed.vcf")
    editor.write_text("""#!/bin/sh
set -e
python3 -I - "$1" > "$THURN_HOME/modes" <<'PY'
from pathlib import Path
import sys
file = Path(sys.argv[1]).resolve()
for p in (file, file.parent):
    info = p.stat()
    print(oct(info.st_mode & 0o777), info.st_uid)
print(file)
PY
cp "$1" "$1~"
""" + command + "\n")
    editor.chmod(0o700)
    code, out = run(home, "contacts", "edit", "seed@dav.example", editor='exec "$THURN_HOME/contact-editor"', umask=0)
    check((code == 0) == (name in ("cancel", "replace")) and expected in out, f"{name} → {out!r}")
    mode, parent, filename = Path(home, "modes").read_text().splitlines()
    check(mode == f"0o600 {os.getuid()}" and parent == f"0o700 {os.getuid()}" and Path(filename).parent == tmp.resolve(),
          f"{name} uses a private file inside the profile")
    check(set(tmp.iterdir()) == before and (tmp / "keep" / "file").read_text() == "keep"
          and (tmp / "other.txt").read_text() == "keep", f"{name} cleans only editor files")
    after, current = dav("GET", "/test/contacts/seed.vcf")
    check(status == after == 200 and ("FN:Seed Replaced" in current if name == "replace" else original == current),
          f"{name} preserves the expected server card")

print("== edit here (in $EDITOR), conflict")
ed = os.path.join(home, "ed.sh")
with open(ed, "w") as f:
    f.write("#!/bin/sh\nsed -i 's/^FN:Ann Lee/FN:Ann B. Lee/' \"$1\"\n")
os.chmod(ed, 0o755)
code, out = run(home, "contacts", "edit", "ann@dav.example", editor=ed)
check(code == 0 and "saved Ann B. Lee" in out, f"edit → {out!r}")
for args in [("--raw", "Ann B. Lee"), ("Ann B. Lee", "--raw")]:
    code, out = run(home, "contacts", "show", *args)
    check(code == 0 and "FN:Ann B. Lee" in out, f"raw output for {args}")
# A local edit must preserve concurrent server changes.
status, listing = dav("REPORT", "/test/contacts/",
    '<?xml version="1.0"?><C:addressbook-query xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav"><prop><getetag/><C:address-data/></prop></C:addressbook-query>', {"Depth": "1"})
ann_href = None
for resp in re.split(r"</(?:\w+:)?response>", listing):
    if "Ann B. Lee" in resp:
        ann_href = re.search(r"<(?:\w+:)?href>([^<]+)</", resp).group(1)
check(ann_href is not None, f"server has the edited card at {ann_href}")
_, ann = dav("GET", ann_href)
dav("PUT", ann_href, ann.replace("FN:Ann B. Lee", "FN:Ann From Phone"), {"Content-Type": "text/vcard"})
with open(os.path.join(home, "ed2.sh"), "w") as f:
    f.write("#!/bin/sh\nsed -i 's/^FN:.*/FN:Ann Overwrite/' \"$1\"\n")
os.chmod(os.path.join(home, "ed2.sh"), 0o755)
code, out = run(home, "contacts", "edit", "ann@dav.example", editor=os.path.join(home, "ed2.sh"))
check(code != 0 and "changed elsewhere" in out, f"stale edit refused → {out!r}")
_, ann = dav("GET", ann_href)
check("FN:Ann From Phone" in ann, "the other change is kept")

print("== import, export, delete")
vcf = os.path.join(home, "in.vcf")
with open(vcf, "w") as f:
    f.write("BEGIN:VCARD\nVERSION:3.0\nFN:Imp One\nEMAIL:one@imp.example\nEND:VCARD\nBEGIN:VCARD\nVERSION:3.0\nFN:Imp Two\nEMAIL:two@imp.example\nEND:VCARD\n")
code, out = run(home, "contacts", "import", vcf)
check(code == 0 and "imported 2" in out, f"import → {out!r}")
code, out = run(home, "contacts", "export")
check(out.count("BEGIN:VCARD") == 5, f"export has all 5 cards")
code, out = run(home, "contacts", "delete", "Imp Two")
check(code == 0, f"delete → {out!r}")
run(home, "contacts", "sync")
code, out = run(home, "contacts", "list", "imp")
check(out == "Imp One <one@imp.example> [Contacts]", f"gone here and on the server → {out!r}")

print("== Apple's fields (a card made on a Mac)")
APPLE = ("BEGIN:VCARD\r\nVERSION:3.0\r\nPRODID:-//Apple Inc.//macOS 15.0//EN\r\nN:Appleseed;John;Q.;Dr.;Jr.\r\nFN:Dr. John Q. Appleseed Jr.\r\nNICKNAME:Johnny\r\n"
         "ORG:Apple Inc.;Engineering\r\nTITLE:Engineer\r\nitem1.EMAIL;type=INTERNET;type=pref:john@apple.example\r\nitem1.X-ABLabel:_$!<Other>!$_\r\n"
         "TEL;type=IPHONE;type=CELL;type=VOICE:+1 555 0101\r\nTEL;type=HOME;type=FAX:+1 555 0102\r\nitem2.TEL:+1 555 0103\r\nitem2.X-ABLabel:boat\r\n"
         "item3.ADR;type=HOME;type=pref:;;1 Infinite Loop;Cupertino;CA;95014;USA\r\nitem3.X-ABADR:us\r\nitem4.URL:https://apple.example\r\nitem4.X-ABLabel:_$!<HomePage>!$_\r\n"
         "BDAY;X-APPLE-OMIT-YEAR=1604:1604-03-15\r\nitem5.X-ABDATE:2010-06-12\r\nitem5.X-ABLabel:_$!<Anniversary>!$_\r\nitem6.X-ABRELATEDNAMES:Jane Appleseed\r\n"
         "item6.X-ABLabel:_$!<Spouse>!$_\r\nIMPP;X-SERVICE-TYPE=Skype;type=HOME:skype:johnny\r\nX-SOCIALPROFILE;type=twitter:https://twitter.com/johnny\r\n"
         "PHOTO;ENCODING=b;TYPE=JPEG:/9j/4AAQSkZJRg==\r\nNOTE:Met at WWDC\r\nUID:apple-e2e\r\nEND:VCARD\r\n")
dav("PUT", "/test/contacts/apple-e2e.vcf", APPLE, {"Content-Type": "text/vcard"})
run(home, "contacts", "sync")
code, out = run(home, "contacts", "show", "Appleseed")
for want in ["name: Dr. | John | Q. | Appleseed | Jr.", "nickname: Johnny", "company: Apple Inc., Engineering", "job title: Engineer",
             "email (other): john@apple.example", "phone (iPhone): +1 555 0101", "phone (home fax): +1 555 0102", "phone (boat): +1 555 0103",
             "web (homepage): https://apple.example", "date (anniversary): 2010-06-12", "related (spouse): Jane Appleseed",
             "social (twitter): https://twitter.com/johnny", "address (home): 1 Infinite Loop, Cupertino CA 95014, USA", "im (Skype): johnny",
             "birthday: --03-15", "photo: image/jpeg", "note: Met at WWDC"]:
    check(want in out, f"shows {want!r}")
code, raw = run(home, "contacts", "show", "Appleseed", "--raw")
check("item1.X-ABLABEL:_$!<Other>!$_" in raw and "X-APPLE-OMIT-YEAR=1604" in raw and "item3.X-ABADR:us" in raw, "the card is kept as it came")

print("== calendars (listed, never touched)")
code, out = run(home, "dav", "calendars")
check(code == 0 and "Calendar [test] VEVENT,VTODO" in out, f"calendars → {out!r}")

print("== collected addresses (only people you've written to)")
import imaplib, time
mailhome = os.path.join(CACHE, "home")
msg = ("From: Test User <test@example.com>\r\nTo: Collected Person <collected@dest.example>\r\n"
       "Subject: e2e collected\r\nMessage-ID: <e2e-collected@example.com>\r\nDate: Wed, 02 Dec 2026 10:00:00 +0000\r\n\r\nhello\r\n")
m = imaplib.IMAP4("127.0.0.1", 31143)
m.login("test", "pass")
m.append("Sent", "(\\Seen)", imaplib.Time2Internaldate(time.time()), msg.encode())
m.logout()
run(mailhome, "sync", "--once")
code, out = run(mailhome, "contacts", "collected", "collected@dest.example")
check(code == 0 and "Collected Person <collected@dest.example>" in out, f"someone you wrote to is collected → {out!r}")
code, out = run(mailhome, "contacts", "collected", "s1@example.com")
check(code == 0 and out == "", f"someone who only wrote to you isn't → {out!r}")
code, out = run(mailhome, "contacts", "forget", "collected@dest.example")
check(code == 0, f"forget → {out!r}")
code, out = run(mailhome, "contacts", "collected", "collected@dest.example")
check(out == "", f"no longer offered → {out!r}")
m = imaplib.IMAP4("127.0.0.1", 31143)
m.login("test", "pass")
m.select("Sent")
_, d = m.uid("SEARCH", None, 'HEADER Message-ID "e2e-collected@example.com"')
for uid in d[0].split():
    m.uid("STORE", uid, "+FLAGS", "(\\Deleted)")
m.expunge()
m.logout()
run(mailhome, "sync", "--once")
import sqlite3
db = sqlite3.connect(os.path.join(mailhome, "data", "thurn.db"))
db.execute("DELETE FROM forgotten")
db.commit()
db.close()

print("== wrong password")
cfg = open(os.path.join(home, "config.toml")).read()
with open(os.path.join(home, "config.toml"), "w") as f:
    f.write(cfg.replace('url = "http://127.0.0.1:31232/"', 'url = "http://127.0.0.1:31232/"\npassword = "wrong"'))
code, out = run(home, "contacts", "sync")
check(code != 0 and "refused the sign-in" in out, f"clear error → {out.splitlines()[0] if out else out!r}")

shutil.rmtree(home)
print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
