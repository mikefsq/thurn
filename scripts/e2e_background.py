"""Test a Linux desktop build with a private D-Bus and a loopback Graph server.

Run with xvfb-run -a python3 -I scripts/e2e_background.py [--release] [--profile SECONDS].
Builds both programs.
Only the disposable Thurn process sees the simulated desktop and power events.
"""
import argparse
import ctypes
import mmap
from pathlib import Path
import signal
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
from e2e_lib import profile_env, scaled, serve
from e2e_graph_mail import Mailbox, message
from profile_thurn import sample, TICKS
import fixture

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


class Windows:
    """Close windows like a title bar. Needs X11, no window manager."""
    def __init__(self):
        self.x = ctypes.CDLL("libX11.so.6")
        ulong, pointer = ctypes.c_ulong, ctypes.c_void_p
        for name, result, args in (
                ("XOpenDisplay", pointer, [ctypes.c_char_p]), ("XDefaultRootWindow", ulong, [pointer]),
                ("XInternAtom", ulong, [pointer, ctypes.c_char_p, ctypes.c_int]),
                ("XQueryTree", ctypes.c_int, [pointer, ulong] + [pointer] * 4),
                ("XGetWMProtocols", ctypes.c_int, [pointer, ulong, pointer, pointer]),
                ("XGetWindowAttributes", ctypes.c_int, [pointer, ulong, pointer]),
                ("XSendEvent", ctypes.c_int, [pointer, ulong, ctypes.c_int, ctypes.c_long, pointer]),
                ("XFree", ctypes.c_int, [pointer]), ("XSync", ctypes.c_int, [pointer, ctypes.c_int])):
            f = getattr(self.x, name)
            f.restype, f.argtypes = result, args
        # A window can close between two requests. The default handler would end this script.
        self.ignore = ctypes.CFUNCTYPE(ctypes.c_int, pointer, pointer)(lambda *_: 0)
        self.x.XSetErrorHandler(self.ignore)
        self.display = self.x.XOpenDisplay(None)
        assert self.display, "run with xvfb-run"
        self.protocols, self.delete = (self.x.XInternAtom(self.display, n, 0) for n in (b"WM_PROTOCOLS", b"WM_DELETE_WINDOW"))

    def shown(self):
        root, parent = ctypes.c_ulong(), ctypes.c_ulong()
        items, count = ctypes.POINTER(ctypes.c_ulong)(), ctypes.c_uint()
        ref = ctypes.byref
        self.x.XQueryTree(self.display, self.x.XDefaultRootWindow(self.display), ref(root), ref(parent), ref(items), ref(count))
        windows = items[:count.value]
        if items:
            self.x.XFree(items)
        for window in windows:
            atoms, n = ctypes.POINTER(ctypes.c_ulong)(), ctypes.c_int()
            if self.x.XGetWMProtocols(self.display, window, ref(atoms), ref(n)):
                closes = self.delete in atoms[:n.value]
                self.x.XFree(atoms)
                attributes = Attributes()
                if closes and self.x.XGetWindowAttributes(self.display, window, ref(attributes)) and attributes.map_state == 2:
                    yield window

    def close(self):
        window = next(self.shown())
        event = ClientMessage(33, 0, 1, self.display, window, self.protocols, 32, (ctypes.c_long * 5)(self.delete, 0))
        buffer = ctypes.create_string_buffer(bytes(event), 24 * ctypes.sizeof(ctypes.c_long))
        self.x.XSendEvent(self.display, window, 0, 0, buffer)
        self.x.XSync(self.display, 0)


class Attributes(ctypes.Structure):
    _fields_ = ([(n, ctypes.c_int) for n in ("x", "y", "width", "height", "border", "depth")]
                + [("visual", ctypes.c_void_p), ("root", ctypes.c_ulong)]
                + [(n, ctypes.c_int) for n in ("kind", "bit_gravity", "win_gravity", "backing_store")]
                + [("planes", ctypes.c_ulong), ("pixel", ctypes.c_ulong), ("save_under", ctypes.c_int),
                   ("colormap", ctypes.c_ulong), ("map_installed", ctypes.c_int), ("map_state", ctypes.c_int),
                   ("rest", ctypes.c_long * 8)])


class ClientMessage(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("serial", ctypes.c_ulong), ("send_event", ctypes.c_int),
                ("display", ctypes.c_void_p), ("window", ctypes.c_ulong), ("message", ctypes.c_ulong),
                ("format", ctypes.c_int), ("data", ctypes.c_long * 5)]


class Watcher(dbus.service.Object):
    owner = None

    @dbus.service.method(WATCHER, in_signature="s", out_signature="", sender_keyword="sender")
    def RegisterStatusNotifierItem(self, path, sender=None):
        self.owner = sender

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, interface, name):
        return {"IsStatusNotifierHostRegistered": True, "ProtocolVersion": 0}[name]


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
    gui = cli.with_name("thurn-slint")
    screen = Windows()
    env = fixture.environment(home, server.server_port,
               XDG_CONFIG_HOME=str(home/"config"), XDG_DATA_HOME=str(home/"share"),
               DBUS_SESSION_BUS_ADDRESS=address, DBUS_SYSTEM_BUS_ADDRESS=address)
    env.pop("WAYLAND_DISPLAY", None)

    # Only test builds may write screenshots.
    with gui.open("rb") as binary, mmap.mmap(binary.fileno(), 0, access=mmap.ACCESS_READ) as image:
        assert image.find(b"THURN_SHOT") == -1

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
        end = time.monotonic() + scaled(timeout)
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
        icon = bus.get_object(watcher.owner, "/StatusNotifierItem")
        path = dbus.Interface(icon, PROPS).Get("org.kde.StatusNotifierItem", "Menu")
        menu = dbus.Interface(bus.get_object(watcher.owner, path), "com.canonical.dbusmenu")

        def layout():
            return {str(props["label"]): (i, [str(child[1]["label"]) for child in children])
                    for i, props, children in menu.GetLayout(0, -1, [])[1][2] if "label" in props}

        def windows():
            return layout().get("Open Windows", (None, []))[1]

        def click(label):
            menu.Event(layout()[label][0], "clicked", dbus.Int32(0, variant_level=1), 0)

        def close():
            before = windows()
            screen.close()
            wait(lambda: len(windows()) == len(before) - 1, f"close window from {before}")

        assert not windows()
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
        assert proc.wait(timeout=scaled(20)) == 0
        print("Tray Quit passed")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        db.close()
        names.clear()
        bus.close()


def render_env(home, address):
    return profile_env(home, DBUS_SESSION_BUS_ADDRESS=address,
                       DBUS_SYSTEM_BUS_ADDRESS=address, XDG_CONFIG_HOME=f"{home}/cfg",
                       XDG_DATA_HOME=f"{home}/share", XDG_CACHE_HOME=f"{home}/cache")


def check_render(root, address, cli):
    for case in ("plain", "html", "failed-html", "prompt"):
        kind = "html" if case in ("html", "failed-html") else "plain"
        body = "<p>HTML body</p>" if kind == "html" else "Text body"
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            home = Path(tmp)
            env = render_env(tmp, address)

            if case == "failed-html":
                # Exceed the sanitizer's depth limit in the actual worker.
                body = "<div>" * 200 + body

            def check(error=None):
                r = subprocess.run([cli.with_name("thurn-slint"), "--check-render"], env=env,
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true", help="use release binaries for the desktop scenario")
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
                check_render(home, address, cli)
            finally:
                daemon.terminate()


if __name__ == "__main__":
    main()
