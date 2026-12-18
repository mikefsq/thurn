"""Test the CLI lifecycle of standalone CardDAV and CalDAV accounts against Radicale,
including removal of cached data.

Usage: python3 -I -u scripts/e2e_dav_accounts.py
"""
import os, shutil, sys, tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_lib as lib
from e2e_lib import Checks, DAV
from test_paths import PASSWORD_COMMAND

check = Checks()


home = tempfile.mkdtemp(prefix="thurn-davacct-")
open(os.path.join(home, "config.toml"), "w").close()
os.chmod(os.path.join(home, "config.toml"), 0o600)


def run(*args):
    return lib.run(home, *args, env={"TZ": "UTC", "THURN_TEST_PASSWORD": "pass"})


print("== adding (no mail account at all)")
code, out = run("account", "add-dav", "Home contacts", "carddav", f"{DAV}/", "test", "--password-cmd", PASSWORD_COMMAND)
check(code == 0 and "Added contacts account" in out, f"add contacts account → {out!r}")
code, out = run("account", "add-dav", "Home calendars", "caldav", f"{DAV}/", "test", "--password-cmd", PASSWORD_COMMAND)
check(code == 0 and "Added calendars account" in out, f"add calendars account → {out!r}")
code, out = run("account", "add-dav", "Home calendars", "caldav", f"{DAV}/", "test")
check(code != 0 and "two accounts are named" in out, f"names are unique → {out!r}")
code, out = run("account", "list")
check("Home contacts  Contacts (CardDAV)" in out and "Home calendars  Calendars (CalDAV)" in out, f"listed → {out!r}")

print("== using them")
code, out = run("contacts", "sync")
check(code == 0 and "Home contacts:" in out, f"contacts sync → {out!r}")
code, out = run("contacts", "add", "Dav Only", "davonly@example.org")
check(code == 0 and "added Dav Only" in out, f"add a contact → {out!r}")
code, out = run("calendar", "sync")
check(code == 0 and "Home calendars:" in out, f"calendar sync → {out!r}")
code, out = run("calendar", "list")
check("Calendar [Home calendars]" in out, f"its calendar → {out!r}")
code, out = run("calendar", "add", "From a DAV-only account", "2026-12-21 10:00")
check(code == 0, f"add an event → {out!r}")
code, out = run("calendar", "agenda", "2026-12-21", "1")
check("From a DAV-only account [Calendar]" in out, f"and shown → {out!r}")
code, out = run("calendar", "delete", "From a DAV-only account")
code, out = run("contacts", "delete", "Dav Only")

print("== removing")
code, out = run("account", "remove", "Home calendars", "--purge", "--force")
check(code == 0, f"remove → {out!r}")
code, out = run("calendar", "list")
check("Home calendars" not in out, f"its calendars are gone here too → {out!r}")
code, out = run("account", "list")
check("Home contacts" in out and "Home calendars" not in out, "the other stays")

shutil.rmtree(home)
check.finish()
