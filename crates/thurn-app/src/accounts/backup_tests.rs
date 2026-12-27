use super::*;
use super::test_support::*;

#[test]
fn old_backups_never_replace_a_local_sign_in() -> Result<()> {
    let p = tmp("restore-stale-token");
    let spec = Spec { name: "home".into(), email: "a@x.example".into(), imap_host: "h".into(), password: Some("old-password".into()), ..Default::default() };
    let config = legacy_account(&spec);
    crate::secrets::set("password", "home", "current-password")?;
    let current = TEST_TOKEN.replace("replacement", "refreshed");
    let path = p.tokens().join("home.json");
    write_private(&path, crate::oauth::encode_token(current.as_bytes())?.as_ref())?;
    let before = std::fs::read(&path)?;
    let key = store_key::Key::primary("home");
    store_key::lock(&p)?.save(&key, serde_json::from_str(&current)?)?;
    for version in 1..=3 {
        let mut legacy = serde_json::json!({
            "version": version, "config": config,
            "tokens": {"home": TEST_TOKEN, "../escape": "stale"},
            "secrets": {"password:home": "older-password", "dav:home": "old-dav"},
            "scoped_contacts": ["home"]
        });
        if version == 3 { legacy["sharing"] = serde_json::to_value(crate::sharing::Accounts::load(&p)?)?; }
        let file = p.data_dir.join("legacy.backup");
        write_private(&file, &crate::secrets::seal_backup("legacy pass", &serde_json::to_vec(&legacy)?)?)?;
        let (cfg, _) = import(&p, &file, "legacy pass", true)?;
        assert!(cfg.plain_passwords().is_empty());
        assert_eq!(crate::secrets::get("password", "home").as_deref(), Some("current-password"));
        assert!(!crate::secrets::contains("dav", "home"));
        assert_eq!(std::fs::read(&path)?, before);
        assert_eq!(store_key::read(&p, &key)?.unwrap().token.bearer(), "refreshed");
        assert!(!p.tokens().join("../escape.json").exists());
    }
    Ok(())
}

#[test]
fn export_removes_inline_and_command_credentials_in_every_account_section() -> Result<()> {
    let p = tmp("inline-credentials-export");
    let config = r#"
# password = "sensitive-comment"
[[account]]
name = "mail"
identity = [{address="user@example.org"}]
imap = {host="imap.example.org", user="me"}
auth = {method="password", password="sensitive-mail"}
dav = {url="https://example.org/contacts", password="sensitive-dav"}
cal = {url="https://example.org/calendar", password_cmd="sensitive-command"}
[[account]]
name = "api"
identity = [{address="api@example.org"}]
jmap = {url="https://api.example.org", user="api"}
auth = {method="token", token="sensitive-token"}
[[dav]]
name = "other"
kind = "caldav"
url = "https://other.example.org"
user = "me"
password = "sensitive-other"
"#;
    check_and_write(&p.config_file, config)?;
    let file = p.data_dir.join("test.backup");
    export(&p, &file, "fixture-password")?;
    let encrypted = std::fs::read(&file)?;
    let plain = crate::secrets::open_backup("fixture-password", &encrypted)?;
    assert!(!String::from_utf8_lossy(&plain).contains("sensitive-"));
    assert_eq!(prepare_import(&file, "fixture-password")?.account_count(), 3);
    assert_eq!(std::fs::read_to_string(&p.config_file)?, config);
    Ok(())
}

#[test]
fn restore_validates_the_bundle_before_replacing_live_files() {
    let p = tmp("restore-validation");
    let spec = Spec { name: "home".into(), email: "a@x.example".into(), imap_host: "h".into(), password: Some("test".into()), ..Default::default() };
    check_and_write(&p.config_file, &legacy_account(&spec)).unwrap();
    let original = std::fs::read_to_string(&p.config_file).unwrap();
    write_private(&p.tokens().join("home.json"), b"existing").unwrap();
    let bundle = || Bundle {
        version: 1, sync: None, device: None,
        config: format!("# restored\n{original}"),
        sharing: None, storage_keys: BTreeMap::new(),
    };
    let mut invalid = bundle();
    invalid.version = 3;
    assert!(restore_bundle(&p, invalid, true).is_err());
    let mut invalid = bundle();
    invalid.config = "account = 'invalid'".into();
    assert!(restore_bundle(&p, invalid, true).is_err());
    let mut foreign = bundle();
    foreign.config = r#"[[account]]
name="home"
identity=[{address="me@example.org"}]
auth={method="oauth2",provider="google",client_id="example"}
imap={host="foreign.example.org",user="me"}
"#.into();
    let error = restore_bundle(&p, foreign, true).err().unwrap();
    assert!(format!("{error:#}").contains("foreign.example.org"), "{error:#}");
    assert_eq!(std::fs::read_to_string(&p.config_file).unwrap(), original);
    assert_eq!(std::fs::read(p.tokens().join("home.json")).unwrap(), b"existing");
    let mut unsafe_backup = bundle();
    unsafe_backup.config = original.replace("home", "older/account");
    let error = restore_bundle(&p, unsafe_backup, true).err().unwrap();
    assert!(error.to_string().contains("unsafe account key"));
    assert_eq!(std::fs::read_to_string(&p.config_file).unwrap(), original);
    assert_eq!(std::fs::read(p.tokens().join("home.json")).unwrap(), b"existing");

}

#[test]
fn export_import_roundtrip() {
    let p = tmp("export");
    // Use a long sentinel to avoid accidental matches in ciphertext.
    let secret = "plaintext-password-must-not-appear-0f3a9c";
    let s = Spec { name: "a".into(), email: "a@x.example".into(), imap_host: "h".into(), password: Some(secret.into()), ..Default::default() };
    let key = add(&p.config_file, &s).unwrap().accounts[0].name.clone();
    write_private(&p.tokens().join(format!("{key}.json")), crate::oauth::encode_token(TEST_TOKEN.as_bytes()).unwrap().as_ref()).unwrap();
    let file = p.data_dir.join("bundle.backup");
    assert_eq!(export(&p, &file, "correct horse").unwrap(), 0);
    let plain = crate::secrets::open_backup("correct horse", &std::fs::read(&file).unwrap()).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&plain).unwrap();
    assert_eq!(data["version"], 4);
    assert!(data.get("tokens").is_none() && data.get("secrets").is_none());
    assert!(!data.to_string().contains(secret) && !data.to_string().contains("replacement"));
    assert!(!std::fs::read(&file).unwrap().windows(secret.len()).any(|w| w == secret.as_bytes()), "encrypted");

    let q = tmp("import");
    assert!(import(&q, &file, "wrong", false).is_err());
    let (cfg, _) = import(&q, &file, "correct horse", false).unwrap();
    assert_eq!(cfg.accounts[0].name, key);
    assert_eq!(cfg.accounts[0].label(), "a");
    assert!(!q.tokens().join(format!("{key}.json")).exists());
    assert!(store_key::read(&q, &store_key::Key::primary(&key)).unwrap().is_none());
    assert!(import(&q, &file, "correct horse", false).is_err(), "no silent overwrite");
    #[cfg(unix)]
    {
        let target = q.config_file.with_file_name("dotfiles.toml");
        std::fs::rename(&q.config_file, &target).unwrap();
        std::os::unix::fs::symlink(&target, &q.config_file).unwrap();
        add_search(&q.config_file, "after backup", "is:unread").unwrap();
    }
    import(&q, &file, "correct horse", true).unwrap();
    #[cfg(unix)]
    {
        assert!(q.config_file.is_symlink());
        assert!(Config::load(&q.config_file).unwrap().searches.is_empty());
    }
    assert!(q.config_file.with_extension("toml.bak").exists());
}

#[test]
fn storage_backup_rebinds_only_opted_in_keys_and_preserves_rules() -> Result<()> {
    use crate::sharing::{Accounts, Settings, Mode, Rule};
    let source = tmp("storage-export");
    let target = tmp("storage-import");
    let spec = Spec { name: "Sender".into(), email: "user@example.org".into(), imap_host: "mail.example.org".into(),
        password_cmd: Some("example".into()), ..Default::default() };
    let mail = add(&source.config_file, &spec)?.accounts[0].name.clone();
    std::fs::create_dir_all(&source.data_dir)?;
    let s = Settings { name: "Files".into(), enabled: true, bucket: "private".into(), access_key: "example".into(), ..Default::default() };
    let secret = "private-storage-credential";
    Accounts::save(&source, s.clone(), secret)?;
    let rule = Rule { storage: s.id.clone(), mode: Mode::Ask, days: 3, threshold_mb: 12, allow_switch: true };
    Accounts::set_rule(&source, &mail, rule.clone())?;
    let file = source.data_dir.join("bundle.backup");
    assert_eq!(export(&source, &file, "example")?, 0);
    let snapshot = prepare_import(&file, "example")?;
    assert_eq!(snapshot.account_count(), 2);
    assert!(snapshot.summary().contains("0 secret keys"));
    assert!(!target.config_file.exists());
    // A file replacement after review cannot switch the credentials being restored.
    assert_eq!(export_with_storage(&source, &file, "example", true)?, 1);
    let (_, notes) = snapshot.install(&target, false)?;
    assert!(notes.iter().any(|n| n.contains("Files")));
    assert_eq!(Accounts::load(&target)?.rule(&mail), rule);
    assert!(s.secret(&target).is_err());
    let previous = std::fs::read(Settings::file(&target))?;
    crate::secrets::fail_next_write();
    assert!(import(&target, &file, "example", true).is_err());
    assert_eq!(std::fs::read(Settings::file(&target))?, previous);
    let (_, notes) = import(&target, &file, "example", true)?;
    assert!(notes.is_empty());
    assert_eq!(&**s.secret(&target)?, secret);
    assert!(!String::from_utf8(previous)?.contains(secret));
    assert_ne!(s.key(&source), s.key(&target));
    let legacy = Bundle { version: 2, sync: None, device: None, config: std::fs::read_to_string(&source.config_file)?, sharing: None, storage_keys: BTreeMap::new() };
    restore_bundle(&target, legacy, true)?;
    assert_eq!(Accounts::load(&target)?.rule(&mail), rule);
    Ok(())
}

#[test]
fn settings_restore_preserves_local_storage_and_its_credentials() -> Result<()> {
    use crate::sharing::{Accounts, Settings};
    let source = tmp("settings-source");
    let target = tmp("settings-target");
    let spec = Spec { name: "Restored".into(), email: "user@example.org".into(), imap_host: "mail.example.org".into(),
        password_cmd: Some("example".into()), ..Default::default() };
    add(&source.config_file, &spec)?;
    std::fs::create_dir_all(&source.data_dir)?;
    std::fs::create_dir_all(&target.data_dir)?;
    let remote = Settings { name: "Files".into(), enabled: true, bucket: "source".into(), access_key: "example".into(), ..Default::default() };
    Accounts::save(&source, remote.clone(), "source-key")?;
    // Same ID as the backup, but destination and authentication belong to this device.
    let local = Settings { bucket: "target".into(), ..remote.clone() };
    Accounts::save(&target, local.clone(), "local-key")?;
    let before = std::fs::read(Settings::file(&target))?;
    let file = source.data_dir.join("settings.backup");
    export_with_storage(&source, &file, "fixture-passphrase", true)?;
    let setup = review_backup(&target, &file, "fixture-passphrase", RestoreMode::Setup, false)?;
    setup.install(&target, true)?;
    assert_eq!(std::fs::read(Settings::file(&target))?, before);
    assert_eq!(&**local.secret(&target)?, "local-key");
    let snapshot = review_backup(&target, &file, "fixture-passphrase", RestoreMode::Recovery, true)?;
    assert!(snapshot.summary().contains("remain unchanged"));
    let (restored, notes) = snapshot.install(&target, true)?;
    assert_eq!(restored.accounts.len(), 1);
    assert!(notes.is_empty());
    assert_eq!(std::fs::read(Settings::file(&target))?, before);
    assert_eq!(&**local.secret(&target)?, "local-key");
    assert!(remote.secret(&target).is_err());
    Ok(())
}

const DESKTOP: &str = r#"
[view]
notify = true
gpu_rendering = true
[calendar]
sync_minutes = 5
day_start = 9
reminders = true
[compose]
format = "rich"
undo_send_seconds = 20
[[account]]
id = "desktop"
display_name = "Work"
identity = [{address="a@example.org", name="Updated", calendar="office/Work"}]
imap = {host="imap.example.org", user="user"}
auth = {method="password"}
sync = {bodies="2y", attachments="all", poll_interval="3m"}
mail_dir = "desktop-mail"
cal = {url="https://example.org/cal", enabled=true, mail_accounts=["desktop"]}
dav = {url="https://example.org/contacts"}
[[dav]]
id = "office"
kind = "caldav"
url = "https://server.example.org/cal"
user = "user"
mail_accounts = ["desktop"]
[[rule]]
name = "Example"
account = "desktop"
when = "from:someone"
flag = true
"#;

const LAPTOP: &str = r#"
[view]
notify = false
gpu_rendering = false
[calendar]
sync_minutes = 45
reminders = false
[compose]
undo_send_seconds = 5
[[account]]
name = "laptop"
identity = [{address="a@example.org"}]
imap = {host="IMAP.example.org", user="user"}
auth = {method="password"}
sync = {bodies="7d", attachments="none", poll_interval="1h", exclude=["Archive"]}
mail_dir = "laptop-mail"
enabled = false
tasks_enabled = false
cal = {url="https://example.org/cal", enabled=false}
[[dav]]
name = "local-office"
kind = "caldav"
url = "https://server.example.org/cal/"
user = "user"
enabled = false
"#;

#[test]
fn setup_keeps_local_preferences_and_rebinds_shared_settings() -> Result<()> {
    let source = tmp("desktop-settings");
    let target = tmp("laptop-settings");
    check_and_write(&source.config_file, DESKTOP)?;
    let laptop = format!("{LAPTOP}\n[[local]]\nname='archive'\npath='{}'\n", target.data_dir.display());
    // Independently configured mail and DAV logins can differ in case.
    let laptop = laptop.replace("user=\"user\"", "user=\"User\"").replace("user = \"user\"", "user = \"USER\"");
    check_and_write(&target.config_file, &laptop)?;
    let before = validate_text(&laptop)?;
    let file = source.data_dir.join("desktop.backup");
    export(&source, &file, "passphrase")?;
    let review = review_backup(&target, &file, "passphrase", RestoreMode::default(), true)?;
    assert_ne!(review.source_device(), "Unknown device");
    assert_eq!(review.account_count(), 2);
    assert!(review.summary().contains("Set up another device"));
    let (cfg, _) = review.install(&target, true)?;
    let a = &cfg.accounts[0];
    assert_eq!(a.name, "laptop");
    assert_eq!(a.label(), "Work");
    assert_eq!(a.identities[0].name.as_deref(), Some("Updated"));
    assert_eq!(a.identities[0].calendar.as_deref(), Some("local-office/Work"));
    assert_eq!(a.sync, before.accounts[0].sync);
    assert_eq!(a.mail_dir, before.accounts[0].mail_dir);
    assert!(!a.enabled && !a.tasks_enabled() && !a.calendars_enabled());
    assert_eq!(a.dav.as_ref().unwrap().enabled, Some(false));
    assert_eq!(a.cal.as_ref().unwrap().mail_accounts, ["laptop"]);
    assert_eq!(cfg.rules[0].account.as_deref(), Some("laptop"));
    assert_eq!(cfg.dav[0].name, "local-office");
    assert_eq!(cfg.dav[0].enabled, Some(false));
    assert_eq!(cfg.dav[0].mail_accounts.as_ref().unwrap(), &["laptop"]);
    assert!(!cfg.view.notify && !cfg.view.gpu_rendering);
    assert_eq!(cfg.calendar.sync_minutes, Some(45));
    assert_eq!(cfg.calendar.reminders, Some(false));
    assert_eq!(cfg.calendar.day_start, Some(9));
    assert_eq!(cfg.compose.undo_send_seconds, Some(5));
    assert_eq!(cfg.compose.format, validate_text(DESKTOP)?.compose.format);
    assert_eq!(cfg.local, before.local);
    assert_eq!(std::fs::read_to_string(target.config_file.with_extension("toml.bak"))?, laptop);
    Ok(())
}

#[test]
fn new_device_uses_defaults_while_recovery_restores_saved_limits_and_paths() -> Result<()> {
    let source = tmp("source-with-limits");
    let target = tmp("fresh-settings");
    check_and_write(&source.config_file, DESKTOP)?;
    let file = source.data_dir.join("desktop.backup");
    export(&source, &file, "passphrase")?;
    let setup = review_backup(&target, &file, "passphrase", RestoreMode::Setup, false)?;
    let (fresh, _) = setup.install(&target, false)?;
    assert_eq!(fresh.accounts[0].sync, Default::default());
    assert_eq!(fresh.accounts[0].mail_dir, None);
    assert_eq!(fresh.calendar.sync_minutes, None);
    assert_eq!(fresh.calendar.day_start, Some(9));
    assert!(fresh.accounts[0].calendars_enabled());
    let recovery = review_backup(&target, &file, "passphrase", RestoreMode::Recovery, true)?;
    assert!(recovery.summary().contains("Recover this device"));
    let (restored, _) = recovery.install(&target, true)?;
    assert_eq!(restored.accounts, validate_text(DESKTOP)?.accounts);
    assert_eq!(restored.calendar.sync_minutes, Some(5));
    assert!(restored.view.gpu_rendering);
    Ok(())
}

#[test]
fn setup_refuses_changed_settings_and_conflicting_account_ids() -> Result<()> {
    let source = tmp("setup-changes-source");
    let target = tmp("setup-changes-target");
    check_and_write(&source.config_file, DESKTOP)?;
    let file = source.data_dir.join("test.backup");
    export(&source, &file, "passphrase")?;
    let review = || review_backup(&target, &file, "passphrase", RestoreMode::Setup, false);
    let first = review()?;
    check_and_write(&target.config_file, LAPTOP)?;
    assert!(first.install(&target, true).unwrap_err().to_string().contains("changed after preview"));
    let second = review()?;
    let conflict = LAPTOP.replace("laptop", "desktop").replace("IMAP.example.org", "other.example.org");
    check_and_write(&target.config_file, &conflict)?;
    assert!(second.install(&target, true).unwrap_err().to_string().contains("changed after preview"));
    assert!(review().err().unwrap().to_string().contains("different servers or logins"));
    assert_eq!(std::fs::read_to_string(&target.config_file)?, conflict);
    Ok(())
}

#[test]
fn setup_keeps_a_local_calendar_and_refuses_ambiguous_mailboxes() -> Result<()> {
    let source = tmp("setup-services-source");
    let target = tmp("setup-services-target");
    let mail = DESKTOP.split("cal = {").next().unwrap();
    check_and_write(&source.config_file, mail)?;
    let file = source.data_dir.join("test.backup");
    export(&source, &file, "passphrase")?;
    let review = || review_backup(&target, &file, "passphrase", RestoreMode::Setup, false);
    let local = LAPTOP.split("[[dav]]").next().unwrap().replace("enabled=false", "enabled=true");
    check_and_write(&target.config_file, &local)?;
    let (cfg, _) = review()?.install(&target, true)?;
    assert_eq!(cfg.accounts[0].cal, validate_text(&local)?.accounts[0].cal);
    let other = local[local.find("[[account]]").unwrap()..].replace("laptop", "duplicate");
    check_and_write(&target.config_file, &format!("{local}\n{other}"))?;
    assert!(review().err().unwrap().to_string().contains("More than one local account"));
    Ok(())
}
