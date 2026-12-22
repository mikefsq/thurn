"""Test on-demand attachment retrieval against the Dovecot att account.

Usage: python3 -I -u scripts/e2e_partial.py   (requires running test servers)
"""
import glob, os, shutil, subprocess, sys, tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_lib as lib
from e2e_lib import Checks, DOVECOT_IMAP, JMAP_URL, seed_dovecot
from test_paths import CACHE, ROOT, CLI as THURN
from scan_fixture import scan_message

HOME = os.path.join(CACHE, "home-att")
check = Checks()


def run(*args, stdin=None):
    return lib.run(HOME, *args, stdin=stdin)


def config(attachments):
    os.makedirs(HOME, exist_ok=True)
    path = os.path.join(HOME, "config.toml")
    with open(path, "w") as fh:
        fh.write(f'''[filters]
virus = "auto"
[[account]]
name = "att"
[[account.identity]]
address = "att@example.com"
[account.imap]
host = "127.0.0.1"
port = {DOVECOT_IMAP}
security = "plain"
user = "att"
[account.auth]
method = "password"
password = "pass"
[account.sync]
bodies = "all"
attachments = "{attachments}"
''')
    os.chmod(path, 0o600)


def file_of(msgid):
    for p in filter(os.path.isfile, glob.glob(os.path.join(HOME, "data/mail/att/**/*"), recursive=True)):
        with open(p, "rb") as fh:
            if f"Message-ID: <{msgid}>".encode() in fh.read(4000):
                return p
    return None


def local_mb():
    return sum(os.path.getsize(p) for p in glob.glob(os.path.join(HOME, "data/mail/att/*/*/*"))) / 1e6


seed_dovecot("att", 300, 50)
shutil.rmtree(os.path.join(HOME, "data"), ignore_errors=True)

print("1. attachments = \"none\"")
config("none")
run("sync", "--once")
p = file_of("m3@example.com")  # The seeder attaches a 50 KB PDF to every third message.
raw = open(p, "rb").read() if p else b""
check(b"access-type=x-thurn" in raw and b"thurn-cli complete m3@example.com" in raw, "marker in place of the PDF")
check(len(raw) < 3000, f"local copy is small ({len(raw)} bytes)")
check(b"access-type=x-thurn" not in open(file_of("m4@example.com"), "rb").read(), "message without attachment is complete")
small = local_mb()
code, out = run("search", "unique-token-3")
check("#3" in out, "text of a message without its attachment is searchable")
code, out = run("attachments", "m3@example.com")
check("r3.pdf" in out and "(on the server)" in out, f"attachment listed as on the server: {out}")

print("2. fetching on demand")
d = tempfile.mkdtemp(prefix="thurn-att-")
code, out = run("attachments", "m3@example.com", "--save", "1", d)
check(code != 0 and not os.listdir(d), "fetching an unscanned attachment leaves the destination empty")
scan_message(THURN, HOME, "m3@example.com")
code, out = run("attachments", "m3@example.com", "--save", "1", d)
saved = os.listdir(d)
check(code == 0 and saved == ["r3.pdf"] and os.path.getsize(os.path.join(d, "r3.pdf")) > 30000, f"saved the fetched attachment after scanning: {saved}")
shutil.rmtree(d)
check(b"access-type=x-thurn" not in open(file_of("m3@example.com"), "rb").read(), "local copy is now complete")
code, out = run("complete", "m6@example.com")
check(code == 0 and "attachments downloaded" in out, f"thurn complete MESSAGE-ID → {out}")
code, out = run("complete", "m6@example.com")
check("already complete" in out, "second time: already complete")
code, out = run("complete", stdin=open(file_of("m9@example.com"), "rb").read().decode())
check(code == 0 and "attachments downloaded" in out, "thurn complete with the message on stdin (mutt macro)")

print("3. rebuild keeps markers, no re-download")
os.remove(os.path.join(HOME, "data/thurn.db"))
code, out = run("sync", "--once")
check("downloading" not in out, "no re-download after rebuild")
code, out = run("attachments", "m12@example.com")
check("(on the server)" in out, "rebuilt index still knows m12 lacks its attachment")

print("4. attachments = \"100K\" keeps small ones")
shutil.rmtree(os.path.join(HOME, "data"), ignore_errors=True)
config("100K")
run("sync", "--once")
check(b"access-type=x-thurn" not in open(file_of("m15@example.com"), "rb").read(), "50 KB PDF kept under a 100K limit")
print(f"   local size: {small:.1f} MB with attachments = none, {local_mb():.1f} MB with 100K")

print("5. JMAP (Stalwart), attachments = \"none\"")
import json, time, urllib.request


def admin(path, body=None, method=None):
    req = urllib.request.Request(JMAP_URL + path, data=json.dumps(body).encode() if body is not None else None,
                                 method=method or ("POST" if body is not None else "GET"),
                                 headers={"Content-Type": "application/json", "Authorization": "Basic YWRtaW46YWRtaW5wYXNz"})
    with urllib.request.urlopen(req) as r:
        return json.loads(r.read() or b"null")


user = f"att{int(time.time())}"  # Avoid Stalwart’s cached credentials for previously deleted accounts.
admin("/api/principal", {"type": "individual", "name": user, "secrets": ["pass"], "emails": [f"{user}@example.com"], "roles": ["user"]})
seed = CACHE / "stalwart/seed/att"
shutil.rmtree(seed, ignore_errors=True)
shutil.copytree(CACHE / "vmail/att/mail", seed)
subprocess.run([ROOT / "scripts/testserver.sh", "import-attachments", user], check=True, capture_output=True)
shutil.rmtree(os.path.join(HOME, "data"), ignore_errors=True)
with open(os.path.join(HOME, "config.toml"), "w") as fh:
    fh.write(f'''[filters]
virus = "auto"
[[account]]
name = "att"
[[account.identity]]
address = "{user}@example.com"
[account.jmap]
url = "{JMAP_URL}"
user = "{user}"
[account.auth]
method = "password"
password = "pass"
[account.sync]
bodies = "all"
attachments = "none"
''')
os.chmod(os.path.join(HOME, "config.toml"), 0o600)
code, out = run("sync", "--once")
check("error" not in out, f"JMAP sync ({out.splitlines()[-1] if out else ''})")
p = file_of("m3@example.com")
raw = open(p, "rb").read() if p else b""
check(b"access-type=x-thurn" in raw and len(raw) < 3000, f"marker in place of the PDF ({len(raw)} bytes)")
code, out = run("search", "unique-token-3")
check("#3" in out, "kept text (re-encoded) is searchable")
code, out = run("complete", "m3@example.com")
check(code == 0 and b"access-type=x-thurn" not in open(file_of("m3@example.com"), "rb").read(), "thurn complete over JMAP")
for name in [p["name"] for p in admin("/api/principal?types=individual")["data"]["items"] if p["name"].startswith("att") and p["name"] != user]:
    admin(f"/api/principal/{name}", method="DELETE")

check.finish()
