use super::*;
use super::test_support::*;

#[test]
fn migrate_rotate_and_restore_oauth_registration() -> Result<()> {
    let p = tmp("client-secret");
    let original = r#"[[account]]
name = "legacy"
identity = [{address="user@example.org"}]
imap = {host="imap.gmail.com", user="me"}
auth = {method="oauth2", provider="google", client_id="custom", client_secret="inline-fixture"}
"#;
    let cfg = check_and_write(&p.config_file, original)?;
    assert_eq!(cfg.plain_passwords(), ["legacy: OAuth client secret"]);
    let legacy = p.data_dir.join("old.backup");
    export(&p, &legacy, "backup")?;
    crate::secrets::fail_next_write();
    assert!(move_passwords_to_keyring(&p.config_file).is_err());
    assert_eq!(std::fs::read_to_string(&p.config_file)?, original);
    assert_eq!(move_passwords_to_keyring(&p.config_file)?.len(), 1);
    let text = std::fs::read_to_string(&p.config_file)?;
    assert!(!text.contains("inline-fixture"));
    let migrated = validate_text(&text)?;
    assert!(migrated.plain_passwords().is_empty());
    let acct = migrated.account("legacy")?;
    assert_eq!(crate::oauth::stored_client_secret(acct)?, "inline-fixture");
    let edits = [(vec!["auth", "client_secret"], Value::Str("replacement-fixture".into()))];
    crate::secrets::fail_next_write();
    assert!(update(&p.config_file, "legacy", &edits).is_err());
    assert_eq!(crate::oauth::stored_client_secret(acct)?, "inline-fixture");
    assert!(publish_client_secret(acct, "temporary", || bail!("config write failed")).is_err());
    assert_eq!(crate::oauth::stored_client_secret(acct)?, "inline-fixture");
    let changed = update(&p.config_file, "legacy", &edits)?;
    assert_eq!(crate::oauth::stored_client_secret(changed.account("legacy")?)?, "replacement-fixture");
    assert!(!std::fs::read_to_string(&p.config_file)?.contains("replacement-fixture"));
    let backup = p.data_dir.join("new.backup");
    assert_eq!(export(&p, &backup, "backup")?, 1);
    let reset = update(&p.config_file, "legacy", &[(vec!["auth", "client_id"], Value::Remove)])?;
    assert!(!reset.account("legacy")?.has_stored_client_secret());
    assert!(!crate::secrets::contains("client_secret", "legacy"));

    for (file, expected) in [(legacy, "inline-fixture"), (backup, "replacement-fixture")] {
        let q = tmp(expected);
        crate::secrets::fail_next_write();
        assert!(import(&q, &file, "backup", false).is_err());
        assert!(!q.config_file.exists());
        let (cfg, _) = import(&q, &file, "backup", false)?;
        assert!(!std::fs::read_to_string(&q.config_file)?.contains(expected));
        assert_eq!(crate::oauth::stored_client_secret(cfg.account("legacy")?)?, expected);
        assert!(cfg.plain_passwords().is_empty());
        crate::secrets::delete("client_secret", "legacy")?;
        assert!(export(&q, &q.data_dir.join("missing.backup"), "backup").is_err());
    }
    Ok(())
}

#[test]
fn migrate_inline_password_only_after_secure_write() -> Result<()> {
    let p = tmp("inline-password");
    let original = r#"[[account]]
name = "legacy"
identity = [{address="user@example.org"}]
imap = {host="imap.example.org", user="me"}
auth = {method="password", password="synthetic-secret"}
"#;
    check_and_write(&p.config_file, original)?;
    crate::secrets::fail_next_write();
    assert!(move_passwords_to_keyring(&p.config_file).is_err());
    assert_eq!(std::fs::read_to_string(&p.config_file)?, original);
    assert_eq!(move_passwords_to_keyring(&p.config_file)?.len(), 1);
    assert!(!std::fs::read_to_string(&p.config_file)?.contains("synthetic-secret"));
    assert_eq!(crate::secrets::get("password", "legacy").as_deref(), Some("synthetic-secret"));
    Ok(())
}

#[test]
fn failed_secret_writes_never_publish_credentials_or_change_auth() -> Result<()> {
    let p = tmp("credential-failure");
    let spec = Spec { name: "example".into(), email: "user@example.org".into(),
        imap_host: "imap.example.org".into(), password: Some("synthetic-password".into()), ..Default::default() };
    assert!(!spec.to_toml()?.contains("synthetic-password"));
    crate::secrets::fail_next_write();
    assert!(add(&p.config_file, &spec).is_err());
    assert!(!p.config_file.exists());
    let cfg = add(&p.config_file, &spec)?;
    let key = &cfg.accounts[0].name;
    let before = std::fs::read_to_string(&p.config_file)?;
    assert!(!before.contains("synthetic-password"));
    crate::secrets::fail_next_write();
    assert!(change_mail_auth(&p.config_file, key, "password", "replacement").is_err());
    assert_eq!(crate::secrets::get("password", key).as_deref(), Some("synthetic-password"));
    let dav = DavSpec { name: "contacts".into(), user: "user".into(), kind: "carddav".into(),
        url: "https://example.org/".into(), password: Some("another-password".into()), ..Default::default() };
    crate::secrets::fail_next_write();
    assert!(add_dav(&p.config_file, &dav).is_err());
    let bundle = Bundle { version: 1, config: legacy_account(&spec),
        secrets: BTreeMap::new(), tokens: BTreeMap::new(), scoped_contacts: vec![], sharing: None, storage_keys: BTreeMap::new() };
    crate::secrets::fail_next_write();
    assert!(restore_bundle(&p, bundle, true).is_err());
    assert!(!p.config_file.with_extension("toml.bak").exists());
    assert_eq!(std::fs::read_to_string(&p.config_file)?, before);
    Ok(())
}
