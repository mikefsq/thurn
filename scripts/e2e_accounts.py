"""Exercise account management using the local test servers and a temporary THURN_HOME.

Usage: python3 -I -u scripts/e2e_accounts.py
"""
import json, os, shutil, sqlite3, sys, tempfile, tomllib
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import e2e_lib as lib
from e2e_lib import Checks, DOVECOT_IMAP, SMTP
from test_paths import PASSWORD_COMMAND

check = Checks()


def run(home, *args, **env):
    return lib.run(home, *args, strip=False, env={"THURN_TEST_PASSWORD": "pass", **env})


TEST_SERVER = ["--imap-host", "127.0.0.1", "--imap-port", str(DOVECOT_IMAP), "--imap-security", "plain",
               "--smtp-host", "127.0.0.1", "--smtp-port", str(SMTP), "--smtp-security", "plain", "--user", "test"]

home = tempfile.mkdtemp(prefix="thurn-acct-")
other = tempfile.mkdtemp(prefix="thurn-acct2-")
try:
    print("1. add accounts")
    code, out = run(home, "account", "list")
    check("No accounts" in out, "empty setup says how to add one")
    config = Path(home) / "config.toml"
    check(not config.exists(), "listing accounts leaves a fresh profile untouched")
    config.touch(mode=0o600)
    if os.name == "posix":
        target = config.rename(Path(home) / "settings.toml")
        config.symlink_to(target.name)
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
    if os.name == "posix":
        check(config.is_symlink() and target.read_bytes() == editor_input.read_bytes(), "edit preserves a relative config link")
    check(run(home, "config", "check")[0] == 0, "validate a configuration before adding accounts")
    check(run(home, "account", "test", "missing")[0] != 0, "unknown account cannot pass its connection test")
    before = config.read_bytes()
    code, out = run(home, "account", "add", "test@example.com", "--name", "t", "--password", "cannot-save", "--no-test", *TEST_SERVER)
    check("process lists" in out and "cannot-save" not in out, "warn about command-line secrets without echoing them")
    check(code != 0 and config.read_bytes() == before, "no plaintext fallback with secure storage disabled")
    code, out = run(home, "account", "add", "test@example.com", "--name", "t", "--password-cmd", PASSWORD_COMMAND, *TEST_SERVER)
    checks = [line.split()[:3] for line in out.splitlines()]
    check(code == 0 and ["ok", "t", "IMAP"] in checks and ["ok", "t", "SMTP"] in checks, "added; IMAP and SMTP logins tested")
    code, out = run(home, "account", "add", "bad@example.com", "--name", "bad", "--password-cmd", PASSWORD_COMMAND, *TEST_SERVER, THURN_TEST_PASSWORD="wrong")
    check(code != 0 and any(line.split()[:3] == ["FAIL", "bad", "IMAP"] for line in out.splitlines()), "wrong password reported by the test")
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
    bundle = os.path.join(home, "thurn-export.backup")
    for short in ("short", "é" * 7):
        code, out = run(home, "export", bundle, THURN_PASSPHRASE=short)
        check(code != 0 and "at least 8" in out and not os.path.exists(bundle), "reject short passphrases before export")
    code, out = run(home, "export", bundle, THURN_PASSPHRASE="correct horse battery")
    check(code == 0 and os.path.getsize(bundle) > 0, "exported")
    check(b"pass" not in open(bundle, "rb").read(), "export is encrypted")
    code, out = run(other, "import", bundle, THURN_PASSPHRASE="wrong passphrase")
    check(code != 0 and "wrong passphrase" in out, "wrong passphrase refused")
    code, out = run(other, "import", bundle, THURN_PASSPHRASE="correct horse battery")
    check(code == 0 and "Imported 1 account" in out, f"imported elsewhere → {out!r}")
    restored = Path(other) / "config.toml"
    text = restored.read_text()
    auth = tomllib.loads(text)["account"][0]["auth"]
    check(auth == {"method": "password"}, "password and credential command stay on the original device")
    restored.write_text(text.replace("[account.auth]", f"[account.auth]\npassword_cmd = {json.dumps(PASSWORD_COMMAND)}", 1))
    code, out = run(other, "account", "test", "t")
    check(code == 0, "imported account logs in after local credential setup")
    code, out = run(other, "import", bundle, THURN_PASSPHRASE="correct horse battery")
    check(code != 0 and "--force" in out, "import won't silently overwrite")

    print("4. remove")
    config_file = Path(home) / "config.toml"
    custom = Path(home) / "custom-mail"
    key = tomllib.loads(config_file.read_text())["account"][0]["id"]
    config_file.write_text(config_file.read_text().replace('display_name = "t"', f'display_name = "t"\nmail_dir = "{custom}"', 1))
    # A legacy account may own a token matching the first account's Graph suffix.
    other_key = key + ".graph-c"
    code, out = run(home, "account", "add", "other@example.com", "--name", "t.graph-c", "--password-cmd", PASSWORD_COMMAND, "--no-test", *TEST_SERVER)
    check(code == 0, "added another account")
    second_account = tomllib.loads(config_file.read_text())["account"][1]
    check("password_cmd" in second_account["auth"] and "password" not in second_account["auth"], "account uses the explicit password command")
    second = second_account["id"]
    config_file.write_text(config_file.read_text().replace(f'id = "{second}"', f'name = "{other_key}"', 1))
    code, out = run(home, "sync", "--once")
    check(code == 0, "both test accounts synced before removal")
    check((custom / key / "INBOX").is_dir(), "mail moved to the configured root")
    tokens = Path(home) / "data" / "tokens"
    tokens.mkdir(exist_ok=True)
    purge = [tokens / f"{key}{suffix}.json" for suffix in ("", ".graph-k", ".graph-kc", ".graph-s")]
    keep = [tokens / f"{other_key}.json", tokens / f"{key}.graph-other.json"]
    for path in purge + keep:
        path.touch()
    code, out = run(home, "account", "remove", "t", "--purge", "--force")
    check(not (custom / key).exists(), "purged the custom Maildir")
    check(all(not path.exists() for path in purge), "purged account tokens")
    check(all(path.exists() for path in keep), "kept other accounts' tokens")
    check(code == 0 and not (Path(home) / "data/mail" / key).exists(), "removed with local data (--purge)")
    with sqlite3.connect(Path(home) / "data/thurn.db", isolation_level=None) as db:
        def indexed(owner):
            return db.execute("SELECT count(*) FROM folders WHERE account=?", (owner,)).fetchone()[0]
        check(not indexed(key) and indexed(other_key), "purge cleared only the selected account's folders")
        code, out = run(home, "account", "remove", "t.graph-c", "--force")
        check(code == 0 and not indexed(other_key), "ordinary removal cleared the second account's folders")
        check((Path(home) / "data/mail" / other_key / "INBOX").is_dir(), "ordinary removal kept the Maildir")
    cfg = open(os.path.join(home, "config.toml")).read()
    live = [l for l in cfg.splitlines() if l.strip().startswith("[[account]]")]
    check(not live and "# repaired" in cfg, "config has no accounts left, comments kept")
finally:
    shutil.rmtree(home, ignore_errors=True)
    shutil.rmtree(other, ignore_errors=True)

check.finish()
