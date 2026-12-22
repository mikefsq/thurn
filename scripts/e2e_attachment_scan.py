"""Run the attachment gate against an isolated mailbox and a controlled scanner."""
from email.message import EmailMessage
from email.policy import SMTP
import hashlib
import os
import pty
import select
import socket
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from e2e_lib import profile_env, scaled
from test_paths import CLI


with tempfile.TemporaryDirectory() as tmp:
    home = Path(tmp)
    tools = home / "bin"
    tools.mkdir()
    scanner = tools / "clamscan"
    # Hold the second verdict until the parent verifies that the first file opens.
    scanner.write_text("""#!/bin/sh
echo start >> "$THURN_HOME/starts"
while IFS= read -r file; do
    /bin/cat "$file" >> "$THURN_HOME/submitted"
    echo >> "$THURN_HOME/submitted"
    case "$(/bin/cat "$file")" in
        second) case "$(/bin/cat "$THURN_HOME/verdict" 2>/dev/null)" in
            updated) echo "$file: New-Signature FOUND";;
            failure) echo "$file: scanner failure ERROR";;
            *) echo "$file: OK";;
        esac;;
        infected) echo "$file: Test-Signature FOUND";;
        wait) while [ ! -e "$THURN_HOME/continue" ]; do /bin/sleep 0.05; done; echo "$file: OK";;
        fail) echo "$file: scanner failure ERROR";;
        *) echo "$file: OK";;
    esac
done
""")
    scanner.chmod(0o755)
    env = profile_env(tmp, PATH=str(tools), THURN_CLAMD_CONFIG=str(home / "missing-clamd.conf"))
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

    def seed(i, payload, *siblings, filename=None, mime="application/octet-stream"):
        msg = EmailMessage()
        msg["From"] = "sender@example.org"
        msg["Subject"] = f"scan-{i}"
        msg["Message-ID"] = f"<{i}@example.org>"
        msg.set_content("Attachment")
        maintype, subtype = mime.split("/")
        msg.add_attachment(payload, maintype=maintype, subtype=subtype, filename=filename or f"{i}.bin")
        for n, part in enumerate(siblings, 2):
            msg.add_attachment(part, maintype="application", subtype="octet-stream", filename=f"{i}-{n}.bin")
        raw = msg.as_bytes(policy=SMTP)
        (folder / str(i)).write_bytes(raw)
        db.execute("""INSERT INTO messages(id,folder_id,uid,date,received,sender,recipients,subject,
                   message_id,size,file,body_state,sha256) VALUES(?,1,?,0,?,'s','r','s',?,?,?,1,?)""",
                   (i, i, int(time.time()), f"{i}@example.org", len(raw), str(i), hashlib.sha256(raw).hexdigest()))
        db.execute("INSERT INTO attachments(message,name,type,size) VALUES(?,'a','application/octet-stream',?)", (i, len(payload)))
        db.commit()

    # New profiles leave scanning off even when a scanner is installed.
    seed(1000, b"disabled")
    run("attachments", "1000@example.org", "--save", "1", str(home / "off"))
    run("check")
    assert not (home / "starts").exists()
    db.execute("DELETE FROM attachments WHERE message=1000")
    db.execute("DELETE FROM messages WHERE id=1000")
    db.commit()
    with config.open("a") as f:
        f.write('virus="auto"\n')

    seed(1, b"clean")
    seed(2, b"infected")
    seed(3, b"wait")
    db.execute("INSERT INTO filters(message,scanned) VALUES(1,1)")
    db.commit()
    def save(i, allowed):
        run("attachments", f"{i}@example.org", "--save", "1", str(home / "saved"), expect_success=allowed)

    # Listing, opening and saving must never submit anything to ClamAV.
    # An explicit scan checks every decoded attachment without the envelope.
    seed(7, b"first", b"second")
    log = home / "submitted"
    run("attachments", "7@example.org")
    save(1, False)
    save(7, False)
    run("attachments", "7@example.org", "--open", "1", expect_success=False)
    assert not log.exists() and not (home / "saved").exists()
    assert db.execute("SELECT count(*) FROM malware_scans").fetchone() == (0,)
    with config.open("a") as f:
        f.write("batch_messages=1\n")
    run("check", "--message", "7@example.org")
    save(7, True)
    assert (home / "saved/7.bin").read_bytes() == b"first"
    run("attachments", "7@example.org", "--save", "2", str(home / "saved"))
    assert (home / "saved/7-2.bin").read_bytes() == b"second"
    assert log.read_bytes() == b"first\nsecond\n"
    assert db.execute("SELECT count(*) FROM malware_scans").fetchone() == (1,)

    config.write_text(config.read_text().replace("batch_messages=1", "batch_messages=200"))
    with subprocess.Popen([CLI, "check", "--message", "1@example.org"], env=env) as worker:
        try:
            for _ in range(100):
                if log.read_bytes().endswith(b"wait\n"):
                    break
                time.sleep(.05)
            save(1, True)
            assert worker.poll() is None
        finally:
            (home / "continue").touch()
        assert worker.wait(timeout=10) == 0
    save(2, False)
    assert db.execute("SELECT virus FROM filters WHERE message=2").fetchone() == ("Test-Signature",)
    # A rescan uses one process, starting with the requested message, then
    # paging through full unscanned messages by receipt time, including old mail.
    before = log.read_bytes()
    starts = (home / "starts").read_bytes()
    for i in range(2000, 2203):
        seed(i, str(i).encode())
    db.execute("UPDATE messages SET received=5000-id WHERE id BETWEEN 2000 AND 2202")
    db.commit()
    run("check", "--rescan", "7@example.org")
    assert (home / "starts").read_bytes() == starts + b"start\n"
    assert log.read_bytes() == before + b"first\nsecond\n" + b"".join(f"{i}\n".encode() for i in range(2000, 2199))
    run("check")
    assert log.read_bytes().endswith(b"2199\n2200\n2201\n2202\n")
    db.execute("DELETE FROM malware_scans WHERE digest IN (SELECT sha256 FROM messages WHERE id >= 2000)")
    db.commit()
    config.write_text(config.read_text().replace("batch_messages=200", "batch_messages=250"))
    starts = (home / "starts").read_bytes()
    run("check")
    assert (home / "starts").read_bytes() == starts + b"start\n"
    assert log.read_bytes().endswith(b"".join(f"{i}\n".encode() for i in range(2000, 2203)))
    log.write_bytes(before)
    seed(4, b"fail")
    seed(5, b"separate")
    config.write_text(config.read_text().replace("batch_messages=250", "batch_messages=1"))
    run("check", "--message", "5@example.org")
    assert log.read_bytes() == b"first\nsecond\nclean\nwait\ninfected\nseparate\n"
    # An infected sibling blocks even a clean first file, with one cached verdict.
    seed(6, b"benign", b"infected", b"third")
    run("check", "--message", "6@example.org")
    save(6, False)
    assert not (home / "saved/6.bin").exists()
    assert db.execute("SELECT virus FROM filters WHERE message=6").fetchone() == ("Test-Signature",)
    assert log.read_bytes().endswith(b"benign\ninfected\nthird\n")
    def warning(i):
        return next(line for line in run("show", f"{i}@example.org").splitlines() if "Virus found:" in line)

    assert "“6-2.bin” (attachment 2)" in warning(6) and "6.bin" not in warning(6)
    seed(30, b"infected", b"benign", b"infected", filename="../invoice.pdf")
    run("check", "--message", "30@example.org")
    detail = warning(30)
    assert "“invoice.pdf” (attachment 1)" in detail and "“30-3.bin” (attachment 3)" in detail, detail
    assert "../" not in detail and "30-2.bin" not in detail
    run("attachments", "30@example.org", "--save", "2", str(home / "saved"), expect_success=False)
    seed(31, b"infected", b"fail")
    run("check", "--message", "31@example.org", expect_success=False)
    assert "“31.bin”" in warning(31)
    save(31, False)
    seed(32, b"fail", b"infected")
    run("check", "--message", "32@example.org", expect_success=False)
    assert "“32-2.bin”" in warning(32)
    save(32, False)
    seed(8, b"one", b"fail")
    run("check", "--message", "8@example.org", expect_success=False)
    save(8, False)
    assert not (home / "saved/8.bin").exists()
    assert not db.execute("SELECT 1 FROM malware_scans WHERE digest=(SELECT sha256 FROM messages WHERE id=8)").fetchone()
    # Changing message bytes invalidates the previous clean verdict.
    body = folder / "5"
    changed = body.read_bytes().replace(b"scan-5", b"changed-5")
    body.write_bytes(changed)
    db.execute("UPDATE messages SET sha256=? WHERE id=5", (hashlib.sha256(changed).hexdigest(),))
    db.commit()
    save(5, False)
    assert log.read_bytes().endswith(b"one\nfail\n")
    run("check", "--message", "5@example.org")
    save(5, True)
    assert log.read_bytes().endswith(b"one\nfail\nseparate\n")
    save(4, False)
    run("check", "--message", "4@example.org", expect_success=False)
    save(4, False)

    # Simulate new signatures for the same two decoded files. Only an explicit
    # rescan overrides the clean verdict. A batch size of one limits it to this message.
    before = log.read_bytes()
    verdict = home / "verdict"
    verdict.write_text("updated")
    run("check", "--message", "7@example.org")
    assert log.read_bytes() == before
    seed(9, b"unrelated")
    run("check", "--rescan", "7@example.org", expect_success=False)
    assert log.read_bytes() == before + b"first\nsecond\n"
    def cached():
        return db.execute("SELECT signature FROM malware_scans WHERE digest=(SELECT sha256 FROM messages WHERE id=7)").fetchone()
    assert cached() == ("New-Signature",)
    assert "“7-2.bin”" in warning(7)
    save(7, False)
    verdict.write_text("failure")
    run("check", "--rescan", "7@example.org", expect_success=False)
    assert cached() == ("New-Signature",)
    verdict.unlink()
    run("check", "--rescan", "7@example.org")
    assert cached() == (None,)
    assert "Virus found:" not in run("show", "7@example.org")
    save(7, True)
    verdict.write_text("failure")
    run("check", "--rescan", "7@example.org", expect_success=False)
    assert cached() is None
    save(7, False)
    verdict.unlink()

    if sys.platform.startswith("linux"):
        # Record desktop handoffs without ever running a real viewer.
        opener = tools / "xdg-open"
        opener.write_text('#!/bin/sh\necho "${1##*/}" >> "$THURN_HOME/opened"\n')
        opener.chmod(0o700)
        opened = home / "opened"
        for i, (name, mime, data) in enumerate([
            ("report.pdf.sh", "application/pdf", b"script"),
            ("launch.desktop", "application/octet-stream", b"launcher"),
            ("innocent.txt", "application/x-executable", b"binary"),
            ("renamed.png", "image/png", b"\x7fELF"),
            ("notes.txt", "text/plain", b"#!/bin/sh\n"),
            ("link.pdf", "application/pdf", b"# comment\n[Desktop Entry]\nType=Link"),
        ], 10):
            seed(i, data, filename=name, mime=mime)
            run("check", "--message", f"{i}@example.org")
            run("attachments", f"{i}@example.org", "--open", "1", expect_success=False)
            save(i, True)
            saved = home / "saved" / name
            assert saved.read_bytes() == data and not saved.stat().st_mode & 0o111
        for i, (name, mime, data) in enumerate([
            ("report.pdf", "application/pdf", b"%PDF-1.7"),
            ("photo.png", "image/png", b"\x89PNG\r\n"),
        ], 20):
            seed(i, data, filename=name, mime=mime)
            run("check", "--message", f"{i}@example.org")
            run("attachments", f"{i}@example.org", "--open", "1")
        for _ in range(100):
            if opened.exists() and len(opened.read_text().splitlines()) >= 2:
                break
            time.sleep(.02)
        assert sorted(opened.read_text().splitlines()) == ["photo.png", "report.pdf"]

    # A missing scanner leaves the verdict unknown. Terminal confirmation applies to one file
    # only.
    scanner.unlink()
    run("check", "--rescan", "1@example.org", expect_success=False)
    save(1, False)
    run("check", "--rescan", "2@example.org", expect_success=False)
    assert db.execute("SELECT signature FROM malware_scans WHERE digest=(SELECT sha256 FROM messages WHERE id=2)").fetchone() == ("Test-Signature",)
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
                    return child.wait(timeout=scaled(15))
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
    config.write_text(config.read_text().replace('virus="auto"', 'virus="off"'))
    save(4, True)
    if sys.platform.startswith("linux"):
        run("attachments", "13@example.org", "--open", "1", expect_success=False)
    print("Explicit scans, signature changes, rescans, manual batches and attachment access checks passed.")

    # Test forced modes independently of the host. A failed daemon probe is
    # allowed to fall back only for an automatic manual request.
    calls = home / "calls"
    scanner.write_text('''#!/bin/sh
echo console >> "$THURN_HOME/calls"
while IFS= read -r file; do echo "$file: OK"; done
''')
    scanner.chmod(0o755)
    def mode(value):
        config.write_text(config.read_text().split('virus=')[0] + f'virus="{value}"\nbatch_messages=1\n')
        calls.write_text("")
    for value, expected in [("daemon", []), ("console", ["console"]), ("auto", ["console"])]:
        mode(value)
        run("check", "--rescan", "7@example.org", expect_success=value != "daemon")
        assert calls.read_text().splitlines() == expected

    # Drop the socket after the second attachment. Auto must neither retry
    # in console mode nor turn a partial result into a clean message.
    mode("auto")
    assert cached() == (None,)
    seed(2500, b"next")
    seed(2501, b"oversized")
    config.write_text(config.read_text().replace("batch_messages=1", "batch_messages=3"))
    with socket.create_server(("127.0.0.1", 0)) as server:
        server.settimeout(5)
        conf = home / "clamd.conf"
        conf.write_text(f"TCPAddr 127.0.0.1\nTCPSocket {server.getsockname()[1]}\n")
        with subprocess.Popen([CLI, "check", "--rescan", "7@example.org"],
                              env=dict(env, THURN_CLAMD_CONFIG=str(conf)), stderr=subprocess.PIPE) as worker:
            conn, _ = server.accept()
            conn.settimeout(5)
            with conn, conn.makefile("rb") as reader:
                assert reader.read(17) == b"zIDSESSION\0zPING\0"
                conn.sendall(b"1: PONG\0")
                for payload in [b"first", b"second"]:
                    assert reader.read(10) == b"zINSTREAM\0"
                    assert reader.read(4) == len(payload).to_bytes(4, "big")
                    assert reader.read(len(payload)) == payload
                    assert reader.read(4) == bytes(4)
                    if payload == b"first":
                        conn.sendall(b"2: stream: OK\0")
            # Reject the second message for size. Both errors must leave
            # the following file on a fresh connection with fresh request IDs.
            for payload, reply in [(b"oversized", b"2: INSTREAM size limit exceeded. ERROR\0"),
                                   (b"next", b"2: stream: OK\0")]:
                conn, _ = server.accept()
                conn.settimeout(5)
                with conn, conn.makefile("rb") as reader:
                    assert reader.read(17) == b"zIDSESSION\0zPING\0"
                    conn.sendall(b"1: PONG\0")
                    assert reader.read(10) == b"zINSTREAM\0"
                    assert reader.read(4) == len(payload).to_bytes(4, "big")
                    assert reader.read(len(payload)) == payload
                    assert reader.read(4) == bytes(4)
                    conn.sendall(reply)
            assert worker.wait(timeout=scaled(15)) != 0
            assert b"could not finish scanning 2 message" in worker.stderr.read()
    assert cached() is None and not calls.read_text()
    assert db.execute("SELECT signature FROM malware_scans WHERE digest=(SELECT sha256 FROM messages WHERE id=2501)").fetchone() is None
    assert db.execute("SELECT signature FROM malware_scans WHERE digest=(SELECT sha256 FROM messages WHERE id=2500)").fetchone() == (None,)
    print("Dropped and oversized streams stayed unchecked. The next message passed without console fallback.")
    if os.environ.get("THURN_TEST_CLAMAV"):
        import shutil
        del env["THURN_CLAMD_CONFIG"]
        actual = shutil.which("clamscan")
        assert actual
        scanner.write_text(f'''#!/bin/sh
echo "clamscan $1" >> "$THURN_HOME/calls"
exec "{actual}" "$@"
''')
        for value in ["console", "daemon", "auto"]:
            mode(value)
            config.write_text(config.read_text().replace("batch_messages=1", "batch_messages=3"))
            for i in (3000, 3001, 3002):
                seed(i, b"document one", b"document two")
            run("check", "--rescan", "3000@example.org")
            lines = calls.read_text().splitlines()
            expected = ["clamscan --stdout"] if value == "console" else []
            assert lines == expected, lines
            assert db.execute("SELECT count(*) FROM messages m JOIN malware_scans s ON s.digest=m.sha256 WHERE m.id>=3000 AND s.signature IS NULL").fetchone() == (3,)
            db.execute("DELETE FROM attachments WHERE message>=3000")
            db.execute("DELETE FROM messages WHERE id>=3000")
            db.commit()
            print(f"Installed ClamAV {value} passed for three messages / six attachments.")
