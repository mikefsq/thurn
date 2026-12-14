"""Exercise local calendars and address books across restarts without any accounts."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_paths import CLI


with tempfile.TemporaryDirectory() as tmp:
    home = Path(tmp)
    env = dict(os.environ, THURN_HOME=tmp, THURN_KEYRING="0")

    def run(*args, error=False):
        p = subprocess.run([CLI, *args], env=env, text=True, capture_output=True, timeout=30)
        assert (p.returncode != 0) == error, (args, p.stdout, p.stderr)
        return p.stdout

    def cal(*args, **kwargs):
        return run("calendar", *args, **kwargs)

    def contacts(*args, **kwargs):
        return run("contacts", *args, **kwargs)

    cal("new-local", "Plans", "--color", "#123456")
    cal("new-local", "plans", error=True)
    cal("new-local", "Other")
    assert "Plans [On this computer]" in cal("list")
    cal("add", "Lunch", "2027-03-01 12:00", "--calendar", "Plans", "--repeat", "weekly")
    cal("edit", "Lunch", "--title", "Dinner", "--following", "2027-03-08")
    cal("move", "Dinner", "--to", "Other")
    assert "SUMMARY:Dinner" in cal("show", "Dinner", "--calendar", "Other")
    cal("task-add", "Buy groceries", "--calendar", "Plans", "--due", "2027-03-01")
    cal("task-done", "Buy groceries")
    ics = home / "plans.ics"
    cal("export", "Plans", ics)
    data = ics.read_text()
    assert "SUMMARY:Lunch" in data and "STATUS:COMPLETED" in data and "Dinner" not in data
    cal("delete-calendar", "Plans")
    cal("new-local", "Restored")
    for _ in range(2):
        cal("import", ics, "--calendar", "Restored")
    assert cal("export", "Restored").count("BEGIN:VTODO") == 1
    assert cal("export", "Restored").count("BEGIN:VEVENT") == 1
    cal("delete", "Dinner")
    assert "SUMMARY:Dinner" not in cal("export", "Other")
    cal("sync")

    contacts("new-local", "Friends")
    contacts("new-local", "friends", error=True)
    assert "Friends [On this computer]" in contacts("books")
    contacts("add", "Robin", "robin@example.org", "--book", "Friends")
    contacts("group", "Club", "Robin", "--book", "Friends")
    vcf = home / "friends.vcf"
    data = contacts("export", "--book", "Friends")
    assert data.count("BEGIN:VCARD") == 2 and "robin@example.org" in data
    vcf.write_text(data)
    contacts("delete", "Club")
    contacts("delete", "Robin")
    assert not contacts("export", "--book", "Friends")
    contacts("import", vcf, "--book", "Friends")
    contacts("new-local", "Other")
    contacts("import", vcf, "--book", "Other")
    contacts("delete", "Robin", "--book", "Other")
    assert "robin@example.org" not in contacts("list", "--book", "Other")
    assert "robin@example.org" in contacts("list", "--book", "Friends")
    contacts("sync")
    assert "robin@example.org" in contacts("list")
    assert "Club" in contacts("list")
    assert "SUMMARY:Lunch" in cal("export", "Restored")
    print("Local calendars, tasks, contacts and groups passed")
