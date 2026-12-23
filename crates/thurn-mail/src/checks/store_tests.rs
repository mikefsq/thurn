use crate::{Paths, config::Config, store::{*, test_util::*}};
use anyhow::Result;
use rusqlite::params;

#[test]
fn cached_authentication_is_refreshed_once_on_access() -> Result<()> {
    let (store, dir) = temp_store("auth-refresh");
    let folder = store.upsert_folder("a", "INBOX", Some("/"), None, true)?;
    store.insert_headers(folder, &[parse_header(1, &msg(1, "test"), None, 10, 0)])?;
    let id = store.ids_for_uids(folder, &[1])?[0];
    store.save_checks(id, &Default::default())?;
    let cfg = toml::from_str("")?;
    for version in [0, 1, 2] {
        store.test_db().execute("UPDATE checks SET auth_version=?1, level=0", [version])?;
        let report = crate::checks::cached(&store, &cfg, id, || Ok(crate::checks::Report { level: 2, ..Default::default() }))?;
        assert_eq!(report.unwrap().level, 2);
        crate::checks::cached(&store, &cfg, id, || panic!("should reuse the refreshed report"))?;
        assert_eq!(store.load_checks(id)?.unwrap().level, 2);
    }
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn graph_refreshes_old_authentication_once_on_open() -> Result<()> {
    use crate::checks::{self, Trust};
    let mut cfg: crate::config::Config = toml::from_str(r#"
            [[account]]
            name = "a"
            [[account.identity]]
            address = "me@example.org"
            [account.graph]
            receive = true
            [account.auth]
            method = "oauth2"
            provider = "microsoft"
        "#)?;
    let (mut s, dir) = temp_store("graph-checks");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true)?;
    let raw = b"Authentication-Results: mx.microsoft.com 1; spf=pass smtp.mailfrom=ledger.example;\r\n dkim=pass header.d=ledger.example;dmarc=pass action=none header.from=ledger.example;compauth=pass reason=100\r\nFrom: Alice <a@ledger.example>\r\nSubject: test\r\n\r\nhi";
    add(&mut s, f, 5, raw, SEEN);
    let id = s.ids_for_uids(f, &[5])?[0];
    s.test_db().execute("INSERT INTO checks(message,level,findings) VALUES (?1,0,'')", [id])?;
    assert_eq!(checks::trust_for(&cfg.accounts[0]), Trust::Exchange);
    let report = checks::get(&s, &cfg, &Default::default(), id, raw)?;
    assert!(report.findings.iter().any(|f| f.text.contains("DMARC pass for ledger.example")));
    assert_eq!(checks::cached(&s, &cfg, id, || panic!("unexpected refresh"))?, Some(report));
    cfg.accounts[0].trusted_auth = Some("mx.example.org".into());
    assert_eq!(checks::trust_for(&cfg.accounts[0]), Trust::Server("mx.example.org".into()));
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn check_results_are_stored_and_reused() {
    let (mut s, dir) = temp_store("checks");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    let raw = msg(5, "x");
    add(&mut s, f, 5, &raw, SEEN);
    let id = s.ids_for_uids(f, &[5]).unwrap()[0];
    assert!(s.load_checks(id).unwrap().is_none());
    let r = crate::checks::Report { level: 2, new_sender: true, findings: vec![crate::checks::finding(2, "The name says paypal".into()), crate::checks::finding(0, "verified".into())] };
    s.save_checks(id, &r).unwrap();
    assert_eq!(s.load_checks(id).unwrap(), Some(r));
    assert_eq!(s.list(&[f]).unwrap()[0].check, 2);
    // A report saved before findings carried their kind still offers Not Spam.
    let old = "2\tThe spam filter thinks this is spam (bogofilter, 0.99)\n1\tYour mail server couldn't confirm this email really came from example.org";
    s.test_db().execute("UPDATE checks SET findings=? WHERE message=?", params![old, id]).unwrap();
    let mut cached = s.load_checks(id).unwrap().unwrap();
    assert_eq!(cached.findings[0], crate::model::checks::spam_finding(Some(0.99)));
    assert_eq!(cached.findings[1].text, "Your mail server couldn't verify the sender domain example.org");
    cached.findings[0].text = "Changed display text".into();
    s.save_checks(id, &cached).unwrap();
    assert_eq!(s.load_checks(id).unwrap(), Some(cached));
    // A changed filter verdict invalidates the cached report.
    s.save_filtered(id, Some(("S", 0.99)), None).unwrap();
    assert!(s.load_checks(id).unwrap().is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn old_conflicts_are_rechecked_for_unopened_rows() -> Result<()> {
    use crate::checks;
    let (_dir, mut store, folder) = followup_store()?;
    let cfg = toml::from_str(r#"
        [[account]]
        name="a"
        [[account.identity]]
        address="me@example.org"
        [account.imap]
        host="imap.fastmail.com"
        user="me@example.org"
        [account.auth]
        method="password"
        password="unused"
    "#)?;
    let raw = b"Authentication-Results: mx.messagingengine.com; bimi=none\r\nAuthentication-Results: mx.messagingengine.com; dmarc=pass header.from=bank.example\r\nFrom: alice@bank.example\r\nSubject: test\r\n\r\nhello";
    for uid in 1..=3 {
        add(&mut store, folder, uid, raw, SEEN);
    }
    let ids = store.ids_for_uids(folder, &[1,2,3])?;
    for (id, version, finding) in [(ids[0], 2, checks::AUTH_CONFLICT), (ids[1], 3, checks::AUTH_CONFLICT), (ids[2], 2, "other")] {
        store.test_db().execute("INSERT INTO checks(message,level,findings,auth_version) VALUES (?1,2,?2,?3)",
            params![id,format!("2\t{finding}"),version])?;
    }
    assert!(store.unchecked(10)?.is_empty());
    assert_eq!(store.load_checks(ids[0])?.unwrap().level, 2);
    assert_eq!(checks::backfill(&store, &cfg, &Default::default(), 10)?, 1);
    let report = store.load_checks(ids[0])?.unwrap();
    assert!(!report.needs_dmarc_notice() && report.level < 2, "{report:?}");
    assert!(report.findings.iter().any(|f| f.text.contains("DMARC pass")));
    assert_eq!(checks::backfill(&store, &cfg, &Default::default(), 10)?, 0);
    Ok(())
}

#[test]
fn unsigned_google_mail_needs_an_identical_sent_copy_in_this_account() -> Result<()> {
    use crate::checks;
    let (_dir, mut store, folder) = followup_store()?;
    let cfg: crate::config::Config = toml::from_str(r#"
        [[account]]
        name="a"
        [[account.identity]]
        address="me@example.org"
        [account.imap]
        host="imap.gmail.com"
        user="me@example.org"
        [account.auth]
        method="password"
        password="unused"
    "#)?;
    let account = &cfg.accounts[0];
    let other = store.upsert_folder("b", "Sent", Some("/"), Some("sent"), true)?;
    let sent = store.upsert_folder("a", "Sent", Some("/"), Some("sent"), true)?;
    let raw = b"From: me@example.org\r\nMessage-ID: <test@example.org>\r\n\r\nbody";
    let parsed = mail_parser::MessageParser::default().parse_headers(&raw[..]).unwrap();
    add(&mut store, folder, 1, raw, SEEN);
    let id = store.ids_for_uids(folder, &[1])?[0];
    add(&mut store, other, 1, raw, SEEN);
    add(&mut store, sent, 1, &[&raw[..], b" changed"].concat(), SEEN);
    assert!(!checks::internal_delivery(&store, id, account, &parsed));
    add(&mut store, sent, 2, raw, SEEN);
    assert!(checks::internal_delivery(&store, id, account, &parsed));
    assert!(checks::verified_sender(&parsed, &checks::trust_for(account)).is_none());
    let fail = [b"Authentication-Results: mx.google.com; dmarc=fail\r\n".as_slice(), raw].concat();
    let parsed = mail_parser::MessageParser::default().parse_headers(&fail[..]).unwrap();
    assert!(!checks::internal_delivery(&store, id, account, &parsed));
    Ok(())
}

fn contact_store() -> Result<(Store, tempfile::TempDir, Config)> {
    let dir = tempfile::tempdir()?;
    let paths = Paths {
        config_file: dir.path().join("config.toml"),
        data_dir: dir.path().join("data"),
    };
    std::fs::write(&paths.config_file, "")?;
    Ok((
        Store::open(&paths)?,
        dir,
        Config::existing(&paths.config_file)?,
    ))
}

fn header(uid: u32, to: &str, date: i64) -> Header {
    let raw = format!("From: Sender Name <Sender@Example.org>\r\nTo: {to}\r\n\r\n");
    parse_header(uid, raw.as_bytes(), Some(date), 200, 0)
}

#[test]
fn indexed_sender_checks_match_full_history() -> Result<()> {
    let (store, _dir, cfg) = contact_store()?;
    let sent = store.upsert_folder("a", "Sent", None, Some("sent"), true)?;
    store.insert_headers(sent,&[header(1,"Alice <alice@northfield.example>, Team <team@workplace.example>, Reply <known@gmail.com>",100)])?;
    store.refresh_contacts(&cfg, false)?;
    let full = crate::checks::History::from_contacts(&store.all_contacts()?);
    for (name, from, reply) in [
        ("Alice", "new@stranger.example", None),
        ("Alice", "other@northfield.example", None),
        ("Alice", "alice@northfield.example", None),
        ("Team", "x@wokrplace.example", None),
        ("Team", "x@workp1ace.example", None),
        ("Team", "x@workplace.example.evil.org", None),
        ("Team", "x@workplace.example", Some("known@gmail.com")),
        ("Team", "x@workplace.example", Some("unknown@gmail.com")),
    ] {
        let raw = format!(
            "From: {name} <{from}>\r\n{}\r\n",
            reply
                .map(|r| format!("Reply-To: {r}\r\n"))
                .unwrap_or_default()
        );
        let relevant = store.sender_history(Some(name), from, reply)?;
        let seen = || crate::checks::Seen {
            address: Some(0),
            domain: Some(0),
        };
        let expected = crate::checks::check(
            raw.as_bytes(),
            &crate::checks::Trust::Unknown,
            &full,
            seen(),
        );
        let actual = crate::checks::check(
            raw.as_bytes(),
            &crate::checks::Trust::Unknown,
            &relevant,
            seen(),
        );
        assert_eq!(actual, expected, "{raw}");
    }
    Ok(())
}

#[test]
fn vip_alerts_check_headers_before_notifying() -> Result<()> {
    let (_dir, s, inbox) = followup_store()?;
    let mut cfg: Config = toml::from_str(r#"
        [[account]]
        name="a"
        [[account.identity]]
        address="me@example.org"
        [account.imap]
        host="imap.gmail.com"
        user="me"
        [account.auth]
        method="password"
        password="unused"
    "#)?;
    let now = jiff::Timestamp::now().as_second();
    s.set_vip("alice@example.org", true)?;
    let pass = "Authentication-Results: mx.google.com; dmarc=pass header.from=example.org\r\n";
    let fail = "Authentication-Results: mx.google.com; dmarc=fail header.from=example.org\r\n";
    let add = |uid, sender: &str, checks: &str, flags| -> Result<String> {
        let raw = format!("{checks}From: Alice <{sender}>\r\nSubject: {uid}\r\n\r\nHello");
        s.insert_headers(inbox, &[parse_header(uid, raw.as_bytes(), Some(now), raw.len() as u32, flags)])?;
        if uid != 7 { s.store_body(inbox, uid, raw.as_bytes())?; }
        Ok(raw)
    };
    let alice = "alice@example.org";
    add(1, alice, pass, 0)?;
    add(2, alice, fail, 0)?;
    add(3, alice, &format!("{pass}{fail}"), 0)?;
    add(4, alice, "", 0)?;
    add(5, "other@example.org", pass, 0)?;
    add(6, alice, pass, SEEN)?;
    let later = add(7, alice, pass, 0)?;
    let max = s.max_message_id()?;
    let alerts = crate::checks::vip_alerts(&s, &cfg, 1..=max, now, &[], &[])?;
    assert_eq!(alerts.messages.iter().map(|r| r.2.as_str()).collect::<Vec<_>>(), ["4","1"]);
    assert_eq!(alerts.pending, [max]);
    cfg.view.vip_verified = true;
    let strict = crate::checks::vip_alerts(&s, &cfg, 1..=max, now, &[], &[])?;
    assert_eq!(strict.messages.len(), 1);
    assert_eq!(strict.messages[0].2, "1");
    s.store_body(inbox, 7, later.as_bytes())?;
    let retry = crate::checks::vip_alerts(&s, &cfg, max+1..=max, now, &[], &strict.pending)?;
    assert_eq!(retry.messages[0].2, "7");
    assert!(retry.pending.is_empty());
    assert!(crate::checks::vip_alerts(&s, &cfg, 1..=max, now+10, &[], &[])?.messages.is_empty());
    Ok(())
}
