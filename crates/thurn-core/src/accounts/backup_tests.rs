use super::*;
use super::test_support::*;

#[test]
fn backup_preserves_legacy_dav_scope() -> Result<()> {
    for legacy in [true, false] {
        restore_secret("dav", "home", "saved", legacy, &mut Vec::new())?;
        assert_eq!(crate::secrets::lookup_entry("dav", "home")?, Some(("saved".into(), legacy)));
    }
    Ok(())
}
#[test]
fn restore_skips_tokens_the_backup_has_no_account_for() {
    let p = tmp("restore-stale-token");
    let spec = Spec { name: "home".into(), email: "a@x.example".into(), imap_host: "h".into(), password: Some("test".into()), ..Default::default() };
    check_and_write(&p.config_file, &legacy_account(&spec)).unwrap();
    let config = std::fs::read_to_string(&p.config_file).unwrap();
    // Legacy exports may include tokens for accounts already removed.
    let bundle = Bundle {
        version: 1,
        config,
        tokens: BTreeMap::from([("home".into(), TEST_TOKEN.into()), ("old".into(), "stale".into()), ("../escape".into(), "x".into())]),
        secrets: BTreeMap::new(),
        scoped_contacts: Vec::new(),
    };
    let (_, warnings) = restore_bundle(&p, bundle, true).unwrap();
    assert_eq!(warnings.iter().filter(|w| w.starts_with("Skipped the sign-in token")).count(), 2, "{warnings:?}");
    assert!(!p.tokens().join("home.json").exists());
    assert_eq!(store_key::read(&p,&Key::primary("home")).unwrap().unwrap().token.bearer(), "replacement");
    assert!(!p.tokens().join("old.json").exists());
    assert!(!p.tokens().join("../escape.json").exists());
    {
        assert!(!std::fs::read_to_string(&p.config_file).unwrap().contains("password ="));
        assert_eq!(crate::secrets::get("password", "home").as_deref(), Some("test"));
    }
}

#[test]
fn restore_validates_the_bundle_before_replacing_live_files() {
    let p = tmp("restore-validation");
    let spec = Spec { name: "home".into(), email: "a@x.example".into(), imap_host: "h".into(), password: Some("test".into()), ..Default::default() };
    check_and_write(&p.config_file, &legacy_account(&spec)).unwrap();
    let original = std::fs::read_to_string(&p.config_file).unwrap();
    write_private(&p.tokens().join("home.json"), b"existing").unwrap();
    let bundle = || Bundle {
        version: 1,
        config: format!("# restored\n{original}"),
        tokens: BTreeMap::from([("home".into(), TEST_TOKEN.into())]),
        secrets: BTreeMap::new(),
        scoped_contacts: Vec::new(),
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
    let mut ambiguous = bundle();
    ambiguous.config += &legacy_account(&Spec { name: "home.graph-s".into(), ..spec });
    ambiguous.tokens.insert("home.graph-s".into(), String::new());
    assert!(restore_bundle(&p, ambiguous, true).is_err());
    let mut blocked = bundle();
    blocked.tokens.insert("home.graph-s".into(), TEST_TOKEN.into());
    let destination = Key::primary("home").graph("s").unwrap().name();
    let foreign = Entry::fresh(&Key::primary("other"), serde_json::from_str(TEST_TOKEN).unwrap());
    let data = serde_json::to_string(&foreign).unwrap();
    #[cfg(unix)]
    crate::secrets::set(store_key::KIND, &destination, &data).unwrap();
    #[cfg(windows)]
    write_private(&p.credentials().join(format!("{destination}.json")), &crate::oauth::encode_token(data.as_bytes()).unwrap()).unwrap();
    let error = restore_bundle(&p, blocked, true).err().unwrap();
    assert!(error.to_string().contains("another account or purpose"));
    assert!(store_key::read(&p, &Key::primary("home")).unwrap().is_none());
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
    let file = p.data_dir.join("bundle.age");
    assert_eq!(export(&p, &file, "correct horse").unwrap(), 2);
    assert!(!std::fs::read(&file).unwrap().windows(secret.len()).any(|w| w == secret.as_bytes()), "encrypted");

    let q = tmp("import");
    assert!(import(&q, &file, "wrong", false).is_err());
    let (cfg, _) = import(&q, &file, "correct horse", false).unwrap();
    assert_eq!(cfg.accounts[0].name, key);
    assert_eq!(cfg.accounts[0].label(), "a");
    assert!(!q.tokens().join(format!("{key}.json")).exists());
    assert_eq!(store_key::read(&q,&Key::primary(&key)).unwrap().unwrap().token.bearer(), "replacement");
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
