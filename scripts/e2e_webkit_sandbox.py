"""Linux only. Run under a private Wayland session with scripts/test-webkit.sh."""
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
# htmlview::locked_parts sends every WebKit request to this unreachable proxy.
PROXY = ("127.0.0.1", 9)


def pages(parent):
    # WebKit can launch bwrap from a worker thread.
    pending = [(parent, False)]
    while pending:
        pid, wrapped = pending.pop()
        proc = Path("/proc") / str(pid)
        try:
            name = (proc / "comm").read_text().strip()
            if name.startswith("WebKitWebProces"):
                assert wrapped, "WebKit launched outside bubblewrap"
                yield proc
            for children in proc.glob("task/*/children"):
                pending.extend((child, wrapped or name == "bwrap") for child in children.read_text().split())
        except (ProcessLookupError, FileNotFoundError):
            pass


def inspect(pid, page, profile, cache):
    main = Path(f"/proc/{pid}")
    for ns in ("net", "mnt", "pid", "ipc", "uts", "user"):
        assert (main / "ns" / ns).readlink() != (page / "ns" / ns).readlink(), ns
    interfaces = [line.split(":")[0].strip() for line in (page / "net/dev").read_text().splitlines()[2:]]
    assert interfaces == ["lo"], interfaces
    fields = dict(line.split(":", 1) for line in (page / "status").read_text().splitlines())
    for key, value in (("Seccomp", 2), ("NoNewPrivs", 1), ("CapEff", 0)):
        assert int(fields[key].strip(), 16) == value, (key, fields[key])
    mounts = [Path(row.split()[4].replace(r"\040", " ")) for row in (page / "mountinfo").read_text().splitlines()]
    allowed = {cache / name for name in ("gstreamer-1.0", "fontconfig")}
    for mount in mounts:
        assert not mount.is_relative_to(profile), mount
        if mount.is_relative_to(cache):
            assert mount in allowed, mount
    # Check visibility as well as direct bind mounts, including parent mounts.
    root = page / "root"
    for private in (profile / "config.toml", profile / "data/thurn.db", cache / "private"):
        assert private.is_file() and not (root / private.relative_to("/")).exists(), private
    print("PASS separate net/mount/pid/ipc/uts/user namespaces, lo only, seccomp filter, no new privileges or capabilities")
    print("PASS profile and cache marker hidden, cache mounts:", sorted(p.name for p in mounts if p in allowed))


def assert_no_request(probe, phase):
    probe.setblocking(False)
    try:
        probe.accept()
    except BlockingIOError:
        pass
    else:
        raise AssertionError(f"{phase} requested remote content")
    finally:
        probe.setblocking(True)


def check_sandbox(binary, test, disabled):
    with tempfile.TemporaryDirectory() as tmp, socket.socket() as probe:
        base = Path(tmp)
        profile, cache = base / "profile", base / ".cache"
        for p in (profile, cache / "fontconfig", cache / "gstreamer-1.0"):
            p.mkdir(parents=True)
        (cache / "private").touch()
        # Listen where WebKit's proxy points, so a request that passes sanitizing and the content
        # policy arrives here whether WebKit sends it through the proxy or directly.
        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            probe.bind(PROXY)
        except PermissionError:
            raise SystemExit("Cannot listen on 127.0.0.1:9. Run through scripts/test-webkit.sh.")
        probe.listen()
        url = "http://%s:%d/probe" % PROXY
        message = base / "unsafe.eml"
        message.write_text(f"""Subject: Offline sandbox test
Content-Type: text/html

<meta http-equiv="refresh" content="0;url={url}">
<p>SandboxMarker</p><script>document.title='BAD'</script>
<iframe src="{url}"></iframe><img src="{url}" onerror="document.title='BAD'">
<a href="javascript:document.title='BAD'">Test</a>""", newline="\r\n")
        env = dict(os.environ, HOME=tmp, THURN_HOME=str(profile), XDG_CACHE_HOME=str(cache),
                   XDG_CONFIG_HOME=str(base/"config"), XDG_DATA_HOME=str(base/"share"),
                   THURN_TEST_MESSAGE=str(message), GTK_A11Y="none", THURN_KEYRING="0", WEBKIT_DISABLE_DMABUF_RENDERER="1")
        env.pop("GST_REGISTRY", None)
        flag = "WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS"
        env.pop(flag, None)
        if disabled:
            env[flag] = "1"
        with subprocess.Popen([binary, message], env=env) as proc:
            try:
                deadline = time.monotonic() + (4 if disabled else 20)
                while time.monotonic() < deadline:
                    assert proc.poll() is None, "Thurn exited early"
                    found = list(pages(proc.pid))
                    if found:
                        assert not disabled, "WebKit page launched without a sandbox"
                        time.sleep(.3)
                        for page in found:
                            inspect(proc.pid, page, profile, cache)
                        # Let the message load so any remote request reaches the probe.
                        time.sleep(3)
                        break
                    time.sleep(.05)
                else:
                    assert disabled, "no sandboxed page process"
            finally:
                proc.terminate()
                proc.wait(timeout=10)
        assert_no_request(probe, "Thurn")
        # Inspect the actual GTK pane and document after the reader commits.
        other = base / "empty"
        other.mkdir()
        env.update(THURN_HOME=str(other), GST_REGISTRY=str(cache/"gstreamer-1.0/test.bin"))
        result = subprocess.check_output([test, "--ignored", "--exact", "live::tests::sandbox_message"], env=env, timeout=40)
        assert b"1 passed" in result, result
        assert_no_request(probe, "sandbox_message")
        print("PASS", "sandbox disabled, text pane, no WebKit page" if disabled else "HTML pane, no message script", "and no network request")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Assertions required")
    def build(*args):
        output = subprocess.check_output(["cargo", *args, "--locked", "-p", "thurn-gui",
                                          "--message-format=json-render-diagnostics"], cwd=ROOT)
        binary, = (m["executable"] for m in map(json.loads, output.splitlines())
                   if m.get("executable") and m["target"]["name"] == "thurn")
        return binary
    app, tests = build("build"), build("test", "--no-run")
    for disabled in (False, True):
        check_sandbox(app, tests, disabled)
    # Both sandbox checks have released the proxy port. This test binds it itself.
    with tempfile.TemporaryDirectory() as tmp:
        result = subprocess.check_output(
            [tests, "--ignored", "--exact", "htmlview::tests::content_policy_blocks_remote_requests", "--nocapture"],
            env=dict(os.environ, HOME=tmp, THURN_HOME=tmp, THURN_KEYRING="0", GTK_A11Y="none",
                     XDG_CACHE_HOME=str(Path(tmp) / ".cache"), XDG_CONFIG_HOME=str(Path(tmp) / "config")),
            timeout=100, text=True)
        print(result)
        assert "1 passed" in result, result
