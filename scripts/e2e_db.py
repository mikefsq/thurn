"""Check, clean and compact a disposable Thurn profile without network access."""
import fcntl
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_paths import CLI


with tempfile.TemporaryDirectory() as tmp:
    home = Path(tmp)
    env = dict(os.environ, THURN_HOME=tmp, THURN_KEYRING="0")
    config = home / "config.toml"
    database = home / "data/thurn.db"

    def run(*args, answer="", error=False, profile=home):
        p = subprocess.run([CLI, *args], env=dict(env, THURN_HOME=str(profile)), text=True, capture_output=True,
                           input=answer, timeout=30)
        assert (p.returncode != 0) == error, (args, p.stdout, p.stderr)
        return p.stderr if error else p.stdout

    for action in ("check", "clean", "vacuum"):
        run("db", action, error=True)
    assert not database.exists() and not config.exists()
    run("calendar", "new-local", "Plans")
    run("calendar", "add", "Lunch", "2027-02-01 12:00", "--calendar", "Plans")
    run("contacts", "new-local", "Friends")
    run("contacts", "add", "Robin", "robin@example.org", "--book", "Friends")
    config.write_text("""
        [[account]]
        id = "disabled"
        display_name = "former"
        mail_enabled = false
        identity = [{address="me@example.org"}]
        imap = {host="imap.example.org", user="me"}
        auth = {method="password"}
        [[dav]]
        name = "dav"
        kind = "caldav"
        enabled = false
        user = "me"
        url = "https://example.org/"
    """)
    # Model two supported schema-7 revisions on copies of a populated profile.
    # Both include a removed renderer setting and a saved search.
    original = database.read_bytes()
    settings = config.read_text() + """
        [view]
        html_renderer = "webkit"
        mark_read_seconds = 4
        [compose]
        format = "rich"
        [[search]]
        name = "Important"
        query = "is:flagged"
    """
    for revision in (1, 2):
        with tempfile.TemporaryDirectory() as folder:
            copy = Path(folder) / "copy"
            shutil.copytree(home, copy)
            (copy / "config.toml").write_text(settings)
            db = sqlite3.connect(copy / "data/thurn.db")
            db.executescript("""
                INSERT INTO account_state VALUES ('disabled','cursor','keep');
                INSERT INTO folders(account,name,dir) VALUES ('disabled','INBOX','disabled');
                INSERT INTO messages(folder_id,uid,date,sender,recipients,subject,size,file)
                  SELECT id,1,0,'a','b','keep me',1,'cur/one' FROM folders WHERE account='disabled';
                DROP INDEX messages_dirty_flags;
                DROP TRIGGER snippet_evicted;
                DROP TABLE message_snippets;
            """)
            if revision == 1:
                db.executescript("""
                    ALTER TABLE events DROP COLUMN graph_versions;
                    ALTER TABLE events DROP COLUMN jmap_json;
                    ALTER TABLE cards DROP COLUMN seen;
                    ALTER TABLE events DROP COLUMN seen;
                """)
            cookie = db.execute("PRAGMA schema_version").fetchone()[0]
            db.execute("UPDATE meta SET value=? WHERE key='schema_revision'", (f"{revision}:{cookie}",))
            db.commit()
            db.close()
            for restart in range(2):
                assert "Lunch" in run("calendar", "show", "Lunch", profile=copy)
                assert "robin@example.org" in run("contacts", "list", profile=copy)
                assert (copy / "config.toml").read_text() == settings
                db = sqlite3.connect(copy / "data/thurn.db")
                assert db.execute("SELECT subject FROM messages").fetchall() == [("keep me",)]
                assert db.execute("SELECT * FROM account_state WHERE account='disabled'").fetchall() == [
                    ("disabled", "cursor", "keep")]
                db.execute("SELECT graph_versions, jmap_json, seen FROM events")
                db.execute("SELECT seen FROM cards")
                db.execute("SELECT excerpt FROM message_snippets")
                db.execute("SELECT folder_id FROM messages INDEXED BY messages_dirty_flags WHERE flags != synced_flags")
                current = db.execute("SELECT value FROM meta WHERE key='schema_revision'").fetchone()[0]
                if restart:
                    assert current == upgraded
                else:
                    upgraded = current
                    assert upgraded != f"{revision}:{cookie}"
                db.close()
        assert database.read_bytes() == original
    print("Copied legacy profiles upgraded and reopened with mail, settings, calendars and contacts intact")
    message = home / "data/mail/former/cur/one"
    message.parent.mkdir(parents=True)
    message.write_text("Subject: Test\n\nKeep this file.")
    db = sqlite3.connect(database)
    db.executescript("""
        INSERT INTO folders(account,name,dir) VALUES
          ('former','INBOX','former'),('disabled','INBOX','disabled'),
          ('detached','INBOX','/archive'),('moving','INBOX','moving');
        INSERT INTO account_state VALUES
          ('moving','mail_move','unfinished'),('metadata','cursor','old');
        INSERT INTO messages(folder_id,uid,date,sender,recipients,subject,size,file)
          SELECT id,1,0,'a','b','test',1,'cur/one' FROM folders;
        INSERT INTO calendars(account,url,name) VALUES
          ('dav','dav','Remote'),('#subscriptions','url','Holidays'),('former','old','Old');
        INSERT INTO events(calendar,url,etag,data)
          SELECT id,'test','','test' FROM calendars WHERE account='former';
        INSERT INTO books(account,url,name) VALUES ('former','old','Old');
        INSERT INTO cards(book,url,etag,data)
          SELECT id,'test','',hex(zeroblob(524288)) FROM books WHERE account='former';
        INSERT INTO outbox(account,draft_id,digest,send_at,state)
          VALUES ('former','draft','test',0,'scheduled');
    """)
    tokens = home / "data/tokens"
    tokens.mkdir(exist_ok=True)
    token = '{"access_token":"fixture-access","refresh_token":"fixture-refresh","expires_at":1}'
    keep = ["disabled.json", "disabled.graph-m.json", "dav.json"]
    remove = ["former.json", "former.graph-kc.json", "former.graph-t.tmp"]
    for name in keep + remove:
        (tokens / name).write_text(token)
    (tokens / "notes.json").write_text('{"data": 1}')
    (tokens / "link.json").symlink_to(tokens / keep[0])
    check = run("db", "check")
    assert "Orphaned saved sign-ins: 3" in check and "fixture-access" not in check
    assert all(name in check for name in remove)
    assert "2 (1 indexed messages)" in check and "outbox entries 1" in check, check
    assert "address books 1, cards 1, calendars 1, events and tasks 1" in check
    for answer in ("", "no\n", "yesterday\n"):
        assert "No records deleted" in run("db", "clean", answer=answer)
    with (home / "data/mail-sync.lock").open() as lock:
        fcntl.flock(lock, fcntl.LOCK_SH)
        assert run("db", "check") == check
        for action in ("clean", "vacuum"):
            assert "stop syncing" in run("db", action, answer="yes\n", error=True)
    original = config.read_text()
    config.unlink()
    run("db", "clean", answer="yes\n", error=True)
    assert not config.exists()
    config.write_text("[invalid")
    run("db", "clean", answer="yes\n", error=True)
    config.write_text(original)

    # Write through another connection while the CLI waits for confirmation.
    for change in ("config", "db", "credential"):
        with subprocess.Popen([CLI, "db", "clean"], env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as p:
            for line in p.stdout:
                if "Maildir files" in line:
                    break
            assert "Maildir files" in line
            if change == "config":
                config.write_text(original + "\n# changed\n")
            elif change == "credential":
                (tokens / remove[0]).write_text(token + " ")
            else:
                with db:
                    db.execute("UPDATE account_state SET value='new' WHERE account='metadata'")
            out, err = p.communicate("yes\n", timeout=10)
            expected = "Saved sign-ins changed" if change == "credential" else "Profile changed"
            assert p.returncode and expected in err, (out, err)
            config.write_text(original)

    db.executescript("""
        CREATE TRIGGER fail_last BEFORE DELETE ON account_state WHEN old.account='metadata'
        BEGIN SELECT raise(ABORT,'rollback test'); END;
    """)
    assert "rollback test" in run("db", "clean", answer="yes\n", error=True)
    db.executescript("DROP TRIGGER fail_last;")
    assert "2 (1 indexed messages)" in run("db", "check")
    assert all((tokens / name).is_file() for name in remove)
    assert "Removed SQLite records" in run("db", "clean", answer="yes\n")
    assert all(not (tokens / name).exists() for name in remove)
    assert all((tokens / name).is_file() for name in keep + ["notes.json", "link.json"])
    # Simulate a previous version removing all SQLite rows before the credentials.
    leftover = tokens / "old.graph-s.json"
    leftover.write_text(token)
    assert "old.graph-s.json" in run("db", "clean", answer="no\n")
    assert leftover.exists()
    assert "Deleted saved sign-ins: 1" in run("db", "clean", answer="yes\n")
    assert not leftover.exists()
    assert "No orphaned" in run("db", "clean")
    pages = db.execute("PRAGMA page_count").fetchone()[0]
    assert "Database size before" in run("db", "vacuum")
    assert db.execute("PRAGMA page_count").fetchone()[0] < pages
    assert "No orphaned" in run("db", "check")
    assert message.read_text().endswith("Keep this file.")
    assert db.execute("SELECT count(*) FROM messages").fetchone() == (3,)
    assert db.execute("SELECT count(*) FROM outbox").fetchone() == (0,)
    assert db.execute("SELECT count(*) FROM cards").fetchone() == (1,)
    assert db.execute("SELECT count(*) FROM events").fetchone() == (1,)
    assert db.execute("SELECT count(*) FROM calendars").fetchone() == (3,)
    # Remove the synthetic recovery journal before normal startup tries to replay it.
    with db:
        assert db.execute("DELETE FROM account_state WHERE key='mail_move'").rowcount == 1
    assert "Lunch" in run("calendar", "export", "Plans")
    assert "robin@example.org" in run("contacts", "export", "--book", "Friends")
    db.executescript("PRAGMA foreign_keys=OFF; INSERT INTO remote_ids VALUES(99999,1,'broken');")
    assert "foreign key violations" in run("db", "check", error=True)
    db.close()
print("Database maintenance passed")
