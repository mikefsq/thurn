"""Run the attachment gate against an isolated mailbox and a controlled scanner."""
from email.message import EmailMessage
from email.policy import SMTP
import hashlib
import os
import pty
import select
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CLI


with tempfile.TemporaryDirectory() as tmp:
    home = Path(tmp)
    tools = home / "bin"
    tools.mkdir()
    (tools / "stdbuf").symlink_to("/usr/bin/stdbuf")
    scanner = tools / "clamscan"
    # Hold the second verdict until the parent verifies that the first file opens.
    scanner.write_text("""#!/bin/sh
while IFS= read -r file; do
    case "$(/bin/cat "$file")" in
        infected) echo "$file: Test-Signature FOUND";;
        wait) while [ ! -e "$THURN_HOME/continue" ]; do /bin/sleep 0.05; done; echo "$file: OK";;
        fail) echo "$file: scanner failure ERROR";;
        *) echo "$file: OK";;
    esac
done
""")
    scanner.chmod(0o755)
    env = dict(os.environ, THURN_HOME=tmp, PATH=str(tools))
    config = home / "config.toml"
    config.write_text('[[account]]\nname="test"\n[[account.identity]]\naddress="test@example.org"\n'
                      '[account.imap]\nhost="localhost"\nuser="test"\n[account.auth]\nmethod="password"\n'
                      'password="fixture"\n[filters]\nspam="off"\n')
    config.chmod(0o600)

    def run(*args, expect_success=True):
        r = subprocess.run([CLI, *args], env=env, capture_output=True, text=True, timeout=15)
        assert (r.returncode == 0) == expect_success, (args, r.stdout, r.stderr)
        return r.stdout

    run("check")
    db = sqlite3.connect(home / "data/thurn.db")
    db.execute("INSERT INTO folders(id,account,name,dir) VALUES(1,'test','INBOX','test/INBOX')")
    folder = home / "data/mail/test/INBOX"
    folder.mkdir(parents=True, exist_ok=True)

    def seed(i, payload):
        msg = EmailMessage()
        msg["From"] = "sender@example.org"
        msg["Subject"] = f"scan-{i}"
        msg["Message-ID"] = f"<{i}@example.org>"
        msg.set_content("Attachment")
        msg.add_attachment(payload, maintype="application", subtype="octet-stream", filename=f"{i}.bin")
        raw = msg.as_bytes(policy=SMTP)
        (folder / str(i)).write_bytes(raw)
        db.execute("""INSERT INTO messages(id,folder_id,uid,date,received,sender,recipients,subject,
                   message_id,size,file,body_state,sha256) VALUES(?,1,?,0,?,'s','r','s',?,?,?,1,?)""",
                   (i, i, int(time.time()), f"{i}@example.org", len(raw), str(i), hashlib.sha256(raw).hexdigest()))
        db.execute("INSERT INTO attachments(message,name,type,size) VALUES(?,'a','application/octet-stream',?)", (i, len(payload)))
        db.commit()

    seed(1, b"clean")
    seed(2, b"infected")
    seed(3, b"wait")
    db.execute("INSERT INTO filters(message,scanned) VALUES(1,1)")
    db.commit()
    def save(i, allowed):
        run("attachments", f"{i}@example.org", "--save", "1", str(home / "saved"), expect_success=allowed)

    save(1, False)
    with subprocess.Popen([CLI, "check", "--message", "1@example.org"], env=env) as worker:
        try:
            for _ in range(100):
                if db.execute("SELECT count(*) FROM malware_scans").fetchone()[0]:
                    break
                time.sleep(.05)
            save(1, True)
            assert worker.poll() is None
        finally:
            (home / "continue").touch()
        assert worker.wait(timeout=10) == 0
    save(2, False)
    assert db.execute("SELECT virus FROM filters WHERE message=2").fetchone() == ("Test-Signature",)
    seed(4, b"fail")
    seed(5, b"separate")
    with config.open("a") as f:
        f.write("batch_mib=0\n")
    run("check", "--message", "5@example.org")
    # Changing message bytes invalidates the previous clean verdict.
    body = folder / "5"
    changed = body.read_bytes().replace(b"scan-5", b"changed-5")
    body.write_bytes(changed)
    db.execute("UPDATE messages SET sha256=? WHERE id=5", (hashlib.sha256(changed).hexdigest(),))
    db.commit()
    save(5, False)
    save(4, False)
    run("check", "--message", "4@example.org", expect_success=False)
    save(4, False)
    # A missing scanner leaves the verdict unknown. Terminal confirmation applies to one file
    # only.
    scanner.unlink()
    dest = home / "confirmed"
    cmd = [CLI, "attachments", "4@example.org", "--save", "1", dest]
    piped = subprocess.run(cmd, env=env, input="yes\n", text=True, capture_output=True, timeout=5)
    assert piped.returncode and "interactive terminal" in piped.stderr and not dest.exists()
    save(2, False)  # Known infection remains blocked even without the scanner.

    def answer_once(answer, before_answer=None):
        master, slave = pty.openpty()
        try:
            with subprocess.Popen(cmd, env=env, stdin=slave, stderr=slave, stdout=subprocess.PIPE) as child:
                try:
                    prompt = b""
                    while b"Type yes" not in prompt:
                        assert select.select([master], [], [], 5)[0], prompt
                        prompt += os.read(master, 4096)
                    assert b"ClamAV is unavailable" in prompt and b"4.bin" in prompt
                    if before_answer:
                        before_answer()
                    os.write(master, answer + b"\n")
                    return child.wait(timeout=5)
                finally:
                    if child.poll() is None:
                        child.kill()
        finally:
            os.close(slave)
            os.close(master)

    assert answer_once(b"") != 0 and not dest.exists()
    assert answer_once(b"yes") == 0 and (dest / "4.bin").read_bytes() == b"fail"
    save(4, False)
    (dest / "4.bin").unlink()

    def record_infection():
        digest = hashlib.sha256((folder / "4").read_bytes()).hexdigest()
        db.execute("INSERT INTO malware_scans(digest, signature) VALUES(?, ?)", (digest, "Late-Test-Signature"))
        db.commit()

    assert answer_once(b"yes", record_infection) != 0 and not list(dest.iterdir())
    with config.open("a") as f:
        f.write('virus="off"\n')
    save(4, True)
    print("Attachment scan gates and early release passed.")
