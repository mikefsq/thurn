use super::*;
use super::test_support::*;

#[test]
fn google_access_combines_an_app_password_with_oauth() -> Result<()> {
    let paths = tmp("google-access");
    let mut spec = Spec { name: "google".into(), email: "me@example.org".into(), password: Some("app-password".into()), ..Default::default() };
    spec.apply_preset(Preset::Google, None)?;
    let cfg = add(&paths.config_file, &spec)?;
    let acct = &cfg.accounts[0];
    let (key, leaf) = (acct.name.clone(), acct.maildir_leaf());
    let text = || std::fs::read_to_string(&paths.config_file).unwrap();
    let save = |access: GoogleAccess, more: &[(&str, Value)], passwords: &[(&str, String)]| -> Result<Config> {
        let cfg = crate::config::Config::load(&paths.config_file)?;
        let acct = cfg.account(&key)?;
        let edits = access.edits(acct, acct.mail_enabled)?;
        let mut refs: Vec<(Vec<&str>, Value)> = edits.iter().map(|(p, v)| (p.iter().map(String::as_str).collect(), v.clone())).collect();
        refs.extend(more.iter().map(|(k, v)| (vec!["auth", k], v.clone())));
        update_settings(&paths, &key, &refs, None, passwords)
    };
    let registration = |id: &str, secret: &str| [("client_id", Value::Str(id.into())), ("client_secret", Value::Str(secret.into()))];

    let password = GoogleAccess { app_password: true, ..Default::default() };
    assert_eq!(GoogleAccess::of(acct), password);
    assert!(password.edits(acct, true)?.is_empty());
    assert!(GoogleAccess::default().edits(acct, true).is_err());
    assert!(GoogleAccess { mail: true, ..password }.edits(acct, true).is_err());

    // OAuth for calendars leaves mail on its app password.
    let mixed = GoogleAccess { calendar: true, tasks: true, ..password };
    let cfg = save(mixed, &registration("id", "secret"), &[])?;
    let acct = cfg.account(&key)?;
    assert_eq!(GoogleAccess::of(acct), mixed);
    assert_eq!((acct.oauth_provider(), acct.mail_oauth()), (Some(crate::config::Provider::Google), None));
    assert_eq!(acct.maildir_leaf(), leaf);
    assert_eq!(crate::oauth::stored_client_secret(acct)?, "secret");
    assert_eq!(crate::secrets::get("password", &key).as_deref(), Some("app-password"));
    assert!(!["secret\"", "app-password"].iter().any(|s| text().contains(s)));
    assert!(mixed.edits(acct, true)?.is_empty());

    // The registration and the saved app password survive a round trip through OAuth-only mail.
    let all = GoogleAccess { app_password: false, mail: true, calendar: true, contacts: true, tasks: true };
    let cfg = save(all, &[], &[])?;
    let acct = cfg.account(&key)?;
    assert_eq!(GoogleAccess::of(acct), all);
    assert!(!text().contains("mail_password"));
    assert!(crate::send::block_on(crate::imap::password(acct)).is_err());
    let cfg = save(password, &[], &[("password", "new-password".into())])?;
    let acct = cfg.account(&key)?;
    assert_eq!(GoogleAccess::of(acct), password);
    assert_eq!(crate::oauth::stored_client_secret(acct)?, "secret");
    assert_eq!(crate::secrets::get("password", &key).as_deref(), Some("new-password"));
    assert!(crate::addressbook::accounts(&cfg).is_empty() && crate::calendar::accounts(&cfg).is_empty());

    // With mail off, the stored choice stays for when mail is turned on again.
    let calendar = GoogleAccess { calendar: true, ..Default::default() };
    let edits = calendar.edits(acct, false)?;
    assert_eq!(edits, [(vec!["cal".to_owned(), "enabled".into()], Value::Bool(true))]);
    assert!(change_mail_auth(&paths.config_file, &key, "password", "x").is_err());
    let _ = std::fs::remove_dir_all(paths.config_file.parent().unwrap());
    Ok(())
}

#[test]
fn an_app_password_for_mail_requires_google() {
    let config = |provider: &str, host: &str| toml::from_str::<Config>(&format!(
        "[[account]]\nname='a'\nidentity=[{{address='a@example.org'}}]\nimap={{host='{host}',user='a'}}\nauth={{method='oauth2',provider='{provider}',mail_password=true}}\n")).unwrap();
    assert!(Config::validate(&config("google", "imap.gmail.com")).is_ok());
    assert!(Config::validate(&config("microsoft", "outlook.office365.com")).unwrap_err().to_string().contains("mail_password"));
}

#[test]
fn google_calendar_only_uses_calendar_consent_without_a_mail_worker() {
    let paths = tmp("google-calendar-only");
    let mut spec = Spec {
        name: "work".into(), email: "me@company.example".into(),
        mail_disabled: true,
        preset_services: Some(PresetServices { contacts: false, calendars: true }),
        ..Default::default()
    };
    spec.apply_preset(Preset::Google, Some("test-client".into())).unwrap();
    spec.client_secret = Some("test-secret".into());
    let cfg = add(&paths.config_file, &spec).unwrap();
    assert_eq!(cfg.mail_accounts().count(), 0);
    assert!(crate::addressbook::accounts(&cfg).is_empty());
    assert_eq!(crate::calendar::accounts(&cfg).len(), 1);
    let signup = crate::oauth::begin(&cfg.accounts[0], false, &cfg).unwrap();
    let url = reqwest::Url::parse(&signup.url).unwrap();
    assert!(url.query_pairs().any(|(k, v)| k == "client_id" && v == "test-client"));
    assert!(!signup.url.contains("test-secret"));
    let (_, scope) = url.query_pairs().find(|(k, _)| k == "scope").unwrap();
    assert_eq!(scope, "https://www.googleapis.com/auth/calendar");
    assert_eq!(doctor_plan(&cfg).len(), 1);
    let (tx, rx) = std::sync::mpsc::channel();
    let _engine = crate::sync::Engine::start(&cfg, &paths, tx, true).unwrap();
    assert!(matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected))); // test-only receiver
    assert!(crate::compose::Draft::new(&cfg, "work").is_err());
    let _ = std::fs::remove_dir_all(paths.config_file.parent().unwrap());
}

#[test]
fn icloud_service_choices_and_logins() -> Result<()> {
    assert_eq!(Preset::parse("iCloud")?, Preset::ICloud);
    for mail in [false, true] {
        for contacts in [false, true] {
            for calendars in [false, true] {
                let mut spec = Spec {
                    name: "Apple".into(), email: "alice@icloud.com".into(),
                    mail_disabled: !mail, password_cmd: Some("test-password-command".into()),
                    preset_services: Some(PresetServices { contacts, calendars }),
                    ..Default::default()
                };
                let setup = spec.apply_preset(Preset::ICloud, None);
                if !(mail || contacts || calendars) {
                    assert!(setup.is_err());
                    continue;
                }
                setup?;
                let cfg = validate_text(&spec.to_toml()?)?;
                assert_eq!(cfg.mail_accounts().count(), usize::from(mail));
                assert_eq!(crate::addressbook::accounts(&cfg).len(), usize::from(contacts));
                assert_eq!(crate::calendar::accounts(&cfg).len(), usize::from(calendars));
                let a = &cfg.accounts[0];
                assert!(a.icloud_server() && a.oauth_provider().is_none());
                if !mail {
                    assert!(cfg.mailbox_names().next().is_none());
                    let probes: Vec<_> = doctor_plan(&cfg).iter().map(Step::service).collect();
                    let expected: Vec<_> = contacts.then_some("CardDAV").into_iter().chain(calendars.then_some("CalDAV")).collect();
                    assert_eq!(probes, expected);
                }
                let i = a.imap.as_ref().unwrap();
                let s = a.smtp.as_ref().unwrap();
                assert_eq!((i.host.as_str(), i.port(), i.security, i.user.as_str()),
                    ("imap.mail.me.com", 993, Security::Tls, "alice"));
                assert_eq!((s.host.as_str(), s.port(), s.security, s.user.as_deref()),
                    ("smtp.mail.me.com", 587, Security::Starttls, Some("alice@icloud.com")));
                for (dav, url) in [(&a.dav, "https://contacts.icloud.com/"), (&a.cal, "https://caldav.icloud.com/")] {
                    let d = dav.as_ref().unwrap();
                    assert_eq!(d.url.as_deref(), Some(url));
                    assert_eq!(d.user.as_deref(), Some("alice@icloud.com"));
                    assert!(d.password.is_none() && d.password_cmd.is_none());
                }
            }
        }
    }
    Ok(())
}

#[test]
fn icloud_pasted_passwords_are_cleaned_on_setup_and_read() -> Result<()> {
    let mut spec = Spec {
        name: "Apple".into(), email: "alice@icloud.com".into(),
        password: Some(" abcd-efgh-ijkl-mnop\r\n".into()),
        ..Default::default()
    };
    spec.apply_preset(Preset::ICloud, None)?;
    assert_eq!(spec.password.as_deref(), Some("abcd-efgh-ijkl-mnop"));
    // Model an older credential via the in-memory source. The mock keyring
    // is thread-local and the actual keyring read runs on a worker.
    let mut a = validate_text(&spec.to_toml()?)?.accounts.remove(0);
    let auth = |s: &str| crate::config::Auth::Password { password: Some(s.into()), password_cmd: None };
    let pasted = "abcd-efgh-ijkl-mnop\n";
    a.auth = auth(pasted);
    assert_eq!(crate::send::block_on(crate::imap::password(&a))?, "abcd-efgh-ijkl-mnop");
    assert_eq!(a.auth, auth(pasted));
    a.auth = auth("first\nsecond");
    assert!(crate::send::block_on(crate::imap::password(&a)).is_err());
    a.imap.as_mut().unwrap().host = "imap.example.org".into();
    a.auth = auth(" keep spaces ");
    assert_eq!(crate::send::block_on(crate::imap::password(&a))?, " keep spaces ");
    Ok(())
}

#[test]
fn icloud_separate_apple_account_and_secure_password() -> Result<()> {
    let paths = tmp("icloud");
    let mut spec = Spec {
        name: "Apple".into(), email: "alice@me.com".into(),
        user: Some("alice@icloud.com".into()), dav_user: Some("apple@example.org".into()),
        password: Some("test-apple-app-password".into()),
        preset_services: Some(PresetServices { contacts: true, calendars: true }),
        ..Default::default()
    };
    assert!(spec.clone().apply_preset(Preset::ICloud, Some("oauth-id".into())).is_err());
    assert!(Spec { api_token: true, ..spec.clone() }.apply_preset(Preset::ICloud, None).is_err());
    assert!(Spec { jmap_url: Some("https://example.org".into()), ..spec.clone() }.apply_preset(Preset::ICloud, None).is_err());
    spec.apply_preset(Preset::ICloud, None)?;
    let cfg = add(&paths.config_file, &spec)?;
    let a = &cfg.accounts[0];
    assert_eq!(a.user(), "alice@icloud.com");
    assert_eq!(a.smtp.as_ref().unwrap().user.as_deref(), Some("alice@me.com"));
    for d in [&a.dav, &a.cal] {
        assert_eq!(d.as_ref().unwrap().user.as_deref(), Some("apple@example.org"));
    }
    assert!(!std::fs::read_to_string(&paths.config_file)?.contains("test-apple-app-password"));
    assert!(crate::secrets::contains("password", &a.name));
    std::fs::remove_dir_all(paths.config_file.parent().unwrap())?;
    Ok(())
}

#[test]
fn microsoft_setup_enables_only_the_selected_services() {
    for mail in [false, true] {
        for contacts in [false, true] {
            for calendars in [false, true] {
                let mut spec = Spec {
                    name: "work".into(), email: "user@example.org".into(),
                    mail_disabled: !mail, graph_send: true, graph_receive: true,
                    preset_services: Some(PresetServices { contacts, calendars }),
                    ..Default::default()
                };
                spec.apply_preset(Preset::Microsoft, Some("test-client".into())).unwrap();
                if !(mail || contacts || calendars) {
                    assert!(spec.to_toml().unwrap_err().to_string().contains("Choose Mail, Contacts, Calendars or Tasks"));
                    continue;
                }
                let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
                assert_eq!(cfg.mail_accounts().count(), usize::from(mail));
                assert_eq!(crate::addressbook::accounts(&cfg).len(), usize::from(contacts));
                assert_eq!(crate::calendar::accounts(&cfg).len(), usize::from(calendars));
                let signup = crate::oauth::begin(&cfg.accounts[0], true, &cfg).unwrap();
                let url = reqwest::Url::parse(&signup.url).unwrap();
                let (_, scope) = url.query_pairs().find(|(k, _)| k == "scope").unwrap();
                for (permission, enabled) in [("Mail.ReadWrite", mail), ("Mail.Send", mail), ("Contacts.ReadWrite", contacts), ("Calendars.ReadWrite", calendars)] {
                    assert_eq!(scope.contains(permission), enabled, "{scope}");
                }
                assert!(scope.contains("offline_access") && !scope.contains("outlook.office.com"));
            }
        }
    }
}

#[test]
fn generic_jmap_service_choices_survive_account_creation() {
    let mut spec = Spec { name: "work".into(), email: "user@example.org".into(),
        jmap_url: Some("https://mail.example.org".into()), password_cmd: Some("example-command".into()),
        ..Default::default() };
    assert!(spec.set_jmap_services(false, true, false).is_err());
    assert!(spec.set_jmap_services(true, true, true).is_err());

    for (native, contacts, calendars) in [(true, true, true), (false, true, true), (false, true, false), (true, false, false)] {
        let paths = tmp(&format!("generic-jmap-{native}-{contacts}-{calendars}"));
        spec.carddav_url = Some("https://contacts.example.org/".into());
        spec.caldav_url = calendars.then(|| "https://calendar.example.org/".into());
        spec.calendar_mail_accounts = vec!["work".into()];
        spec.mail_disabled = calendars;
        spec.set_jmap_services(native, contacts, calendars).unwrap();
        add(&paths.config_file, &spec).unwrap();
        let cfg = Config::load(&paths.config_file).unwrap();
        let account = cfg.account(cfg.account_key("work").unwrap()).unwrap();
        assert_eq!(cfg.mail_accounts().count(), usize::from(!spec.mail_disabled));
        assert_eq!(account.jmap_base(), Some("https://mail.example.org"));
        assert_eq!(account.jmap_contacts(), native);
        assert_eq!(account.dav.as_ref().unwrap().url.as_deref(), (!native).then_some("https://contacts.example.org/"));
        assert_eq!(!crate::addressbook::accounts(&cfg).is_empty(), contacts);
        assert_eq!(!crate::calendar::accounts(&cfg).is_empty(), calendars);
        assert_eq!(account.cal.as_ref().and_then(|c| c.url.as_deref()), calendars.then_some("https://calendar.example.org/"));
        assert_eq!(account.cal.as_ref().is_some_and(|c| c.mail_accounts == [account.name.as_str()]), calendars);
        std::fs::remove_dir_all(paths.config_file.parent().unwrap()).unwrap();
    }
}

#[test]
fn fastmail_jmap_service_defaults_and_consent() {
    let mut spec = Spec { name: "fm".into(), email: "test@example.org".into(),
        jmap_url: Some("https://api.fastmail.com".into()), ..Default::default() };
    spec.apply_preset(Preset::Fastmail, Some("test-client".into())).unwrap();
    let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
    let account = &cfg.accounts[0];
    assert!(account.jmap_contacts());
    assert_eq!(account.cal.as_ref().unwrap().url, thurn_net::dav::preset("fastmail.com", thurn_net::dav::Kind::Calendars));
    let signin = crate::oauth::begin(account, false, &cfg).unwrap();
    let url = reqwest::Url::parse(&signin.url).unwrap();
    let scope = url.query_pairs().find(|(k, _)| k == "scope").unwrap().1;
    assert!(scope.contains("scope:contacts") && scope.contains("scope:calendars"));
    let resources: Vec<_> = url.query_pairs().filter(|(k, _)| k == "resource").map(|(_, v)| v).collect();
    assert_eq!(resources, ["https://api.fastmail.com/jmap/session", "https://caldav.fastmail.com"]);

    spec.contacts_disabled = true;
    spec.caldav_url = None;
    let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
    assert!(crate::addressbook::accounts(&cfg).is_empty() && crate::calendar::accounts(&cfg).is_empty());
    assert!(cfg.accounts[0].jmap_contacts());
}

#[test]
fn fastmail_native_calendar_uses_jmap_resource_for_either_mail_protocol() {
    for jmap_mail in [true, false] {
        let mut spec = Spec {
            name: "fastmail".into(), email: "me@example.org".into(), jmap_calendars: true,
            jmap_url: jmap_mail.then(|| "https://api.fastmail.com".into()), ..Default::default()
        };
        spec.apply_preset(Preset::Fastmail, Some("fixture".into())).unwrap();
        spec.set_fastmail_services(false, false, true).unwrap();
        let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
        let a = &cfg.accounts[0];
        assert!(a.jmap_calendars() && a.cal.as_ref().unwrap().url.is_none());
        assert_eq!(a.jmap_base(), Some("https://api.fastmail.com"));
        let signin = crate::oauth::begin(a, false, &cfg).unwrap();
        let url = reqwest::Url::parse(&signin.url).unwrap();
        let resources: Vec<_> = url.query_pairs().filter(|(k, _)| k == "resource").map(|(_, v)| v).collect();
        assert!(resources.iter().any(|r| r == "https://api.fastmail.com/jmap/session"));
        assert!(!resources.iter().any(|r| r == "https://caldav.fastmail.com"));
        assert!(doctor_plan(&cfg).iter().any(|step| matches!(step.kind, StepKind::JmapCalendars(_))));
        let mut hybrid=a.clone();
        hybrid.tasks_enabled=Some(true);
        assert_eq!(crate::calendar::task_service(&hybrid),Some(crate::calendar::Service::CalDav));
        let signin=crate::oauth::begin(&hybrid,false,&cfg).unwrap();
        let url=reqwest::Url::parse(&signin.url).unwrap();
        for endpoint in ["https://api.fastmail.com/jmap/session","https://caldav.fastmail.com"]{
            assert!(url.query_pairs().any(|(k,v)|k=="resource" && v==endpoint));
        }
    }
}

#[test]
fn fastmail_contact_protocol_is_independent_of_incoming_mail() {
    for jmap_mail in [false, true] {
        for jmap_contacts in [false, true] {
            let mut spec = Spec { name: "fm".into(), email: "test@example.org".into(),
                jmap_url: jmap_mail.then(|| "https://api.fastmail.com".into()), ..Default::default() };
            spec.apply_preset(Preset::Fastmail, Some("fixture".into())).unwrap();
            spec.set_fastmail_services(jmap_contacts, true, true).unwrap();
            let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
            let a = &cfg.accounts[0];
            assert_eq!(a.is_jmap(), jmap_mail);
            assert_eq!(a.jmap_contacts(), jmap_contacts);
            let signin = crate::oauth::begin(a, false, &cfg).unwrap();
            let url = reqwest::Url::parse(&signin.url).unwrap();
            let has = |resource: &str| url.query_pairs().any(|(k, v)| k == "resource" && v == resource);
            assert_eq!(has("imap.fastmail.com"), !jmap_mail);
            assert_eq!(has("https://api.fastmail.com/jmap/session"), jmap_mail || jmap_contacts);
            assert_eq!(has("https://carddav.fastmail.com"), !jmap_contacts);
            assert!(has("https://caldav.fastmail.com"));
            if jmap_contacts { assert_eq!(a.jmap_base(), Some("https://api.fastmail.com")); }

            spec.set_fastmail_services(jmap_contacts, false, false).unwrap();
            let cfg = validate_text(&spec.to_toml().unwrap()).unwrap();
            assert_eq!(cfg.accounts[0].jmap_contacts(), jmap_contacts);
            assert!(crate::addressbook::accounts(&cfg).is_empty() && crate::calendar::accounts(&cfg).is_empty());
        }
    }
}

#[test]
fn fastmail_jmap_credentials_and_dav_choices() {
    let mut s = Spec { name: "fm".into(), email: "person@custom.example".into(),
        jmap_url: Some("https://api.fastmail.com".into()),
        carddav_url: Some("https://carddav.fastmail.com".into()), ..Default::default() };
    s.apply_preset(Preset::Fastmail, None).unwrap();
    let cfg = validate_text(&s.to_toml().unwrap()).unwrap();
    let a = cfg.account(cfg.account_key("fm").unwrap()).unwrap();
    assert!(a.fastmail_server() && a.is_jmap() && a.smtp.is_none());
    assert!(a.cal.is_some() && a.dav.is_some() && !a.jmap_contacts());
    assert!(matches!(a.auth, crate::config::Auth::Oauth2 { provider: crate::config::Provider::Fastmail, .. }));
    s.api_token = true;
    s.oauth = None;
    s.password_cmd = Some("get-token".into());
    let cfg = validate_text(&s.to_toml().unwrap()).unwrap();
    assert!(matches!(&cfg.accounts[0].auth, crate::config::Auth::Token { token_cmd: Some(cmd), .. } if cmd == "get-token"));
}

#[test]
fn task_only_setup_requests_only_tasks() {
    for (provider,permission) in [(Preset::Microsoft,"Tasks.ReadWrite"),(Preset::Google,"googleapis.com/auth/tasks")] {
        let mut spec = Spec {
            name:"work".into(),email:"me@example.org".into(),mail_disabled:true,tasks_enabled:Some(true),
            graph_receive:provider==Preset::Microsoft,graph_send:provider==Preset::Microsoft,
            client_secret:(provider==Preset::Google).then(||"fixture".into()),
            preset_services:Some(PresetServices{contacts:false,calendars:false}),..Default::default()
        };
        spec.apply_preset(provider,Some("client".into())).unwrap();
        let mut cfg=validate_text(&spec.to_toml().unwrap()).unwrap();
        if let crate::config::Auth::Oauth2{client_secret,client_secret_stored,..}=&mut cfg.accounts[0].auth {
            *client_secret=spec.client_secret.clone();
            *client_secret_stored=false;
        }
        assert_eq!(cfg.mail_accounts().count(),0);
        assert!(crate::addressbook::accounts(&cfg).is_empty());
        let a=&crate::calendar::accounts(&cfg)[0];
        assert!(a.tasks_enabled() && !a.calendars_enabled());
        let url=reqwest::Url::parse(&crate::oauth::begin(a,false,&cfg).unwrap().url).unwrap();
        let scope=url.query_pairs().find(|(k,_)|k=="scope").unwrap().1;
        assert!(scope.contains(permission),"{scope}");
        for s in ["Mail.","mail.google","Calendars.","Contacts.","carddav","auth/calendar"]{assert!(!scope.contains(s),"{scope}");}
    }
}
