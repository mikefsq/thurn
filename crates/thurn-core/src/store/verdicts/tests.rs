use crate::store::{*, test_util::*};

#[test]
fn malware_search_tracks_rescans_and_new_copies() {
    let (mut store, dir) = temp_store("duplicate-verdict");
    let f = store.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let raw = msg(1, "meeting");
    add(&mut store, f, 1, &raw, 0);
    let id = store.search("meeting", None, 10).unwrap()[0].id;
    store.record_malware_scan(id, &digest(&raw), Some("test")).unwrap();
    store.db.execute_batch("ALTER TABLE malware_scans DROP COLUMN detections").unwrap();
    initialize_schema(&mut store.db).unwrap();
    assert!(store.malware_detections(id, None).unwrap().is_empty());
    assert_eq!(store.malware_scan(&digest(&raw)).unwrap(), Some(Some("test".into())));
    add(&mut store, f, 2, &raw, 0);
    let hits = store.search("is:virus", None, 10).unwrap();
    assert_eq!(hits.len(), 2);
    for row in hits {
        assert_eq!(store.filtered(row.id).unwrap().unwrap().2.as_deref(), Some("test"));
    }
    store.record_malware_scan(id, &digest(&raw), None).unwrap();
    assert!(store.search("is:virus", None, 10).unwrap().is_empty());
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn spam_queries_skip_history_but_honor_explicit_corrections() -> Result<()> {
    let (mut s, dir) = temp_store("spam-window");
    let inbox = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    let junk = s.upsert_folder("a", "Spam", None, Some("junk"), true)?;
    let other = s.upsert_folder("b", "INBOX", None, Some("inbox"), true)?;
    // Old local mail and recent headers must cost no work on each poll.
    s.db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<3000)
             INSERT INTO messages(folder_id,uid,date,received,sender,recipients,subject,size,body_state)
             SELECT ?1,i,0,i%2*200,'','','',1,1-i%2 FROM n", [inbox])?;
    let insert = |folder: i64, received: i64, state: i64, digest: &str| -> Result<i64> {
        s.db.execute(
            "INSERT INTO messages(folder_id,uid,date,received,sender,recipients,subject,size,flags,
                                      body_state,sha256,partial_sha256)
                 VALUES(?1,3000+?2,0,?2,'','','',1,1,?3,
                        CASE WHEN ?3=1 THEN ?4 END, CASE WHEN ?3=3 THEN ?4 END)",
            params![folder, received, state, digest])?;
        Ok(s.db.last_insert_rowid())
    };
    let old = insert(inbox, 10, 3, "partial")?;
    insert(other, 10, 3, "partial")?;
    let ham = insert(inbox, 100, 1, "read")?;
    let spam = insert(junk, 101, 1, "junk")?;
    let corrected = insert(junk, 102, 1, "corrected")?;
    s.db.execute_batch(
        "INSERT INTO spam_feedback(account,digest,spam,trained) VALUES
                ('a','partial',1,NULL), ('a','corrected',0,1)")?;
    s.save_filtered(ham, Some(("H", 0.0)), None)?;

    // Bound SQLite VM work instead of asserting a particular query plan.
    s.db.progress_handler(5000, Some(|| true))?;
    assert_eq!(s.unfiltered(100, 10)?, [(corrected, false), (spam, false)]);
    let pending = s.to_train(100, 10)?;
    assert_eq!(pending, [(corrected, false, Some(true)), (spam, true, None),
                         (ham, false, None), (old, true, None)]);
    assert_eq!(s.to_train(100, 2)?, pending[..2]);
    s.db.execute("UPDATE spam_feedback SET trained=spam", [])?;
    assert_eq!(s.to_train(100, 10)?, pending[1..3]);
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[cfg(unix)]
#[test]
#[ignore = "subprocess for spam training tests"]
fn train_in_child() -> Result<()> {
    let dir = PathBuf::from(std::env::var_os("THURN_TRAIN_TEST").unwrap());
    let s = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
    assert!(!s.mark_spam_verdict(1, true, &crate::filters::Filters::stub(&dir))?);
    Ok(())
}

#[cfg(unix)]
fn training_processes(crash: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (mut s, dir) = temp_store(if crash { "trainer-crash" } else { "trainers" });
    let f = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    add(&mut s, f, 1, &msg(1, "train"), SEEN);
    drop(s);
    let exe = dir.join("stub");
    std::fs::write(&exe, r#"#!/bin/sh
echo "$3" >> "$0.calls"
sleep 0.3
"#)?;
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["--ignored", "--exact", "store::verdicts::tests::train_in_child"]).env("THURN_TRAIN_TEST", &dir);
    if crash {
        assert_eq!(cmd.env("THURN_TEST_CRASH_AT","spam-trained").status()?.code(), Some(86));
    } else {
        let mut first = cmd.spawn()?;
        let mut second = cmd.spawn()?;
        assert!(first.wait()?.success());
        assert!(second.wait()?.success());
    }
    let s = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
    assert_eq!(s.filtered(1)?.unwrap().0.as_deref(), Some("S"));
    assert!(s.to_train(0, 10)?.is_empty());
    assert_eq!(std::fs::read_to_string(dir.join("stub.calls"))?, "-s\n");
    let claims = s.db.execute("UPDATE spam_training SET claimed=unixepoch()-3601 WHERE owner IS NOT NULL", [])?;
    assert_eq!(claims, usize::from(crash));
    if crash {
        assert_eq!(s.to_train(0, 10)?, [(1, true, None)]);
        assert!(!s.train_message(1, true, &crate::filters::Filters::stub(&dir))?);
        assert_eq!(std::fs::read_to_string(dir.join("stub.calls"))?, "-s\n-s\n");
        assert!(s.to_train(0, 10)?.is_empty());
    }
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn two_processes_one_message() -> Result<()> { training_processes(false) }

#[cfg(unix)]
#[test]
fn failure_after_training_before_ack() -> Result<()> { training_processes(true) }

#[cfg(unix)]
#[test]
fn training_releases_writer() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (mut s, dir) = temp_store("training-lock");
    let f = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    add(&mut s, f, 1, &msg(1, "train"), SEEN);
    let id = s.ids_for_uids(f, &[1])?[0];
    let exe = dir.join("stub");
    std::fs::write(&exe, r#"#!/bin/sh
cd "$(dirname "$0")"
echo "$@" >> calls
sleep 0.35
"#)?;
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))?;
    let other = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
    let log = dir.join("calls");
    let filters = crate::filters::Filters::stub(&dir);
    let worker = std::thread::spawn(move || -> Result<()> {
        other.db.busy_timeout(std::time::Duration::ZERO)?;
        for _ in 0..200 {
            if log.exists() {
                other.db.execute_batch("BEGIN IMMEDIATE; COMMIT")?;
                other.mark_spam_verdict(id, true, &filters)?;
                return other.record_spam_verdict(id, false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        anyhow::bail!("trainer never started")
    });
    let start = std::time::Instant::now();
    s.mark_spam_verdict(id, true, &crate::filters::Filters::stub(&dir))?;
    eprintln!("mark_spam_verdict took {:?}",start.elapsed());
    worker.join().unwrap()?;
    assert_eq!(std::fs::read_to_string(dir.join("calls"))?.lines().count(), 1);
    assert_eq!(s.to_train(0, 10)?, [(id, false, Some(true))]);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn training_failure_retains_verdict_and_backs_off() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (mut s, dir) = temp_store("training-failure");
    let f = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    add(&mut s, f, 1, &msg(1, "spam"), SEEN);
    let id = s.ids_for_uids(f, &[1])?[0];
    let filters = crate::filters::Filters::stub(&dir);
    assert!(s.mark_spam_verdict(id, true, &filters)?);
    assert_eq!(s.filtered(id)?.unwrap().0.as_deref(), Some("S"));
    assert!(s.to_train(0, 10)?.is_empty());
    s.db.execute("UPDATE spam_training SET retry_at=0,claimed=unixepoch()-3601", [])?;
    assert_eq!(s.to_train(0, 10)?, [(id,true,None)]);
    std::fs::write(dir.join("stub"), "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(dir.join("stub"), std::fs::Permissions::from_mode(0o700))?;
    assert!(!s.train_message(id,true,&filters)?);
    s.record_spam_verdict(id,false)?;
    assert_eq!(s.to_train(0,10)?, [(id,false,Some(true))]);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn correcting_spam_clears_the_verdict_and_preserves_virus_findings() {
    let (mut s, dir) = temp_store("not-spam");
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let cfg = crate::config::Config::load_for_setup(&paths.config_file).unwrap();
    let filters = crate::filters::Filters::detect(&cfg, &paths);
    let folder = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    add(&mut s, folder, 1, &msg(1, "correct me"), SEEN);
    let id = s.ids_for_uids(folder, &[1]).unwrap()[0];
    s.save_filtered(id, Some(("S", 1.0)), Some("fixture")).unwrap();
    s.mark_spam_verdict(id, false, &filters).unwrap();
    s.mark_spam_verdict(id, false, &filters).unwrap();
    assert_eq!(s.filtered(id).unwrap(), Some((Some("H".into()), None, Some("fixture".into()))));
    assert!(s.search("is:spam", None, 10).unwrap().is_empty());
    s.mark_spam_verdict(id, true, &filters).unwrap();
    let junk = s.upsert_folder("a", "Spam", Some("/"), Some("junk"), true).unwrap();
    add(&mut s, junk, 2, &msg(1, "correct me"), SEEN);
    let copy = s.ids_for_uids(junk, &[2]).unwrap()[0];
    s.save_filtered(copy, Some(("H", 0.0)), None).unwrap();
    assert_eq!(s.filtered(copy).unwrap().unwrap().0.as_deref(), Some("S"));
    let pending = s.to_train(i64::MAX, 10).unwrap();
    if filters.can_train() {
        assert!(pending.is_empty());
    } else {
        assert!(pending.iter().any(|&(msg, spam, _)| msg == copy && spam));
    }
    s.mark_spam_verdict(copy, false, &filters).unwrap();
    s.save_filtered(id, Some(("S", 1.0)), None).unwrap();
    assert!(s.search("is:spam", None, 10).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cached_authentication_is_refreshed_once_on_access() -> Result<()> {
    let (store, dir) = temp_store("auth-refresh");
    let folder = store.upsert_folder("a", "INBOX", Some("/"), None, true)?;
    store.insert_headers(folder, &[parse_header(1, &msg(1, "test"), None, 10, 0)])?;
    let id = store.ids_for_uids(folder, &[1])?[0];
    store.save_checks(id, &Default::default())?;
    let cfg = toml::from_str("")?;
    for version in [0, 1, 2] {
        store.db.execute("UPDATE checks SET auth_version=?1, level=0", [version])?;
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
fn pending_checks_follow_body_state_verdicts_and_deletion() -> Result<()> {
    let (mut s, dir) = temp_store("pending-checks");
    let folder = s.upsert_folder("a", "INBOX", Some("/"), None, true)?;
    let ids = |s: &Store, limit| -> Result<Vec<i64>> {
        Ok(s.unchecked(limit)?.into_iter().map(|(id, _, _)| id).collect())
    };
    let mut messages = Vec::new();
    for uid in 1..=3 {
        let raw = msg(uid, "test");
        s.insert_headers(folder, &[parse_header(uid, &raw, None, 10, 0)])?;
        messages.push(s.ids_for_uids(folder, &[uid])?[0]);
    }
    let (one, two, three) = (messages[0], messages[1], messages[2]);
    assert!(ids(&s, 10)?.is_empty());
    s.store_body(folder, 1, &msg(1, "test"))?;
    s.store_partial(folder, 2, &msg(2, "test"))?;
    s.db.execute("UPDATE messages SET date=200 WHERE id=?1", [one])?;
    s.db.execute("UPDATE messages SET date=300 WHERE id=?1", [two])?;
    assert_eq!(ids(&s, 1)?, vec![two]);
    s.save_checks(two, &Default::default())?;
    s.store_body(folder, 2, &msg(2, "test"))?;
    assert_eq!(ids(&s, 10)?, vec![one]);
    // Upgrade a pre-queue index containing cached, checked, and header-only mail.
    s.db.execute_batch("DROP TRIGGER pending_checks_insert; DROP TRIGGER pending_checks_change;
            DROP TRIGGER pending_checks_done; DROP TRIGGER pending_checks_invalidate;
            DROP TABLE pending_checks; DELETE FROM migrations WHERE name='seed-pending-checks'")?;
    initialize_schema(&mut s.db)?;
    assert_eq!(ids(&s, 10)?, vec![one]);
    s.save_filtered(two, Some(("H", 0.01)), None)?;
    initialize_schema(&mut s.db)?;
    assert_eq!(ids(&s, 10)?, vec![two, one]);
    s.db.execute("UPDATE messages SET body_state=0 WHERE id=?1", [two])?;
    s.save_checks(one, &Default::default())?;
    s.save_checks(one, &Default::default())?;
    assert!(ids(&s, 10)?.is_empty());
    s.store_body(folder, 3, &msg(3, "test"))?;
    assert_eq!(ids(&s, 10)?, vec![three]);
    s.db.execute("DELETE FROM folders WHERE id=?1", [folder])?;
    assert_eq!(s.db.query_row("SELECT count(*) FROM pending_checks", [], |r| r.get::<_, i64>(0))?, 0);
    drop(s);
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
    s.db.execute("INSERT INTO checks(message,level,findings) VALUES (?1,0,'')", [id])?;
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
    s.db.execute("UPDATE checks SET findings=? WHERE message=?", params![old, id]).unwrap();
    let mut cached = s.load_checks(id).unwrap().unwrap();
    assert_eq!(cached.findings[0], crate::filters::spam_finding(Some(0.99)));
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
        store.db.execute("INSERT INTO checks(message,level,findings,auth_version) VALUES (?1,2,?2,?3)",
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
