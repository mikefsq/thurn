"""Test a Linux desktop build with a private D-Bus and a loopback Graph server.

Run with python3 -I scripts/e2e_background.py [--release] [--gtk-tests | --gtk-smoke] [--profile SECONDS].
Builds both programs with --features graph-fixture --target-dir target/fixture.
Only the disposable Thurn process sees the simulated desktop and power events.
"""
import argparse
import json
import mmap
import os
from pathlib import Path
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timedelta, timezone
from urllib.parse import urlsplit

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

sys.path.insert(0, str(Path(__file__).resolve().parent))
from e2e_lib import profile_env, serve
from e2e_graph_mail import Mailbox, message
from profile_thurn import sample, TICKS
import fixture
from fixture import ROOT

# No activation of desktop portals, real keyrings or system daemons.
BUS = """<busconfig>
<type>session</type><listen>unix:tmpdir=/tmp</listen>
<policy context="default">
  <allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/>
</policy></busconfig>"""
NM = "org.freedesktop.NetworkManager"
PROPS = "org.freedesktop.DBus.Properties"
NOTIFY = "org.freedesktop.Notifications"
WATCHER = "org.kde.StatusNotifierWatcher"


class Network(dbus.service.Object):
    online = True
    queried = False

    def state(self):
        return {"State": dbus.UInt32(70 if self.online else 20),
                "Connectivity": dbus.UInt32(4 if self.online else 1),
                "Metered": dbus.UInt32(2)}

    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        self.queried = True
        return self.state()

    @dbus.service.signal(PROPS, signature="sa{sv}as")
    def PropertiesChanged(self, interface, changed, invalidated):
        pass

    def change(self, online):
        self.online = online
        self.PropertiesChanged(NM, self.state(), [])


class Power(dbus.service.Object):
    @dbus.service.signal("org.freedesktop.login1.Manager", signature="b")
    def PrepareForSleep(self, sleeping):
        pass


class Notifications(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(bus, "/org/freedesktop/Notifications")
        self.received = []

    @dbus.service.method(NOTIFY, in_signature="susssasa{sv}i", out_signature="u")
    def Notify(self, app, replaces, icon, title, body, actions, hints, timeout):
        self.received.append((str(title), str(body)))
        return len(self.received)

    @dbus.service.method(NOTIFY, in_signature="", out_signature="as")
    def GetCapabilities(self):
        return ["actions", "body"]


class Watcher(dbus.service.Object):
    owner = None

    @dbus.service.method(WATCHER, in_signature="s", out_signature="", sender_keyword="sender")
    def RegisterStatusNotifierItem(self, path, sender=None):
        assert path == "/StatusNotifierItem"
        self.owner = sender


class Inbox(Mailbox):
    """Serve the same delta cursor until a new fixture message arrives."""
    def do_GET(self):
        path = urlsplit(self.path).path.removeprefix("/v1.0/me/")
        self.server.reads.append(path)
        if path == "mailFolders/F/messages/delta" or path.startswith("cursor/"):
            start = 0 if path.endswith("/delta") else int(path.split("/")[1])
            rows = self.server.mail[start:]
            link = f"http://127.0.0.1:{self.server.server_port}/v1.0/me/cursor/{start + len(rows)}"
            return self.reply(200, {"value": rows, "@odata.deltaLink": link})
        if path.startswith("messages/") and path.endswith("/$value"):
            item = self.server.mail[int(path.split("/")[1]) - 1]
            return self.reply(200, ("From: Sender <sender@example.test>\r\n"
                                    f"Subject: {item['subject']}\r\nMessage-ID: {item['internetMessageId']}\r\n"
                                    "\r\nTest message.\r\n").encode())
        super().do_GET()


CONFIG = """
[view]
background = true
start_at_login = true
start_hidden = true
tray_events = true
[filters]
spam = "off"
[[account]]
name = "fixture"
[[account.identity]]
address = "test@example.test"
[account.graph]
receive = true
send = true
[account.auth]
method = "oauth2"
provider = "microsoft"
client_id = "test-app"
[account.dav]
enabled = false
[account.cal]
enabled = false
[account.sync]
bodies = "all"
graph_inbox_interval = "2s"
"""


def run(args, home, server, address, cli):
    DBusGMainLoop(set_as_default=True)
    bus = dbus.bus.BusConnection(address)
    names = [dbus.service.BusName(n, bus, do_not_queue=True)
             for n in (NM, "org.freedesktop.login1", NOTIFY, WATCHER)]
    network = Network(bus, "/org/freedesktop/NetworkManager")
    power = Power(bus, "/org/freedesktop/login1")
    watcher = Watcher(bus, "/StatusNotifierWatcher")
    notifications = Notifications(bus)
    gui = cli.with_name("thurn")
    env = fixture.environment(home, server.server_port, GTK_A11Y="none",
               XDG_CONFIG_HOME=str(home/"config"), XDG_DATA_HOME=str(home/"share"),
               DBUS_SESSION_BUS_ADDRESS=address, DBUS_SYSTEM_BUS_ADDRESS=address,
               GIO_USE_NETWORK_MONITOR="networkmanager", GIO_USE_NOTIFICATION_BACKEND="fdo")

    # A normal build must refuse the development driver before GTK starts.
    with gui.open("rb") as binary, mmap.mmap(binary.fileno(), 0, access=mmap.ACCESS_READ) as image:
        assert image.find(b"THURN_SHOT") == -1
    refused = subprocess.run([gui, "--screenshot", os.devnull], env=env, capture_output=True, timeout=10)
    assert refused.returncode != 0 and b"built without the dev-shots feature" in refused.stderr

    def command(*argv):
        subprocess.run(argv, env=env, check=True, timeout=10, stdin=subprocess.DEVNULL)

    (home/"config.toml").write_text(CONFIG)
    (home/"config.toml").chmod(0o600)
    command(cli, "calendar", "new-local", "Meetings")
    if args.profile:
        # Warm a real Maildir and index without counting initial sync as idle.
        server.mail.extend(message(str(n), f"Cached {n}", read=True) for n in range(1, 1001))
        command(cli, "sync", "--once")
        server.reads.clear()
        print("Profiling 1,000 cached messages, two-second Inbox polling")
    db = sqlite3.connect(f"file:{home}/data/thurn.db?mode=ro", uri=True, isolation_level=None)
    proc = subprocess.Popen([gui, "--autostart"], env=env)

    def wait(condition, stage, timeout=12):
        end = time.monotonic() + timeout
        while not condition():
            if proc.poll() is not None or time.monotonic() > end:
                raise RuntimeError(f"{stage}: exit={proc.poll()}, NM={network.queried}, "
                                   f"reads={server.reads[-10:]}, notifications={notifications.received}")
            GLib.MainContext.default().iteration(False)
            time.sleep(.01)

    def pump(seconds):
        end = time.monotonic() + seconds
        wait(lambda: time.monotonic() >= end, "processing events", seconds + 2)

    def deliver(subject):
        item = message(str(len(server.mail) + 1), subject)
        item["receivedDateTime"] = item["sentDateTime"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        server.mail.append(item)

    def synced():
        return db.execute("SELECT count(*) FROM messages").fetchone()[0] == len(server.mail)

    def measure(label, duration, action=None):
        start = time.monotonic()
        polls = len(server.reads)
        before = sample(proc.pid)
        peak = before[5]
        current = before
        if action:
            action()
        while time.monotonic() < start + duration:
            pump(min(.5, start + duration - time.monotonic()))
            current = sample(proc.pid)
            peak = max(peak, current[5])
        elapsed = time.monotonic() - start
        ticks = sum(cpu - before[1].get(pid, cpu) for pid, cpu in current[1].items())
        print(f"{label}: {elapsed:.1f}s, CPU {ticks * 100 / TICKS / elapsed:.2f}% of one core, "
              f"tree PSS {current[5]/1024:.1f} MiB (peak {peak/1024:.1f}), "
              f"GETs {len(server.reads) - polls}, app RSS {current[4]['VmRSS']/1024:.1f} MiB, Blitz renderers {current[8]}")

    def reminder(title, seconds):
        start = datetime.now(timezone.utc) + timedelta(minutes=10, seconds=seconds)
        path = home / "test.ics"
        path.write_text(f"""BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:{title}@example.test
DTSTART:{start:%Y%m%dT%H%M%SZ}
DURATION:PT30M
SUMMARY:{title}
BEGIN:VALARM
TRIGGER:-PT10M
ACTION:DISPLAY
DESCRIPTION:Alert
END:VALARM
END:VEVENT
END:VCALENDAR
""", newline="\r\n")
        command(cli, "calendar", "import", path, "--calendar", "Meetings")

    def alerted(title):
        return sum(t == title for t, _ in notifications.received)

    try:
        wait(lambda: watcher.owner and network.queried and any(
            p.endswith("/messages/delta") or p.startswith("cursor/") for p in server.reads), "startup")
        menu = dbus.Interface(bus.get_object(watcher.owner, "/Menu"), "com.canonical.dbusmenu")
        icon = bus.get_object(watcher.owner, "/StatusNotifierItem")
        actions = dbus.Interface(bus.get_object("dev.thurn.Mail", "/dev/thurn/Mail"), "org.gtk.Actions")

        def layout():
            return {str(props["label"]): (i, [str(child[1]["label"]) for child in children])
                    for i, props, children in menu.GetLayout(0, -1, [])[1][2] if "label" in props}

        def windows():
            return layout().get("Open Windows", (None, []))[1]

        def click(label):
            menu.Event(layout()[label][0], "clicked", dbus.Int32(0, variant_level=1), 0)

        def close():
            before = windows()
            actions.Activate("close-window", [], {})
            wait(lambda: len(windows()) == len(before) - 1, f"close window from {before}")

        assert not windows()
        assert dbus.Interface(icon, PROPS).Get("org.kde.StatusNotifierItem", "Menu") == "/Menu"
        # Plasma can replace the watcher while the mail process stays alive.
        watcher.owner = None
        names.pop()
        pump(.2)
        names.append(dbus.service.BusName(WATCHER, bus, do_not_queue=True))
        wait(lambda: watcher.owner, "tray registration after panel restart")
        if args.profile:
            pump(4)
            measure("Hidden start", args.profile)
        command(gui, "--calendar")
        wait(lambda: len(windows()) == 1 and "Calendar" in windows()[0], "Calendar")
        click("Contacts")
        wait(lambda: len(windows()) == 2, "Contacts")
        dbus.Interface(icon, "org.kde.StatusNotifierItem").Activate(0, 0)
        wait(lambda: len(windows()) == 3, "Mail")
        command(gui, "--settings")
        wait(lambda: len(windows()) == 4, "Settings")
        for _ in range(4):
            close()
        assert not windows()
        command(gui)
        wait(lambda: len(windows()) == 1 and windows()[0].startswith("thurn"), "reopen Mail")
        eml = home / "test message.eml"
        eml.write_bytes(b"From: Sender <sender@example.test>\r\nSubject: Sample HTML\r\n"
                        b"Content-Type: text/html\r\n\r\n<p>Test body</p>\r\n")
        command(gui, eml)
        wait(lambda: len(windows()) == 2 and "Sample HTML" in windows(), "message window")
        pump(1)
        if args.profile:
            measure("Mail and HTML message open", args.profile)
        close()
        close()
        assert not windows()
        print("Hidden startup, tray actions, launcher forwarding, reopening and closing passed")
        if args.profile:
            pump(4)
            measure("All windows closed", args.profile)

        def incoming():
            reminder("Meeting", 6)
            deliver("Arrival")

        if args.profile:
            measure("Hidden delivery and reminder", max(8, args.profile), incoming)
        else:
            incoming()
        wait(synced, "background delivery")
        wait(lambda: any("Arrival" in body for _, body in notifications.received), "new mail alert")
        wait(lambda: alerted("Meeting") == 1, "calendar reminder")
        assert "Mail (1)" in layout() and not windows()
        assert any("Meeting" in title for title in layout()["Upcoming Events"][1])
        print("Hidden delivery, inbox count, mail notification and calendar reminder passed")

        network.change(False)
        pump(.5)
        reads = len(server.reads)
        deliver("While offline")
        click("Sync Now")
        pump(3)
        assert len(server.reads) == reads and not synced(), server.reads[reads:]
        network.change(True)
        pump(.6)
        network.change(False)
        pump(2.1)
        assert len(server.reads) == reads, "unstable network started a sync"
        network.change(True)
        wait(synced, "sync after reconnect")
        print("Offline pause, connection flapping and recovery passed")

        reminder("Wake", 5)
        wait(lambda: any("Wake" in title for title in layout()["Upcoming Events"][1]), "queue wake alert")
        power.PrepareForSleep(True)
        pump(.5)
        reads = len(server.reads)
        deliver("While asleep")
        pump(2.3)
        assert len(server.reads) == reads and not synced(), "sync during suspend"
        assert not alerted("Wake")
        # Stop only the disposable process, crossing a reminder deadline.
        proc.send_signal(signal.SIGSTOP)
        try:
            network.change(False)
            pump(3)
            power.PrepareForSleep(False)
        finally:
            proc.send_signal(signal.SIGCONT)
        wait(lambda: alerted("Wake") == 1, "overdue reminder")
        pump(2.4)
        assert len(server.reads) == reads and not synced(), "sync before wireless returned"
        network.change(True)
        wait(synced, "sync after wake")
        wait(lambda: "Mail (3)" in layout(), "unread count after wake")
        assert not windows() and alerted("Wake") == alerted("Meeting") == 1
        print("Suspend, overdue alert, delayed network after resume and recovery passed")
        if args.profile:
            pump(4)
            measure("Hidden idle after recovery", args.profile)
        click("Quit")
        assert proc.wait(timeout=8) == 0
        print("Tray Quit passed")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        db.close()
        names.clear()
        bus.close()


def gtk_env(home, address):
    env = profile_env(home, GTK_A11Y="none", DBUS_SESSION_BUS_ADDRESS=address,
                      DBUS_SYSTEM_BUS_ADDRESS=address, XDG_CONFIG_HOME=f"{home}/cfg",
                      XDG_DATA_HOME=f"{home}/share", XDG_CACHE_HOME=f"{home}/cache")
    return env


def check_render(root, address, cli):
    for case in ("plain", "html", "failed-html", "prompt"):
        kind = "html" if case in ("html", "failed-html") else "plain"
        body = "<p>HTML body</p>" if kind == "html" else "Text body"
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            home = Path(tmp)
            env = gtk_env(tmp, address)

            if case == "failed-html":
                # Exceed the sanitizer's depth limit in the actual worker.
                body = "<div>" * 200 + body

            def check(error=None):
                r = subprocess.run([cli.with_name("thurn"), "--check-render"], env=env,
                                   timeout=40, capture_output=True, text=True)
                assert r.returncode == int(error is not None), (case, r.returncode, r.stderr)
                if error:
                    assert error in r.stderr, (case, r.stderr)

            mail = home / "archive"
            subprocess.run([cli, "account", "add-local", "Test", mail, "--create"], env=env, check=True)
            if case == "plain":
                check("index a test message first")
            (mail / "new" / kind).write_bytes((
                f"From: test@example.org\r\nSubject: Render {kind}\r\nMessage-ID: <{kind}@example.org>\r\n"
                f"Content-Type: text/{kind}\r\n\r\n{body}\r\n").encode())
            subprocess.run([cli, "sync", "--once"], env=env, check=True, capture_output=True)
            if case == "failed-html":
                check("first message failed to render")
            elif case == "prompt":
                # Existence alone opens the unlock prompt. No password is entered.
                vault = home / "data/credentials/vault"
                vault.parent.mkdir(mode=0o700, exist_ok=True)
                vault.touch(mode=0o600)
                check("timed out waiting for the first message to render")
                vault.unlink()
            else:
                check()
                check("use a fresh THURN_HOME")
            unread = subprocess.check_output([cli, "search", "--ids", "is:unread"], env=env, text=True)
            assert f"Render {kind}" in unread, unread
            assert not any("S" in p.name.partition(":2,")[2] for p in (mail / "cur").iterdir())
    print("Render checks passed for text, HTML, failed load, blocked startup, empty and reused profiles")


def gtk_tests(home, address, profile, cli, *, smoke):
    """Run each display test in its own process, including reader teardown."""
    build = subprocess.run(["cargo", "test", "--locked", "-p", "thurn-gui", "--no-run", *fixture.OPTIONS, "--profile", profile,
                            "--message-format=json-render-diagnostics"], cwd=ROOT,
                           check=True, stdout=subprocess.PIPE, text=True)
    binary, = (msg["executable"] for msg in map(json.loads, build.stdout.splitlines())
               if msg.get("executable") and msg["target"]["name"] == "thurn"
               and msg["profile"]["test"])
    tests = [
        "reader::tests::rapid_preview_changes_keep_latest_body_and_scan_gate",
        "reader::tests::signed_attachment_drag_after_scan",
        "message_ops::print_exports_portrait_pages",
        "message_ops::cancel_print_dialog_during_async_work",
        "background::tests::background_windows_and_settings",
        "live::tests::saving_search_during_apply_starts_engine_once",
        "live::tests::saved_search_round_trip",
        "live::tests::reload_config_retries_after_replacement",
        "live::tests::undo_restores_moved_rows",
        "live::tests::junk_after_selection_change_keeps_undo",
        "live::tests::training_failure_is_reported",
        "live::tests::not_spam_result_ignores_next_message",
        "settings::maildir::live_account_settings",
        "settings::storage::storage_sidebar_and_sending_rule",
        "menus::doctor::storage_diagnosis_and_retry",
        "menus::accounts::restore_with_running_sync",
        "compose::storage::damaged_storage_settings_allow_explicit_normal_attachment",
        "compose::storage::switching_senders_does_not_redirect_shared_files",
        "compose::share_blocks::inline_file_sharing",
        "compose::share_large_attachments_and_undo_without_storage_access",
        "settings::rules_with_and_without_message_selection",
        "settings::rules::manual_rule_scope",
        "settings::registration::oauth_registration_override",
        "settings::google::google_sign_in_form",
        "list::tests::read_updates_preserve_scroll_selection_and_thread_scope",
        "live::tests::closing_eml_windows_releases_buffers",
        "live::tests::reader_shows_the_stored_account",
        "preview::layout_tests::switching_senders_keeps_the_preview_within_the_mail_pane",
        "preview::layout_tests::sender_notices_distinguish_missing_results_and_failures",
        "preview::layout_tests::links_popup_is_lazy_and_scoped_to_the_current_message",
        "preview::layout_tests::preview_reuses_labels_and_invalidates_previous_actions",
        "live::tests::source_is_bounded_and_follows_selection",
        "live::tests::large_drag_does_not_export_until_requested",
        "calact::refresh_after_interruption",
        "settings::sign_in_cancel_discards_result",
        "settings::loopback_sign_in_error_and_no_answer",
        "context_menus_enable_expected_actions",
        "registered_actions_match_the_menu_contract",
        "settings::notification_privacy_settings",
        "vip::vip_mailbox_and_sender_menu",
        "tools::diagnostics::activity_and_diagnostics",
        "adaptive::responsive_window_matrix",
        "ui::keyboard_mail_navigation",
        "tools::tests::review_signing_identity_before_saving",
        "layout::mail_layouts_keep_selection_and_search",
        "layout::account_colors_follow_messages",
        "layout::reset_columns_keeps_mail_context",
        "rows::search_feedback_tracks_the_active_mailbox",
        "searches::hints::search_helpers_keep_scope_and_query",
        "searches::tree::searches_tree_round_trip",
        "unified::unified_folders_share_account_choices",
        "sidebar::sidebar_keeps_mail_layout_and_selection",
        "menus::every_menu_action_is_registered",
        "calendar::new_subscription_updates_cfg",
        "calendar::subscription_edit_keeps_preview",
        "addressbook::search_refresh_keeps_selection_state",
        "addressbook::contact_details_destinations_and_lists",
        "addressbook::contact_import_review_and_collected",
        "addressbook::save_keeps_filtered_contact_and_scroll",
        "live::tests::quit_confirms_each_unsaved_draft",
        "settings::leave::unsaved_settings",
        "settings::sync::tests::sync_controls_preserve_defaults_and_custom_values",
        "settings::first_account_clamav_probe",
        "settings::setup::responsive_windows",
        "settings::setup::welcome_account_setup",
        "calendar::timeline::short_event_labels",
        "calendar::unsaved_event",
        "calendar::calendar_workflow",
        "tasks::tests::task_window_workflow",
        "tasks::tests::refresh_preserves_anchor_focus_and_multiselection",
        "tasks::tests::hierarchy_repairs_and_drop_targets",
        "tasks::tests::task_organizing_and_quick_entry",
        "tasks::tests::planning_and_review",
        "tasks::tests::three_workspaces_and_filing",
        "tasks::tests::project_commands_and_scoped_tags",
        "tasks::tests::file_ten_tasks_without_leaving_inbox",
        "tasks::tests::review_and_today_keep_the_current_position",
        "tasks::tests::today_offline_completion_and_rejection",
        "tasks::dragging::branch_drop_feedback_and_undo",
        "tasks::tests::capture_mail_then_enter_and_paste_in_place",
        "tasks::tests::quick_fields_and_blocker_navigation",
        "tasks::views::personal_order_rules_and_repeats",
        "calendar::calendar_import_review",
        "compose::undo_staggered_sends",
        "compose::recovery::interrupted_editor",
        "compose::recovery::abandoned_checkpoint",
        "dialogs::dialog_keyboard",
        "vault::tests::prompt_retries_and_unlocks",
        "menus::transfer::folder_and_transfer_scope",
        "menus::lazy::menus_materialize_on_open_and_release_on_close",
        "spell::tests::closing_editors_releases_views_buffers_and_dictionary",
        "list::input::tests::shared_pointer_targets_follow_recycling_and_release_cells",
        "list::cells::glyph::tests::native_buttons_keep_accessibility_and_thread_actions",
        "list::tests::conversation_selection_scope",
        "list::tests::paged_conversation_scope",
        "calendar::stale_edit_stays_open_until_saved",
        "calendar::editor_and_closed_jobs_release_widgets",
        "local_pim_test::local_collection_dialogs_without_mail",
        "compose::unlock_queues_one_validated_draft",
        "compose::compose_controls_preserve_edits",
        "compose::trim_follows_editor_release_not_close_attempt",
        "preview::layout_tests::removing_attachment_tiles_releases_menu_callbacks",
        "compose::quote::quoted_formats",
        "compose::quote::quoted_inline_images",
        "compose::quote::quoted_thread",
        "addressbook::contact_edits_survive_navigation_refresh_and_failed_save",
        "live::tests::delivery_preserves_mailbox_and_notification_opens_destination",
    ]
    if sys.platform == "linux":
        tests.append("preview::layout_tests::attachment_tiles_only_offer_safe_actions")
    shared = (ROOT / "scripts/gtk-smoke.txt").read_text().splitlines()
    assert shared and all(shared), "missing GTK smoke tests"
    tests = shared if smoke else shared + tests
    assert len(tests) == len(set(tests)), "duplicate GTK test in the selected suite"
    # A renamed test would otherwise silently succeed with zero matches.
    available = subprocess.check_output([binary, "--list", "--ignored"], env=gtk_env(home, address), text=True).splitlines()
    for case in tests:
        assert f"{case}: test" in available, case
        with tempfile.TemporaryDirectory(dir=home) as profile:
            env = gtk_env(profile, address)
            if env.get("GDK_BACKEND") == "wayland":
                # These tests synthesize clicks and replace entries before a
                # Wayland input method can finish its asynchronous focus cycle.
                # Use GTK's local input context only for the synthetic tests.
                env.setdefault("GTK_IM_MODULE", "gtk-im-context-simple")
            if case.endswith("welcome_account_setup") and sys.platform == "linux":
                opener = Path(home) / "xdg-open"
                opener.write_text("""#!/usr/bin/python3 -I
from http.client import HTTPConnection
import sys
from urllib.parse import parse_qs, urlencode, urlsplit
params = parse_qs(urlsplit(sys.argv[1]).query)
assert params["client_id"] == ["fixture"]
target = urlsplit(params["redirect_uri"][0])
assert target.hostname == "localhost" and target.port
conn = HTTPConnection("127.0.0.1", target.port, timeout=3)
query = urlencode(dict(error="access_denied", state=params["state"][0]))
conn.request("GET", "/?" + query, headers={"Host": target.netloc})
conn.getresponse().read()
""")
                opener.chmod(0o700)
                env.update(PATH=str(opener.parent) + os.pathsep + env["PATH"], THURN_TEST_DENY_OAUTH="1")
            if case == "adaptive::responsive_window_matrix":
                keys = Path(home) / "layout-gnupg"
                keys.mkdir(mode=0o700)
                env["GNUPGHOME"] = str(keys)
            if case.startswith(("live::tests::junk_", "live::tests::training_", "live::tests::not_spam_")):
                env["PATH"] = profile + os.pathsep + env["PATH"]
            if case.endswith("editor_and_closed_jobs_release_widgets"):
                env["THURN_CLAMD_CONFIG"] = str(Path(profile) / "data" / "silent-clamd.conf")
            # These two cases inspect the GTK text buffer when the helper is unavailable.
            if case.endswith(("rapid_preview_changes_keep_latest_body_and_scan_gate", "subscription_edit_keeps_preview")):
                env.pop("THURN_TEST_BLITZ_BIN", None)
            else:
                env["THURN_TEST_BLITZ_BIN"] = str(cli.with_name("thurn"))
            command = [binary, "--ignored", "--exact", case]
            if case == "layout::account_colors_follow_messages" and os.environ.get("THURN_GTK_IMAGE"):
                # Keep the normal test selection and timeout. Only the GTK runtime changes.
                command = ["docker", "run", "--rm", "--network=none",
                           "-v", f"{binary}:/gtk-test:ro", "-v", f"{ROOT}/scripts:/scripts:ro",
                           os.environ["THURN_GTK_IMAGE"], case]
            if case.endswith("prompt_retries_and_unlocks"):
                # Create the vault first, then restart in the same profile to unlock it.
                subprocess.run(command, env=env, check=True, timeout=90)
                subprocess.run(command, env=env, check=True, timeout=90)
                continue
            if case.endswith("signed_attachment_drag_after_scan"):
                # A probe would stall for the handshake timeout. Catch even a fast or asynchronous probe.
                with socket.create_server(("127.0.0.1", 0)) as clamd:
                    config = Path(home) / "silent-clamd.conf"
                    config.write_text(f"TCPAddr 127.0.0.1\nTCPSocket {clamd.getsockname()[1]}\n")
                    env["THURN_CLAMD_CONFIG"] = str(config)
                    subprocess.run(command, env=env, check=True, timeout=45)
                    clamd.setblocking(False)
                    try:
                        clamd.accept()[0].close()
                    except BlockingIOError:
                        continue
                    raise AssertionError("drag probed clamd")
            subprocess.run(command, env=env, check=True, timeout=45)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true", help="use release binaries for the desktop scenario")
    suite = parser.add_mutually_exclusive_group()
    suite.add_argument("--gtk-smoke", action="store_true", help="also run the cross-platform GTK smoke tests")
    suite.add_argument("--gtk-tests", action="store_true", help="also build and run isolated GTK regression tests")
    parser.add_argument("--profile", type=int, default=0, metavar="SECONDS", help="sample CPU and memory per phase")
    args = parser.parse_args()
    if args.profile < 0 or not __debug__:
        parser.error("Use a nonnegative profile duration and run Python with assertions enabled")
    profile = "release" if args.release else "dev"
    cli = fixture.build(profile, gui=True)
    with fixture.fixture_profile() as tmp, serve(Inbox) as server:
        home = Path(tmp)
        server.reads, server.mail = [], []
        config = home / "bus.conf"
        config.write_text(BUS)
        with subprocess.Popen(["dbus-daemon", "--nofork", "--print-address=1", f"--config-file={config}"],
                              stdout=subprocess.PIPE, text=True) as daemon:
            try:
                address = daemon.stdout.readline().strip()
                assert address.startswith("unix:")
                run(args, home, server, address, cli)
                if args.gtk_tests:
                    check_render(home, address, cli)
                if args.gtk_tests or args.gtk_smoke:
                    gtk_tests(home, address, profile, cli, smoke=args.gtk_smoke)
            finally:
                daemon.terminate()


if __name__ == "__main__":
    main()
