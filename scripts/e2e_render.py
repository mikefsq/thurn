"""Verify HTML-to-text rendering, link destinations, and sanitized browser output.

Usage: python3 -I -u scripts/e2e_render.py   (requires running test servers)
"""
import imaplib, os, shutil, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CACHE, CLI as THURN

HOME = os.path.join(CACHE, "home-render")
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def head(msgid, subject, ctype):
    return (f"From: Bank <alerts@bank.example>\r\nTo: render@example.com\r\nSubject: {subject}\r\nMessage-ID: <{msgid}>\r\n"
            f"Date: Mon, 01 Jun 2026 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: {ctype}\r\n\r\n").encode()


PHISH = head("phish@x", "Verify your account", "text/html; charset=utf-8") + b"""<html><head>
<script>document.location='https://evil.example/'</script><link rel=stylesheet href="https://cdn.evil.example/s.css">
<style>@\\69mport "https://css-probe.invalid"; p{background:u\\72l(https://css-probe.invalid)}</style>
<style>b{background:image-set("https://css-probe.invalid" 1x)}</style></head>
<body><h1 style="background:u\\72l(https://css-probe.invalid)">Account notice</h1><p>Dear customer, please <a href="https://nam12.safelinks.protection.outlook.com/?url=https%3A%2F%2Fbank-verify.evil.example%2Flogin&amp;data=05">www.bank.example/verify</a> today.</p>
<img src="https://track.evil.example/open.gif?u=render" width=1 height=1></body></html>\r\n"""

BOTH = head("both@x", "Newsletter", 'multipart/alternative; boundary="B"') + b"""--B\r
Content-Type: text/plain\r
\r
View this email in your browser.\r
--B\r
Content-Type: text/html\r
\r
<p>The <b>real</b> newsletter. <a href="https://news.example/a">Read more</a></p>\r
--B--\r
"""

PLAIN = head("plain@x", "Plain links", "text/plain") + b"""Hi, the agenda is at https://docs.example/agenda.
Also see www.example.org, and the login at https://xn--pple-43d.com/signin.\r\n"""

shutil.rmtree(os.path.join(CACHE, "vmail/render"), ignore_errors=True)
time.sleep(0.3)
c = imaplib.IMAP4("127.0.0.1", 31143)
c.login("render", "pass")
for m in (PHISH, BOTH, PLAIN):
    c.append("INBOX", None, imaplib.Time2Internaldate(time.time()), m)
c.logout()
shutil.rmtree(HOME, ignore_errors=True)
os.makedirs(HOME)
with open(os.path.join(HOME, "config.toml"), "w") as fh:
    fh.write('[[account]]\nname = "render"\n[[account.identity]]\naddress = "render@example.com"\n[account.imap]\nhost = "127.0.0.1"\n'
             'port = 31143\nsecurity = "plain"\nuser = "render"\n[account.auth]\nmethod = "password"\npassword = "pass"\n')
os.chmod(os.path.join(HOME, "config.toml"), 0o600)
env = dict(os.environ, THURN_HOME=HOME)
subprocess.run([THURN, "sync", "--once"], env=env, capture_output=True, timeout=120)


def show(*args):
    p = subprocess.run([THURN, "show", *args], env=env, capture_output=True, text=True, timeout=60)
    return p.stdout + p.stderr


print("1. HTML-only mail as text, links inspected")
out = show("phish@x")
check("Account notice" in out and "www.bank.example/verify [1]" in out, "HTML rendered as text with a link marker")
check("document.location" not in out and "track.evil.example" not in out, "no script text, no tracking image address in the text")
check("[1] https://bank-verify.evil.example/login   (unwrapped from Microsoft Safe Links)" in out, "Safe Links unwrapped to the real target")
check("the text says bank.example, but the link goes to bank-verify.evil.example" in out, "text/target mismatch flagged")

print("2. text and HTML versions")
out = show("both@x")
check("The real newsletter" in out and "only points to the HTML" in out, "placeholder text version: the HTML is shown, with the reason")
out = show("--text", "both@x")
check("View this email in your browser" in out and "real" not in out, "--text shows the text version anyway")
out = show("--html", "both@x")
check("The real newsletter" in out and "Read more [1]" in out, "--html shows the HTML version")

print("3. addresses in plain text")
out = show("plain@x")
check("https://docs.example/agenda [1]" in out and "www.example.org [2]" in out, "written-out addresses numbered (sentence punctuation left out)")
check("Domain: аpple.com (encoded: xn--pple-43d.com)" in out, "punycode lookalike explained")

print("4. browser-safe copy")
page = show("--page", "phish@x")
for bad, what in [("css-probe.invalid", "CSS requests"), ("<script", "scripts"), ("stylesheet", "external styles"), ("href=", "live links"), ("src=\"https://", "remote images")]:
    check(bad not in page, f"no {what}")
check("Content-Security-Policy" in page and "img-src data:" in page and "no-referrer" in page, "CSP and no-referrer as a second wall")
check("[1] https://nam12.safelinks.protection.outlook.com" in page and "→ https://bank-verify.evil.example/login" in page,
      "each link's real address shown as text")
check("[image from track.evil.example not loaded]" in page, "remote image named, not loaded")

print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
