use super::*;
use super::test_support::*;

#[test]
#[cfg(unix)]
fn config_symlink_is_preserved() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = tempfile::tempdir()?;
    let real = tmp.path().join("real/settings");
    let link = tmp.path().join("profile/config.toml");
    two_accounts(&real)?;
    std::fs::create_dir(link.parent().unwrap())?;
    symlink("../real/settings", &link)?;
    update(&link, "a", &[(vec!["display_name"], Value::Str("Calendar".into()))])?;
    assert!(link.is_symlink());
    assert_eq!(get(&real, "a", &["display_name"]).as_deref(), Some("Calendar"));
    assert_eq!(std::fs::metadata(&real)?.permissions().mode() & 0o777, 0o600);
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o400))?;
    assert!(add_search(&link, "new", "subject:today").is_err());
    assert!(link.is_symlink());
    std::fs::remove_file(&real)?;
    assert!(add_search(&link, "new", "subject:today").is_err());
    assert!(link.is_symlink() && !real.exists());
    Ok(())
}

#[test]
fn concurrent_edits_are_serialized() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("config.toml");
    two_accounts(&file)?;
    #[cfg(unix)]
    let alias = tmp.path().join("alias.toml");
    #[cfg(unix)]
    std::os::unix::fs::symlink("config.toml", &alias)?;
    #[cfg(not(unix))]
    let alias = file.clone();
    let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
    let workers = [("a", file.clone()), ("b", alias)].map(|(key, path)| {
        let gate = gate.clone();
        std::thread::spawn(move || -> Result<()> {
            gate.wait();
            for n in 0..50 {
                update(&path, key, &[(vec!["display_name"], Value::Str(format!("{key}-{n}")))])?;
            }
            Ok(())
        })
    });
    for worker in workers { worker.join().unwrap()?; }
    let cfg = Config::load(&file)?;
    for key in ["a", "b"] {
        assert_eq!(cfg.account_key(&format!("{key}-49"))?, key);
    }
    Ok(())
}

#[test]
fn editor_does_not_block_or_replace_a_concurrent_save() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("config.toml");
    two_accounts(&file)?;
    let err = edit_config(&file, |draft| {
        std::fs::write(draft, "# unsaved edit\n")?;
        add_search(&file, "concurrent", "subject:today")?;
        Ok(())
    }).unwrap_err();
    assert!(err.to_string().contains("changed while editing"));
    assert!(std::fs::read_to_string(file)?.contains("concurrent"));
    Ok(())
}

#[test]
fn first_account_can_enable_incoming_daemon_scans() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[filters]\nspam='off'\n")?;
    let spec = Spec { enable_clamd: true, name: "work".into(), email: "test@example.org".into(),
        jmap_url: Some("https://mail.example.org".into()), password_cmd: Some("example-command".into()),
        ..Default::default() };
    let cfg = add(&path, &spec)?;
    assert_eq!(cfg.filters.virus, crate::config::ClamMode::Daemon);
    assert!(cfg.filters.scan_incoming());
    assert_eq!(cfg.filters.spam, crate::config::FilterMode::Off);
    Ok(())
}

#[test]
fn can_fix_one_insecure_account_at_a_time_without_saving_a_downgrade() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let account = |name: &str| format!(
        "[[dav]]\nname='{name}'\nkind='caldav'\nurl='http://{name}.example.org'\nuser='me'\n"
    );
    std::fs::write(&path, account("a") + &account("b"))?;
    let edit = |name: &str, scheme: &str| {
        update(&path, name, &[(vec!["url"], Value::Str(format!("{scheme}://{name}.example.org")))])
    };
    edit("a", "https")?;
    let saved = std::fs::read(&path)?;
    assert!(edit("a", "http").is_err());
    assert_eq!(std::fs::read(&path)?, saved);
    Config::validate(&edit("b", "https")?)
}

#[test]
fn removing_a_mail_account_unmaps_it_from_calendars() {
    let dir = std::env::temp_dir().join(format!("thurn-unmap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    let acct = |n: &str| format!("[[account]]\nname = \"{n}\"\n[[account.identity]]\naddress = \"me@{n}.example\"\n[account.imap]\nhost = \"h\"\nuser = \"me\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n");
    let dav = |n: &str, m: &str| format!("[[dav]]\nname = \"{n}\"\nkind = \"caldav\"\nurl = \"https://dav.example/\"\nuser = \"me\"\nmail_accounts = {m}\n");
    std::fs::write(&path, format!("{}{}[account.cal]\nmail_accounts = [\"a\"]\n{}{}", acct("a"), acct("b"), dav("only", "[\"a\"]"), dav("both", "[\"a\", \"b\"]"))).unwrap();
    let cfg = super::remove(&path, "a").unwrap();
    assert!(cfg.account("b").unwrap().cal.as_ref().unwrap().mail_accounts.is_empty());
    let mapped = |n: &str| cfg.dav.iter().find(|d| d.name == n).unwrap().mail_accounts.clone();
    assert_eq!(mapped("only"), Some(vec![]), "an emptied list stays explicit");
    assert_eq!(mapped("both"), Some(vec!["b".to_string()]));
    let cfg = super::remove(&path, "b").unwrap();
    assert!(cfg.accounts.is_empty() && cfg.dav.iter().all(|d| d.mail_accounts == Some(vec![])));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn signatures_move_rename_remove() {
    let dir = std::env::temp_dir().join(format!("thurn-sig-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        "# keep me\n[[account]]\nname = \"a\"\n[[account.identity]]\naddress = \"me@a.example\"\nname = \"Me\"\nsignature = \"Me\\nAcme\"\nsignature_html = \"<b>Me</b>\"\n[[account.identity]]\naddress = \"*@alias.example\"\nsignature = \"Me\\nAcme\"\nsignature_html = \"<b>Me</b>\"\n[account.imap]\nhost = \"h\"\nuser = \"me\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n",
    )
    .unwrap();
    assert!(super::migrate_signatures(&path).unwrap());
    let cfg = crate::config::Config::load(&path).unwrap();
    assert_eq!(cfg.signatures.len(), 1, "the same signature once");
    assert_eq!(cfg.signatures[0].name, "Me");
    let ids = &cfg.accounts[0].identities;
    assert!(ids.iter().all(|i| i.use_signature.as_deref() == Some("Me") && i.signature.is_none()));
    assert_eq!(cfg.signature_for(&ids[1]).unwrap(), ("Me\nAcme".to_string(), Some("<b>Me</b>".to_string())));
    assert!(!super::migrate_signatures(&path).unwrap(), "only once");
    let (_, n) = super::add_signature(&path).unwrap();
    assert_eq!(n, "Signature");
    let cfg = super::set_signature(&path, "Me", "Work", "Me at work", None).unwrap();
    assert_eq!(cfg.accounts[0].identities[0].use_signature.as_deref(), Some("Work"), "renames follow");
    assert!(super::set_signature(&path, "Signature", "Work", "x", None).is_err(), "names are unique");
    let cfg = super::remove_signature(&path, "Work").unwrap();
    assert!(cfg.accounts[0].identities.iter().all(|i| i.use_signature.is_none()));
    assert!(std::fs::read_to_string(&path).unwrap().starts_with("# keep me"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn update_get_and_identities() {
    let dir = std::env::temp_dir().join(format!("thurn-acct-upd-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        "# my comment\n[[account]]\nname = \"a\"\n[[account.identity]]\naddress = \"me@a.example\"\n[account.imap]\nhost = \"imap.a.example\" # the server\nuser = \"me\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n",
    )
    .unwrap();
    update(
        &path,
        "a",
        &[
            (vec!["imap", "host"], Value::Str("imap2.a.example".into())),
            (vec!["imap", "port"], Value::Int(1993)),
            (vec!["identity", "0", "sign"], Value::Bool(true)),
            (vec!["color"], Value::Str("#123456".into())),
            (vec!["sync", "watch"], Value::List(vec!["INBOX".into(), "Sent".into()])),
        ],
    )
    .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# my comment"), "comments kept: {text}");
    assert_eq!(get(&path, "a", &["imap", "host"]).as_deref(), Some("imap2.a.example"));
    assert_eq!(get(&path, "a", &["imap", "port"]).as_deref(), Some("1993"));
    assert_eq!(get(&path, "a", &["identity", "0", "sign"]).as_deref(), Some("true"));
    assert_eq!(get(&path, "a", &["sync", "watch"]).as_deref(), Some("INBOX, Sent"));
    assert_eq!(get(&path, "a", &["color"]).as_deref(), Some("#123456"));
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(update(&path, "a", &[(vec!["imap", "port"], Value::Str("lots".into()))]).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    // An empty account name selects global settings.
    let cfg = update(&path, "", &[(vec!["logging", "level"], Value::Str("debug".into())), (vec!["logging", "redact"], Value::Bool(false))]).unwrap();
    assert_eq!(cfg.logging.level.as_deref(), Some("debug"));
    assert!(!cfg.logging.redact());
    let cfg = update(&path, "a", &[(vec!["identity", "0", "calendar"], Value::Str("a/Work".into()))]).unwrap();
    assert_eq!(cfg.accounts[0].identities[0].calendar.as_deref(), Some("a/Work"));
    update(&path, "a", &[(vec!["color"], Value::Remove)]).unwrap();
    assert_eq!(get(&path, "a", &["color"]), None);
    // Every account must retain at least one identity.
    let cfg = add_identity(&path, "a", "alias@a.example", Some("Alias")).unwrap();
    assert_eq!(cfg.accounts[0].identities.len(), 2);
    assert_eq!(get(&path, "a", &["identity", "1", "name"]).as_deref(), Some("Alias"));
    let cfg = remove_identity(&path, "a", 1).unwrap();
    assert_eq!(cfg.accounts[0].identities.len(), 1);
    assert!(remove_identity(&path, "a", 0).is_err());
    #[cfg(unix)]
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&path).unwrap().permissions()) & 0o777, 0o600);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn add_remove_keeps_comments() {
    let p = tmp("addrm");
    let mut s = Spec {
        name: "home".into(),
        email: "me@example.com".into(),
        display_name: Some("Me \"Quoted\"".into()),
        imap_host: "imap.example.com".into(),
        smtp_host: "smtp.example.com".into(),
        password_cmd: Some("pass show mail/home".into()),
        ..Default::default()
    };
    let cfg = add(&p.config_file, &s).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |f: &Path| std::fs::metadata(f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&p.config_file), 0o600, "config holds passwords: owner-only");
        std::fs::set_permissions(&p.config_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        remove(&p.config_file, "home").unwrap();
        assert_eq!(mode(&p.config_file), 0o600, "rewrites tighten a loose config");
        add(&p.config_file, &s).unwrap();
    }
    assert_eq!(cfg.accounts.len(), 1);
    assert_eq!(cfg.accounts[0].identities[0].name.as_deref(), Some("Me \"Quoted\""));
    s.name = "work".into();
    s.email = "me@company.com".into();
    s.password_cmd = None;
    s.imap_host.clear();
    s.smtp_host.clear();
    // Google app passwords support mail only. Browser sign-in requires a registration.
    let mut g = s.clone();
    assert_eq!(g.apply_preset(Preset::Google, None).is_ok(), crate::oauth::default_client_id(crate::config::Provider::Google).is_some());
    let mut g = Spec { password: Some("app".into()), ..s.clone() };
    g.apply_preset(Preset::Google, None).unwrap();
    assert!(g.oauth.is_none() && g.imap_host == "imap.gmail.com" && g.smtp_host == "smtp.gmail.com");
    let mut g = s.clone();
    g.apply_preset(Preset::Google, Some("id".into())).unwrap();
    assert_eq!(g.oauth, Some((crate::config::Provider::Google, Some("id".into()))));
    let built_in = crate::oauth::default_client_id(crate::config::Provider::Microsoft).is_some();
    assert_eq!(s.apply_preset(Preset::Microsoft, None).is_ok(), built_in);
    if !built_in { s.apply_preset(Preset::Microsoft, Some("test-client".into())).unwrap(); }
    assert!(!validate_text(&s.to_toml().unwrap()).unwrap().accounts[0].sends_through_graph());
    s.graph_send = true;
    s.microsoft_tenant = Some("organizations".into());
    let mut custom = s.clone();
    custom.apply_preset(Preset::Microsoft, Some("work-app".into())).unwrap();
    custom.client_secret = Some("test-value".into());
    let cfg = validate_text(&custom.to_toml().unwrap()).unwrap();
    assert!(matches!(&cfg.accounts[0].auth, crate::config::Auth::Oauth2 { client_id: Some(id), client_secret: None, client_secret_stored: true, tenant, .. }
        if id == "work-app" && tenant == "organizations"));
    let cfg = add(&p.config_file, &s).unwrap();
    assert!(cfg.accounts[1].sends_through_graph() && cfg.accounts[1].smtp.is_some());
    assert_eq!(cfg.accounts[1].imap.as_ref().unwrap().host, "outlook.office365.com");
    assert!(add(&p.config_file, &s).is_err(), "duplicate name refused");

    let before = std::fs::read_to_string(&p.config_file).unwrap();
    let home = cfg.account_key("home").unwrap();
    let with_rule = format!("{before}\n[[rule]]\nname = 'home only'\nwhen = 'is:unread'\naccount = '{home}'\nmark_read = true\n");
    std::fs::write(&p.config_file, &with_rule).unwrap();
    assert!(remove(&p.config_file, "home").unwrap_err().to_string().contains("home only"));
    assert_eq!(std::fs::read_to_string(&p.config_file).unwrap(), with_rule);
    std::fs::write(&p.config_file, &before).unwrap();
    let cfg = remove(&p.config_file, "home").unwrap();
    assert_eq!(cfg.accounts.iter().map(|a| a.label()).collect::<Vec<_>>(), ["work"]);
    let text = std::fs::read_to_string(&p.config_file).unwrap();
    assert!(text.contains("# thurn configuration"), "comments kept");
    let comments = |t: &str| t.lines().filter(|l| l.trim_start().starts_with('#')).count();
    assert_eq!(comments(&text), comments(&before), "no comment lost");
    remove(&p.config_file, "work").unwrap();  // Preserve the final table's comments at the end of the document.
    assert_eq!(comments(&std::fs::read_to_string(&p.config_file).unwrap()), comments(&before));
    assert!(remove(&p.config_file, "nope").is_err());
}
#[test]
fn display_names_do_not_control_cache_identity() -> Result<()> {
    let p = tmp("account-id");
    let mut spec = Spec { name: "Personal".into(), email: "me@example.org".into(),
        display_name: Some("Sender".into()), imap_host: "imap.example.org".into(),
        password_cmd: Some("dummy".into()), ..Default::default() };
    let cfg = add(&p.config_file, &spec)?;
    let key = cfg.account_key("Personal")?;
    assert_eq!(uuid::Uuid::parse_str(key)?.get_version_num(), 4);
    let store = crate::store::Store::open(&p)?;
    let inbox = store.upsert_folder(key, "INBOX", None, Some("inbox"), true)?;
    store.set_state(key, "sync", Some("first"))?;
    let rename = |key: &str| update(&p.config_file, key, &[(vec!["display_name"], Value::Str("Private".into()))]);
    let renamed = rename(key)?;
    assert_eq!(renamed.resolve_search("account:Private"), format!("account:\"{key}\""));
    assert_eq!(renamed.account_key("Private")?, key);
    assert_eq!(renamed.account(key)?.identities[0].name.as_deref(), Some("Sender"));
    assert_eq!(store.folder_named(renamed.account_key("Private")?, "INBOX")?, Some(inbox));
    for field in ["name", "id"] {
        assert!(update(&p.config_file, key, &[(vec![field], Value::Str("change".into()))]).is_err());
    }
    remove_account(&p, key, false)?;
    spec.name = "Private".into();
    let fresh = add(&p.config_file, &spec)?;
    let new_key = fresh.account_key("Private")?;
    assert_ne!(new_key, key);
    assert!(fresh.account(key).is_err());
    assert!(store.folder_named(new_key, "INBOX")?.is_none());
    assert!(store.state(new_key, "sync")?.is_none());
    assert!(store.state(key, "sync")?.is_none());
    assert!(store.folder_named(key, "INBOX")?.is_none());
    let legacy = legacy_account(&spec);
    check_and_write(&p.config_file, &legacy)?;
    let legacy_id = crate::config::account_id("Private").to_string();
    update(&p.config_file, "Private", &[(vec!["display_name"], Value::Str("Home".into()))])?;
    let cfg = Config::load(&p.config_file)?;
    assert_eq!(cfg.account_key(&legacy_id)?, "Private");
    assert_eq!(cfg.account_key("Home")?, "Private");
    update(&p.config_file, "Private", &[(vec!["display_name"], Value::Str("New label".into()))])?;
    let cfg = Config::load(&p.config_file)?;
    assert_eq!(cfg.resolve_search("account:\"New label\""), "account:\"Private\"");
    // Removing a pre-UUID profile must not make its storage key available to a new account.
    store.set_state("Private", "sync", Some("legacy"))?;
    write_private(&p.tokens().join("Private.json"), b"legacy-token")?;
    remove_account(&p, "Private", false)?;
    assert!(store.state("Private", "sync")?.is_none());
    let recreated = add(&p.config_file, &spec)?;
    let key = recreated.account_key("Private")?;
    assert_ne!(key, "Private");
    assert!(store.state(key, "sync")?.is_none());
    assert!(!p.tokens().join(format!("{key}.json")).exists());
    assert!(!p.tokens().join("Private.json").exists());
    Ok(())
}
#[test]
fn saved_searches() {
    let dir = std::env::temp_dir().join(format!("thurn-ss-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("config.toml");
    std::fs::write(&f, "# mine\n[[account]]\nname = \"a\"\n[[account.identity]]\naddress = \"me@a.example\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n").unwrap();
    let c = add_search(&f, "Boss, unread", "from:boss is:unread").unwrap();
    assert_eq!(c.searches.len(), 1);
    let c = add_search(&f, "Boss, unread", "from:boss is:unread newer:7d").unwrap();
    assert_eq!((c.searches.len(), c.searches[0].query.as_str()), (1, "from:boss is:unread newer:7d"), "same name: replaced");
    assert!(std::fs::read_to_string(&f).unwrap().starts_with("# mine"), "comments kept");
    assert_eq!(edit_search_folder(&f, None, Some("Work")).unwrap().search_folders, ["Work"]);
    assert!(edit_search_folder(&f, None, Some("Work")).is_err());
    assert!(save_search(&f, None, "Boss, unread", "is:read", None).is_err());
    save_search(&f, Some("Boss, unread"), "Review", "from:boss", Some("Work")).unwrap();
    assert!(move_search(&f, "Missing", Some("Work")).is_err());
    assert!(move_search(&f, "Review", Some("Missing")).is_err());
    assert!(move_search(&f, "Review", None).unwrap().searches[0].folder.is_none());
    let c = move_search(&f, "Review", Some("Work")).unwrap();
    assert_eq!(c.searches[0].query, "from:boss");
    let c = edit_search_folder(&f, Some("Work"), Some("Business")).unwrap();
    assert_eq!(c.searches[0].folder.as_deref(), Some("Business"));
    assert!(save_search(&f, None, "Bank", "from:bank", Some("Work")).is_err());
    let c = edit_search_folder(&f, Some("Business"), None).unwrap();
    assert!(c.search_folders.is_empty() && c.searches[0].folder.is_none());
    assert_eq!(c.searches[0].query, "from:boss");
    assert!(remove_search(&f, "Review").unwrap().searches.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn general_settings() {
    let dir = std::env::temp_dir().join(format!("thurn-gen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("config.toml");
    std::fs::write(&f, "[[account]]\nname = \"a\"\n[[account.identity]]\naddress = \"me@a.example\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n").unwrap();
    assert_eq!(Config::load(&f).unwrap().view.default, crate::config::DefaultView::Clean, "Clean unless chosen");
    let c = update(&f, "", &[(vec!["view", "default"], Value::Str("original".into()))]).unwrap();
    assert_eq!(c.view.default, crate::config::DefaultView::Original);
    assert_eq!(c.view.mark_read_delay(), std::time::Duration::from_secs(1));
    let key = vec!["view", "mark_read_seconds"];
    for seconds in [3, 0] {
        let c = update(&f, "", &[(key.clone(), Value::Int(seconds))]).unwrap();
        assert_eq!(c.view.mark_read_delay().as_secs(), seconds as u64);
    }
    assert!(update(&f, "", &[(key.clone(), Value::Int(-1))]).is_err());
    let c = update(&f, "", &[(key, Value::Remove)]).unwrap();
    assert_eq!(c.view.mark_read_seconds, 1);
    assert_eq!(get(&f, "", &["view", "default"]).as_deref(), Some("original"));
    let c = update(
        &f,
        "",
        &[
            (vec!["view", "list_scroll_lines"], Value::Float(3.0)),
            (vec!["view", "message_scroll_lines"], Value::Float(0.5)),
            (vec!["view", "smooth_scrolling"], Value::Bool(false)),
        ],
    )
    .unwrap();
    assert_eq!((c.view.list_scroll_lines, c.view.message_scroll_lines, c.view.smooth_scrolling), (Some(3.0), Some(0.5), false));
    // Accept integer literals in hand-edited configurations.
    let text = std::fs::read_to_string(&f).unwrap().replace("list_scroll_lines = 3.0", "list_scroll_lines = 3");
    std::fs::write(&f, text).unwrap();
    assert_eq!(Config::load(&f).unwrap().view.list_scroll_lines, Some(3.0));
    let _ = std::fs::remove_dir_all(dir);
}
