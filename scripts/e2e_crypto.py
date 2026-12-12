"""Generate signed and encrypted messages with gpg and gpgsm using the test keyring from
scripts/test_gnupg.sh. Deliver them to the Dovecot crypt account and verify the status
reported by thurn-cli show.

Usage: python3 -I -u scripts/e2e_crypto.py   (requires running test servers)
"""
import imaplib, os, shutil, subprocess, sys, tempfile, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CACHE, ROOT, CLI as THURN

HOME = os.path.join(CACHE, "home-crypt")
GNUPG = subprocess.run([os.path.join(ROOT, "scripts/test_gnupg.sh")], capture_output=True, text=True, check=True).stdout.strip()
failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def tool(cmd, data, home=GNUPG):
    p = subprocess.run(cmd, input=data, capture_output=True, env=dict(os.environ, GNUPGHOME=home))
    if p.returncode != 0:
        raise RuntimeError(f"{cmd}: {p.stderr.decode()}")
    return p.stdout


def gpg(args, data, home=GNUPG):
    return tool(["gpg", "--batch", "--yes", "--pinentry-mode", "loopback", "--passphrase", "", "--trust-model", "always"] + args, data, home)


def entity(text):
    return f"Content-Type: text/plain; charset=utf-8\r\n\r\n{text}".encode()


def head(msgid, subject, sender="Alice <alice@example.com>"):
    return (f"From: {sender}\r\nTo: test@example.com\r\nSubject: {subject}\r\nMessage-ID: <{msgid}>\r\n"
            f"Date: {time.strftime('%a, %d %b %Y %H:%M:%S +0000', time.gmtime())}\r\nMIME-Version: 1.0\r\n").encode()


def signed(msgid, subject, ent, sig, protocol, micalg, sigtype, sender="Alice <alice@example.com>"):
    return (head(msgid, subject, sender)
            + f'Content-Type: multipart/signed; micalg={micalg}; protocol="{protocol}"; boundary="SIG"\r\n\r\n--SIG\r\n'.encode()
            + ent + b"\r\n--SIG\r\n" + f"Content-Type: {sigtype}\r\n".encode() + sig + b"\r\n--SIG--\r\n")


def pgp_signed(msgid, subject, text, signer="alice@example.com", home=GNUPG, sender="Alice <alice@example.com>", tamper=None):
    ent = entity(text)
    sig = gpg(["--armor", "--detach-sign", "-u", signer], ent, home)
    if tamper:
        ent = entity(tamper)
    return signed(msgid, subject, ent, b"\r\n" + sig.replace(b"\n", b"\r\n"), "application/pgp-signature", "pgp-sha512",
                  'application/pgp-signature; name="signature.asc"', sender)


def pgp_encrypted(msgid, subject, text, recipient="test@example.com", home=GNUPG):
    enc = gpg(["--armor", "--encrypt", "--sign", "-u", "alice@example.com", "-r", recipient], entity(text), home)
    return (head(msgid, subject) + b'Content-Type: multipart/encrypted; protocol="application/pgp-encrypted"; boundary="ENC"\r\n\r\n'
            + b"--ENC\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n--ENC\r\n"
            + b'Content-Type: application/octet-stream; name="encrypted.asc"\r\n\r\n' + enc.replace(b"\n", b"\r\n") + b"--ENC--\r\n")


def smime_signed(msgid, subject, text):
    ent = entity(text)
    sig = tool(["gpgsm", "--batch", "--base64", "--detach-sign", "-u", "test@example.com"], ent)
    return signed(msgid, subject, ent, b"Content-Transfer-Encoding: base64\r\n\r\n" + sig.replace(b"\n", b"\r\n"),
                  "application/pkcs7-signature", "sha-256", 'application/pkcs7-signature; name="smime.p7s"',
                  sender="Test User <test@example.com>")


def smime_encrypted(msgid, subject, text):
    enc = tool(["gpgsm", "--batch", "--base64", "--encrypt", "-r", "test@example.com"], entity(text))
    return (head(msgid, subject) + b'Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name="smime.p7m"\r\n'
            + b"Content-Transfer-Encoding: base64\r\n\r\n" + enc.replace(b"\n", b"\r\n"))


def inline_signed(msgid, subject, text):
    clear = gpg(["--clearsign", "-u", "alice@example.com"], text.encode())
    return head(msgid, subject) + b"Content-Type: text/plain; charset=utf-8\r\n\r\n" + clear.replace(b"\n", b"\r\n")


# Isolate the sender’s keyring so its key starts unknown to the recipient.
OTHER = tempfile.mkdtemp(prefix="thurn-gnupg-other-")
os.chmod(OTHER, 0o700)
gpg(["--quick-gen-key", "Stranger <stranger@example.net>", "ed25519", "default", "never"], b"", OTHER)
fpr = [l.split(":")[9] for l in gpg(["--with-colons", "--list-keys", "stranger@example.net"], b"", OTHER).decode().splitlines() if l.startswith("fpr")][0]
gpg(["--quick-add-key", fpr, "cv25519", "encr", "never"], b"", OTHER)

messages = [
    pgp_signed("pgp-good@x", "pgp good", "Signed hello."),
    pgp_signed("pgp-bad@x", "pgp tampered", "Pay 10 EUR.", tamper="Pay 9000 EUR."),
    pgp_signed("pgp-unknown@x", "pgp unknown key", "From a stranger.", signer="stranger@example.net", home=OTHER),
    pgp_signed("pgp-mismatch@x", "pgp mismatch", "Claims to be Carol.", sender="Carol <carol@example.org>"),
    pgp_encrypted("pgp-enc@x", "pgp encrypted", "Secret plans inside."),
    smime_signed("smime-good@x", "smime signed", "S/MIME signed hello."),
    smime_encrypted("smime-enc@x", "smime encrypted", "S/MIME secret."),
    inline_signed("inline@x", "inline signed", "Old style signed text."),
]
# Only the unknown recipient can decrypt this message.
enc_other = gpg(["--armor", "--encrypt", "-r", "stranger@example.net"], entity("Not for you."), OTHER)
messages.append(head("pgp-noKey@x", "pgp not for us") + b'Content-Type: multipart/encrypted; protocol="application/pgp-encrypted"; boundary="ENC"\r\n\r\n'
                + b"--ENC\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n--ENC\r\nContent-Type: application/octet-stream\r\n\r\n"
                + enc_other.replace(b"\n", b"\r\n") + b"--ENC--\r\n")
shutil.rmtree(OTHER)

shutil.rmtree(os.path.join(CACHE, "vmail/crypt"), ignore_errors=True)
time.sleep(0.5)
m = imaplib.IMAP4("127.0.0.1", 31143)
m.login("crypt", "pass")
for msg in messages:
    m.append("INBOX", None, imaplib.Time2Internaldate(time.time()), msg)
m.logout()

shutil.rmtree(HOME, ignore_errors=True)
os.makedirs(HOME)
with open(os.path.join(HOME, "config.toml"), "w") as fh:
    fh.write('[[account]]\nname = "crypt"\n[[account.identity]]\naddress = "test@example.com"\n[account.imap]\nhost = "127.0.0.1"\n'
             'port = 31143\nsecurity = "plain"\nuser = "crypt"\n[account.smtp]\nhost = "127.0.0.1"\nport = 31025\nsecurity = "plain"\n'
             'save_sent = "client"\n[account.auth]\nmethod = "password"\npassword = "pass"\n')
os.chmod(os.path.join(HOME, "config.toml"), 0o600)
env = dict(os.environ, THURN_HOME=HOME, GNUPGHOME=GNUPG)
subprocess.run([THURN, "sync", "--once"], env=env, capture_output=True, timeout=120)


def show(msgid):
    p = subprocess.run([THURN, "show", msgid], env=env, capture_output=True, text=True, timeout=60)
    return p.stdout + p.stderr


print("1. OpenPGP")
out = show("pgp-good@x")
check("[ok]  Good signature (OpenPGP) from Alice <alice@example.com>" in out and "not the sender" not in out and "Signed hello." in out, "good signature")
out = show("pgp-bad@x")
check("[BAD] BAD signature" in out, "tampered text → BAD signature")
out = show("pgp-unknown@x")
check("Signed with a key you don't have" in out, "unknown key reported")
out = show("pgp-mismatch@x")
check("The signer is not the sender shown in From" in out, "signer ≠ From is flagged")
out = show("pgp-enc@x")
check("Encrypted (OpenPGP)" in out and "Secret plans inside." in out and "Good signature" in out, "decrypted, with its signature")
out = show("pgp-noKey@x")
check(out.startswith("[BAD] Encrypted (OpenPGP), cannot decrypt") and "decrypted for display" not in out and "Not for you." not in out, f"not ours: cannot decrypt ({out.splitlines()[:1]})")
print("2. S/MIME")
out = show("smime-good@x")
check("Good signature (S/MIME) from Test User <test@example.com>" in out and "not the sender" not in out and "S/MIME signed hello." in out, f"S/MIME signature ({out.splitlines()[:1]})")
out = show("smime-enc@x")
check("Encrypted (S/MIME)" in out and "S/MIME secret." in out, f"S/MIME decrypted ({out.splitlines()[:1]})")
print("3. inline PGP and privacy")
out = show("inline@x")
check("Inline PGP" in out and "Good signature" in out and "Old style signed text." in out, "inline signature")
code = subprocess.run([THURN, "search", "Secret plans"], env=env, capture_output=True, text=True).stdout
check("pgp encrypted" not in code, "decrypted text is not in the search index")
found = subprocess.run(["grep", "-rl", "Secret plans inside", os.path.join(HOME, "data")], capture_output=True).stdout
check(not found, "decrypted text was never written to disk")

print("4. sending: sign, encrypt, replies, drafts")
import glob, json, urllib.request
MAILPIT = "http://127.0.0.1:31080/api/v1"
EDITOR = f"python3 -I {os.path.join(ROOT, 'scripts/fake_editor.py')}"


def mailpit(path, method="GET"):
    with urllib.request.urlopen(urllib.request.Request(MAILPIT + path, method=method)) as r:
        body = r.read()
    return json.loads(body) if body[:1] in (b"{", b"[") else body


def write(args, answer="y\n", **edits):
    e = dict(env, EDITOR=EDITOR, **{f"FAKE_{k.upper()}": v for k, v in edits.items()})
    e.pop("VISUAL", None)
    p = subprocess.run([THURN, *args], env=e, input=answer, capture_output=True, text=True, timeout=60)
    return p.stdout + p.stderr


def sent_raw():
    """The last message Mailpit got, as thurn sent it (Mailpit's own lines dropped)."""
    msgs = mailpit("/messages?limit=1")["messages"]
    if not msgs:
        return b""
    raw = mailpit(f"/message/{msgs[0]['ID']}/raw")
    return raw[raw.index(b"From: "):] if b"From: " in raw else raw


def roundtrip(raw, msgid):
    """Deliver what was sent back into the test mailbox and read it with thurn."""
    raw = raw.replace(b"Message-ID: <", f"Message-ID: <{msgid}-".encode(), 1)
    c = imaplib.IMAP4("127.0.0.1", 31143)
    c.login("crypt", "pass")
    c.append("INBOX", None, imaplib.Time2Internaldate(time.time()), raw)
    c.logout()
    subprocess.run([THURN, "sync", "--once"], env=env, capture_output=True, timeout=120)
    ids = [l.split("<", 1)[1].split(">")[0] for l in raw.decode(errors="replace").splitlines() if l.lower().startswith("message-id:")]
    return show(ids[0])


mailpit("/messages", "DELETE")
out = write(["compose"], to="alice@example.com", subject="signed pgp", body="Signed by thurn.\n", security="sign pgp")
raw = sent_raw()
check(b"multipart/signed" in raw and b"application/pgp-signature" in raw, f"sent as PGP/MIME signed ({out.strip().splitlines()[-1:]})")
check("signed (OpenPGP" in out, "send summary says it was signed")
out = roundtrip(raw, "rt1")
check("Good signature (OpenPGP) from Test User <test@example.com>" in out and "Signed by thurn." in out, f"its signature verifies ({out.splitlines()[:1]})")

mailpit("/messages", "DELETE")
out = write(["compose"], to="alice@example.com", bcc="carol@example.org", subject="enc pgp", body="Encrypted by thurn.\n",
            security="sign encrypt pgp")
raw = sent_raw()
check(b"multipart/encrypted" in raw and b"Encrypted by thurn" not in raw, "sent PGP/MIME encrypted, no plain text on the wire")
armor = raw[raw.index(b"-----BEGIN PGP MESSAGE"):raw.index(b"-----END PGP MESSAGE-----") + 25].replace(b"\r\n", b"\n")
packets = subprocess.run(["gpg", "--list-packets", "--batch", "--pinentry-mode", "cancel"], input=armor, capture_output=True,
                         env=dict(os.environ, GNUPGHOME=GNUPG)).stdout.decode(errors="replace")
check("keyid 0000000000000000" in packets, "with Bcc, recipients' key ids are hidden")
out = roundtrip(raw, "rt2")
check("Encrypted (OpenPGP)" in out and "Good signature" in out and "Encrypted by thurn." in out, "decrypts (we are encrypt-to-self) and verifies")
sent = [p for p in glob.glob(os.path.join(HOME, "data/mail/crypt/Sent/*/*")) if b"enc pgp" in open(p, "rb").read()]
check(sent and b"Encrypted by thurn" not in open(sent[0], "rb").read() and b"carol@example.org" in open(sent[0], "rb").read(),
      "Sent copy is encrypted and keeps Bcc")

mailpit("/messages", "DELETE")
out = write(["compose"], to="stranger@example.net", subject="no key", body="x\n", security="encrypt pgp")
check("no OpenPGP key for stranger@example.net" in out and not mailpit("/messages")["messages"], "no key for a recipient: refused, nothing sent")

out = write(["compose"], to="test@example.com", subject="smime both", body="S/MIME by thurn.\n", security="sign encrypt smime")
raw = sent_raw()
check(b"application/pkcs7-mime" in raw and b"S/MIME by thurn" not in raw, "sent S/MIME encrypted")
out = roundtrip(raw, "rt3")
check("Encrypted (S/MIME)" in out and "Good signature (S/MIME) from Test User" in out and "S/MIME by thurn." in out,
      f"S/MIME decrypts and verifies ({out.splitlines()[:2]})")

mailpit("/messages", "DELETE")
out = write(["reply", "pgp-enc@x"], body="Replying in secret.\n")
raw = sent_raw()
check(b"multipart/encrypted" in raw and b"Secret plans" not in raw and b"Replying in secret" not in raw,
      "reply to an encrypted message is encrypted (quote included)")
out = roundtrip(raw, "rt4")
check("Replying in secret." in out and "> Secret plans inside." in out, "the reply decrypts, with the quoted text")

out = write(["compose"], answer="p\n", to="alice@example.com", subject="draft enc", body="Draft secret.\n", security="encrypt pgp")
drafts = [p for p in glob.glob(os.path.join(HOME, "data/mail/crypt/Drafts/*/*")) if b"draft enc" in open(p, "rb").read()]
check(drafts and b"multipart/encrypted" in open(drafts[0], "rb").read() and b"Draft secret" not in open(drafts[0], "rb").read(),
      "postponed encrypted draft is stored encrypted")
check(not os.listdir(os.path.join(HOME, "data/tmp")), "editor file removed")

print("5. encrypt when possible, the send-prompt toggle, key lookup")
mailpit("/messages", "DELETE")
out = write(["compose"], to="alice@example.com", subject="auto has key", body="Auto secret.\n", security="auto pgp")
raw = sent_raw()
check("Security: encrypted (OpenPGP)  — every recipient has a key" in out and b"multipart/encrypted" in raw
      and b"Auto secret" not in raw, "auto: every recipient has a key -> encrypted")
mailpit("/messages", "DELETE")
out = write(["compose"], to="stranger@example.net", subject="auto no key", body="Plain text.\n", security="auto pgp")
raw = sent_raw()
check("a recipient has no key" in out and b"Plain text." in raw and b"multipart/encrypted" not in raw,
      "auto: a recipient without a key -> sent unencrypted, and the prompt said so")
mailpit("/messages", "DELETE")
out = write(["compose"], answer="s\ny\n", to="alice@example.com", subject="toggled", body="Toggled.\n", security="none")
raw = sent_raw()
check("Security: signed (OpenPGP)" in out and b"multipart/signed" in raw, "s at the prompt: none -> signed")
cfg_path = os.path.join(HOME, "config.toml")
orig = open(cfg_path).read()
open(cfg_path, "w").write('keyserver = "hkp://127.0.0.1:9"\n' + orig)
t0 = time.time()
p = subprocess.run([THURN, "key", "fetch", "0123456789ABCDEF0123456789ABCDEF01234567"], env=env, capture_output=True, text=True, timeout=120)
check(p.returncode == 1 and "imported" not in p.stdout, f"key fetch from an unreachable keyserver fails cleanly ({time.time() - t0:.0f}s)")
open(cfg_path, "w").write(orig)

print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
