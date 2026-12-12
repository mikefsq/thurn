"""Exercise account management using the local test servers and a temporary THURN_HOME.

Usage: python3 -I -u scripts/e2e_accounts.py
"""
import os, shutil, subprocess, sys, tempfile
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_paths import CLI as THURN

failures = 0


def check(cond, what):
    global failures
    print(("  ok   " if cond else "  FAIL ") + what)
    failures += 0 if cond else 1


def run(home, *args, **env):
    e = dict(os.environ, THURN_HOME=home, **env)
    p = subprocess.run([THURN, *args], env=e, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=120)
    return p.returncode, p.stdout + p.stderr


TEST_SERVER = ["--imap-host", "127.0.0.1", "--imap-port", "31143", "--imap-security", "plain",
               "--smtp-host", "127.0.0.1", "--smtp-port", "31025", "--smtp-security", "plain", "--user", "test"]

home = tempfile.mkdtemp(prefix="thurn-acct-")
other = tempfile.mkdtemp(prefix="thurn-acct2-")
try:
    print("1. add accounts")
    code, out = run(home, "account", "list")
    check("No accounts" in out, "empty setup says how to add one")
    config = Path(home) / "config.toml"
    original = config.read_bytes()
    editor_input = Path(home) / "edit.toml"
    editor_input.write_text("[unterminated")
    editor_env = {"VISUAL": 'cp "$THURN_HOME/edit.toml"'}
    code, out = run(home, "config", "edit", **editor_env)
    check(code != 0 and config.read_bytes() == original, "invalid editor changes leave the active settings intact")
    config.write_bytes(editor_input.read_bytes())
    code, out = run(home, "account", "list")
    check(code != 0 and "No accounts" not in out, "account list reports a malformed config")
    editor_input.write_bytes(original + b"\n# repaired\n")
    code, out = run(home, "config", "edit", **editor_env)
    check(code == 0 and config.read_bytes() == editor_input.read_bytes(), "the editor can repair malformed settings")
    check(run(home, "config", "check")[0] == 0, "validate a configuration before adding accounts")
    check(run(home, "account", "test", "missing")[0] != 0, "unknown account cannot pass its connection test")
    code, out = run(home, "account", "add", "test@example.com", "--name", "t", "--password", "pass", *TEST_SERVER)
    check(code == 0 and "ok    IMAP" in out and "ok    SMTP" in out, "added; IMAP and SMTP logins tested")
    code, out = run(home, "account", "add", "bad@example.com", "--name", "bad", "--password", "wrong", *TEST_SERVER)
    check(code != 0 and "FAIL  IMAP" in out, "wrong password reported by the test")
    code, out = run(home, "account", "add", "me@outlook.com", "--name", "no-preset", "--no-test")
    check(code != 0 and "--imap-host" in out, "an Outlook address alone does not select a provider")
    code, out = run(home, "account", "add", "me@outlook.com", "--name", "o", "--provider", "microsoft", "--client-id", "abc123", "--no-test")
    check(code == 0 and "Microsoft" in out, "explicit Microsoft preset accepted")
    code, out = run(home, "account", "add", "test@example.com", "--name", "t", "--password", "x", "--imap-host", "h")
    check(code != 0 and "already exists" in out, "duplicate name refused")

    print("2. list, sync, test")
    code, out = run(home, "account")
    check("server    Microsoft Graph" in out and "sending   Microsoft Graph" in out and "NOT signed in (run: thurn-cli auth o)" in out, "list shows servers and sign-in status")
    code, out = run(home, "account", "remove", "o", "--force")
    code, out = run(home, "account", "remove", "bad", "--force")
    code, out = run(home, "sync", "--once")
    check("up to date" in out, "syncs with the new config")
    code, out = run(home, "doctor")
    check(code == 0 and "connected" in out, f"Connection Doctor → {out!r}")
    code, out = run(home, "account", "list")
    check(" messages, " in out and "local     0 messages" not in out, "list shows local message counts")

    print("3. export / import")
    bundle = os.path.join(home, "thurn-export.age")
    code, out = run(home, "export", bundle, THURN_PASSPHRASE="correct horse battery")
    check(code == 0 and os.path.getsize(bundle) > 0, "exported")
    check(b"pass" not in open(bundle, "rb").read(), "export is encrypted")
    code, out = run(other, "import", bundle, THURN_PASSPHRASE="wrong passphrase")
    check(code != 0 and "wrong passphrase" in out, "wrong passphrase refused")
    code, out = run(other, "import", bundle, THURN_PASSPHRASE="correct horse battery")
    check(code == 0 and "Imported 1 account" in out, f"imported elsewhere → {out!r}")
    code, out = run(other, "account", "test", "t")
    check(code == 0, "imported account logs in")
    code, out = run(other, "import", bundle, THURN_PASSPHRASE="correct horse battery")
    check(code != 0 and "--force" in out, "import won't silently overwrite")

    print("4. remove")
    config_file = Path(home) / "config.toml"
    custom = Path(home) / "custom-mail"
    config_file.write_text(config_file.read_text().replace('name = "t"', f'name = "t"\nmail_dir = "{custom}"', 1))
    code, out = run(home, "account", "add", "other@example.com", "--name", "t.graph-c", "--password", "pass", "--no-test", *TEST_SERVER)
    check(code == 0, "added account with an overlapping token filename")
    code, out = run(home, "sync", "--once")
    check((custom / "t" / "INBOX").is_dir(), "mail moved to the configured root")
    tokens = Path(home) / "data" / "tokens"
    tokens.mkdir(exist_ok=True)
    for name in ("t.json", "t.graph-k.json", "t.graph-kc.json", "t.graph-s.json", "t.graph-c.json", "t.graph-other.json"):
        (tokens / name).touch()
    code, out = run(home, "account", "remove", "t", "--purge", "--force")
    check(not (custom / "t").exists(), "purged the custom Maildir")
    check(all(not (tokens / n).exists() for n in ("t.json", "t.graph-k.json", "t.graph-kc.json", "t.graph-s.json")), "purged account tokens")
    check(all((tokens / n).exists() for n in ("t.graph-c.json", "t.graph-other.json")), "kept other accounts' tokens")
    run(home, "account", "remove", "t.graph-c", "--force")
    check(code == 0 and not os.path.exists(os.path.join(home, "data/mail/t")), "removed with local data (--purge)")
    cfg = open(os.path.join(home, "config.toml")).read()
    live = [l for l in cfg.splitlines() if l.strip().startswith("[[account]]")]
    check(not live and "# thurn configuration" in cfg, "config has no accounts left, comments kept")
finally:
    shutil.rmtree(home, ignore_errors=True)
    shutil.rmtree(other, ignore_errors=True)

print(f"\n{'PASS' if failures == 0 else f'{failures} FAILED'}")
sys.exit(1 if failures else 0)
