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

    cal("new-local", "Plans", "--color", "#123456", "--mixed")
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
    cal("delete-calendar", "Plans", error=True)
    cal("delete-calendar", "Plans", "--remove-contents")
    cal("new-local", "Restored", "--mixed")
    for _ in range(2):
        cal("import", ics, "--calendar", "Restored")
    assert cal("export", "Restored").count("BEGIN:VTODO") == 1
    assert cal("export", "Restored").count("BEGIN:VEVENT") == 1
    cal("delete", "Dinner")
    assert "SUMMARY:Dinner" not in cal("export", "Other")
    cal("new-task-list", "Personal")
    cal("new-task-list", "Work")
    cal("task-add", "Wrong", "--calendar", "Other", error=True)
    cal("add", "Wrong", "2027-03-01", "--calendar", "Personal", error=True)
    cal("default-task-list", "Work")
    cal("default-calendar", "Other")
    cal("rename-calendar", "Work", "Office")
    cal("rename-calendar", "Other", "Meetings")
    ics.write_text("BEGIN:VCALENDAR\nBEGIN:VTODO\nUID:todo-only\nSUMMARY:Imported task\nEND:VTODO\nEND:VCALENDAR")
    assert "Office" in cal("import", ics)
    assert "Imported task" in cal("tasks", "--calendar", "Office")
    assert "Office" in cal("task-add", "Follow up")
    assert "Follow up" in cal("tasks", "--calendar", "Office")
    assert "Follow up" not in cal("tasks", "--calendar", "Personal")
    cal("task-add", "First step", "--parent", "Follow up", "--order", "-5",
        "--start", "2027-02-01 11:30", "--planned", "2027-02-02", "--priority", "3")
    cal("task-add", "Second step", "--parent", "Follow up", "--order", "8")
    cal("task-edit", "Follow up", "--parent", "First step", error=True)
    cal("task-delete", "Follow up", error=True)
    assert "Missing parent" not in cal("tasks")
    cal("task-edit", "First step", "--title", "Review", "--notes", "Keep the notes")
    tree = cal("tasks")
    assert "Follow up [Office]\n  [ ] Review [Office]\n  [ ] Second step" in tree, tree
    cal("task-move", "Follow up", "--to", "Personal")
    assert "Review" not in cal("tasks", "--calendar", "Office")
    assert "  [ ] Review" in cal("tasks", "--calendar", "Personal")
    cal("task-move", "Follow up", "--to", "Office")
    cal("task-edit", "Review", "--parent", "-", "--start", "-")
    cal("task-delete", "Second step")
    assert "Second step" not in cal("tasks")
    assert "Meetings" in cal("add", "Standup", "2027-03-02 12:00")
    cal("delete-calendar", "Office", "--remove-contents")
    cal("new-task-list", "Office")
    cal("task-add", "Must not silently redirect", error=True)
    cal("delete-calendar", "Meetings", "--remove-contents")
    cal("add", "Must not silently redirect", "2027-03-03", error=True)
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
