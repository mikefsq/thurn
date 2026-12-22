"""Exercise CLI archive actions and flag collisions on private, disposable Maildirs."""
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))
from e2e_lib import profile_env
from test_paths import CLI


with tempfile.TemporaryDirectory() as tmp:
    home = Path(tmp)
    source = home / "Source"
    archive = home / "Archive"
    for sub in ("cur", "new", "tmp"):
        (source / sub).mkdir(parents=True)
    env = profile_env(tmp)

    def run(*args, error=None):
        p = subprocess.run([CLI, *args], env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30)
        if error:
            assert p.returncode and error in p.stderr, (args, p.stdout, p.stderr)
        else:
            assert p.returncode == 0, (args, p.stdout, p.stderr)
        return p.stdout

    run("account", "add-local", "First", str(source))
    run("account", "add-local", "Disk", str(archive), "--create")
    assert str(archive) in run("account", "list")
    run("account", "test", "Disk")
    local = tomllib.loads((home / "config.toml").read_text())["local"]
    first, disk = (a["id"] for a in local)
    assert first != disk
    run("account", "test", disk)
    mid = "one@example.org"
    one = b"Message-ID: <one@example.org>\r\nSubject: Archive fixture\r\n\r\nFirst message"
    two = b"Message-ID: <two@example.org>\r\nSubject: Different fixture\r\n\r\nSecond message"
    unread = source / "new/test"
    seen = source / "cur/test:2,S"
    unread.write_bytes(one)
    run("sync", "--once")
    db = sqlite3.connect(home / "data/thurn.db")

    def records(message_id):
        return db.execute("""
            SELECT m.id, f.account, f.name, m.flags, m.synced_flags
            FROM messages m JOIN folders f ON f.id=m.folder_id
            WHERE m.message_id=? ORDER BY m.id
        """, (message_id,)).fetchall()

    [(original, _, _, flags, _)] = records(mid)
    assert flags == 0
    seen.write_bytes(two)
    for indexed in (False, True):
        if indexed:
            run("sync", "--once")
            assert len(records("two@example.org")) == 1
        run("folder", "read", "First", "INBOX", error="File exists")
        assert unread.read_bytes() == one and seen.read_bytes() == two
        assert records(mid) == [(original, first, "INBOX", 0, 0)]
    other = source / "cur/other:2,S"
    seen.rename(other)
    run("sync", "--once")
    assert "1 marked read" in run("folder", "read", "First", "INBOX")
    assert seen.read_bytes() == one and other.read_bytes() == two
    assert "0 marked read" in run("folder", "read", "First", "INBOX")
    stored = records(mid)[0]
    assert stored[0] == original and stored[3] == stored[4] != 0

    run("folder", "new", "Disk", "Saved")
    run("archive", mid, "--to-local", "Disk", "--folder", "Saved", "--copy")
    assert [p.read_bytes() for p in (archive / ".Saved/cur").iterdir()] == [one]
    run("delete", mid, error="Multiple messages share")
    assert len(records(mid)) == 2 and seen.read_bytes() == one
    run("tag", mid, "+Important", error="Multiple messages share")
    run("tag", "--local-id", str(original), "+Important")
    assert "Tags: $label1" in run("show", "--record", "--local-id", str(original))
    exact = ["--local-id", str(original)]
    run("archive", *exact, "--to-local", "Disk", "--folder", "Saved")
    assert not seen.exists() and other.read_bytes() == two
    assert [p.read_bytes() for p in (archive / ".Saved/cur").iterdir()] == [one]
    [(saved, account, folder, _, _)] = records(mid)
    assert (account, folder) == (disk, "Saved")
    run("archive", mid, "--to-local", "Disk", "--folder", "Saved", error="already in the destination")
    assert "already complete" in run("complete", mid)
    run("move", mid, "INBOX")
    assert records(mid)[0][2] == "INBOX"
    run("archive", mid)
    assert records(mid)[0][:3] == (saved, disk, "Archive")
    run("delete", mid)
    assert records(mid)[0][2] == "Trash"
    assert [p.read_bytes() for p in (archive / ".Trash/cur").iterdir()] == [one]
    run("delete", "--local-id", str(saved))
    assert not records(mid) and not list((archive / ".Trash/cur").iterdir())
    assert other.read_bytes() == two
    run("account", "remove", "First", "--purge")
    assert other.read_bytes() == two and not records("two@example.org")
    db.close()
    print("Local archive collision, copy, move, archive, and delete passed")
