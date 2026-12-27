use super::*;
use crate::{
    calendar,
    compose::Priority,
    config::LOCAL_PIM,
    headless::Session,
    store::{self, FlagColor, Mark},
    tasks::Prefs,
};
use std::sync::{Arc, Mutex};
use thurn_mail::sharing::testing::{Bucket, mock};

#[test]
fn legacy_enrollment_never_expands_consent() -> Result<()> {
    let e: Enrollment =
        serde_json::from_str(r#"{"storage":"id","target":"key","mail":true,"tasks":true}"#)?;
    assert_eq!(e.areas(Services::ALL, true), ["mail", "tasks"]);
    assert!(!e.extra.any());
    let contacts = Services {
        mail: false,
        calendar: false,
        contacts: true,
    };
    assert!(e.areas(contacts, true).is_empty());
    let mut e = e;
    e.extra.contacts = true;
    e.extra.annotations = true;
    e.extra.calendar = true;
    e.extra.links = true;
    assert_eq!(e.areas(contacts, true), ["contacts"]);
    let calendar = Services {
        mail: false,
        calendar: true,
        contacts: false,
    };
    assert_eq!(e.areas(calendar, true), ["calendar", "tasks", "links"]);
    assert_eq!(e.areas(calendar, false), ["calendar"]);
    Ok(())
}

#[test]
fn marks_are_account_scoped_and_can_arrive_before_mail() -> Result<()> {
    let a = Session::new(1)?;
    let b = Session::new(0)?;
    let cfg = Config::existing(&a.app.paths.config_file)?;
    let mut other = cfg.clone();
    other.accounts[0].name = "peer".into();
    let folder = a.db.row(1)?.unwrap().folder_id;
    a.db.insert_headers(
        folder,
        &[store::parse_header(
            2,
            b"Subject: missing ID\r\n\r\n",
            Some(2),
            10,
            0,
        )],
    )?;
    let rows = a.db.selected_rows(&[1, 2])?;
    a.db.set_mark(&rows, Mark::Flag(Some(FlagColor::Purple)))?;
    a.db.set_mark(&rows, Mark::Priority(Some(Priority::Normal)))?;
    let source = Snapshot::read(&a.db, &cfg, "annotations", false)?;
    assert_eq!(source.values.len(), 2);
    other.accounts[0].imap.as_mut().unwrap().user = "different".into();
    let unrelated = Snapshot::read(&b.db, &other, "annotations", false)?;
    assert!(source.values.keys().all(|k| !unrelated.available(k)));
    other.accounts[0].imap.as_mut().unwrap().user = "first".into();
    let target = Snapshot::read(&b.db, &other, "annotations", false)?;
    b.db.transaction(|db| target.write(db, &source.values, None))?;
    let folder =
        b.db.upsert_folder("peer", "INBOX", None, Some("inbox"), true)?;
    b.db.insert_headers(
        folder,
        &[store::parse_header(
            1,
            b"Message-ID: <1@example.org>\r\nImportance: high\r\n\r\n",
            Some(1),
            10,
            0,
        )],
    )?;
    let row = b.db.row(1)?.unwrap();
    assert_eq!(
        (row.flags, row.flag_color, row.priority),
        (0, FlagColor::Purple, Priority::Normal)
    );
    let target = Snapshot::read(&b.db, &other, "annotations", false)?;
    target.write(&b.db, &Records::new(), None)?;
    assert_eq!(b.db.row(1)?.unwrap().priority, Priority::High);
    Ok(())
}

#[test]
fn all_areas_roundtrip_without_provider_data_or_local_ids() -> Result<()> {
    assert!(secrets::isolated());
    let a = Session::new(1)?;
    let b = Session::new(1)?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let bucket = Arc::new(Mutex::new(Bucket::default()));
    let storage = Settings {
        enabled: true,
        tasks_database: true,
        bucket: "bucket".into(),
        name: "Storage".into(),
        access_key: "EXAMPLE".into(),
        endpoint: format!("http://{}", listener.local_addr()?),
        ..Default::default()
    };
    let rt = tokio::runtime::Runtime::new()?;
    let served = bucket.clone();
    rt.spawn(
        async move { mock(tokio::net::TcpListener::from_std(listener).unwrap(), served).await },
    );
    let opts = Options {
        annotations: true,
        preferences: true,
        calendar: true,
        visibility: true,
        subscriptions: true,
        links: true,
        local_tasks: true,
        contacts: true,
        ..Default::default()
    };
    let pass = "a private passphrase";
    for s in [&a, &b] {
        Accounts::save(&s.app.paths, storage.clone(), "synthetic")?;
        enable_selected(&s.app.paths, "Storage", false, opts, pass)?;
    }
    let list = format!("local:{}", Uuid::new_v4());
    let id =
        a.db.upsert_calendar(LOCAL_PIM, &list, "Project work", "#112233", false, false)?;
    a.db.set_calendar_components(id, "VEVENT,VTODO")?;
    a.db.set_calendar_visible(id, false)?;
    let url = format!("{list}/task.ics");
    a.db.put_event(id,&url,"v1","BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:one\nSUMMARY:Secret task\nEND:VTODO\nEND:VCALENDAR")?;
    a.db.put_event(id,&format!("{list}/event.ics"),"v1","BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nUID:event\nDTSTART:20261201T100000Z\nSUMMARY:Private event\nEND:VEVENT\nEND:VCALENDAR")?;
    let book = format!("local:{}", Uuid::new_v4());
    let book_id = a.db.upsert_book(LOCAL_PIM, &book, "Family")?;
    let card_url = format!("{book}/member.vcf");
    a.db.put_card(
        book_id,
        &card_url,
        "rev",
        &thurn_ical::vcard::Card::new("contact", "Secret contact").to_string(),
    )?;
    b.db.upsert_calendar("other", "unrelated", "Other", "", true, false)?;
    let lists = calendar::calendars(&a.db)?;
    let item = calendar::task_items(&a.db, &lists)?.remove(0);
    let mut p = Prefs::load(&a.db)?;
    let tag = p.organize.insert("Home", "");
    p.organize.tags.get_mut(&tag).unwrap().order = vec![item.id()];
    p.organize.folders.insert("folder".into(), "House".into());
    p.organize.filing.insert(item.id(), "folder".into());
    let mut view = crate::tasks::views::Saved {
        name: "Weekly".into(),
        ..Default::default()
    };
    view.orders
        .insert(format!("4:{}", item.task.binding.list.id), vec![item.id()]);
    p.saved.push(view);
    p.save(&a.db)?;
    let mut stale = Prefs::load(&b.db)?;
    let row = a.db.row(1)?.unwrap();
    let source = calendar::MailSource::capture(&a.db, &row)?;
    let sharing = LinkSharing::for_message(&a.db, &a.app.cfg(), &source);
    assert!(sharing.notice(true).contains("Sync"));
    assert!(
        LinkSharing::Private { local_tasks: false }
            .notice(true)
            .contains("this device")
    );
    let no_id = calendar::MailSource::from_reference("first".into(), String::new(), 0);
    assert!(
        LinkSharing::for_message(&a.db, &a.app.cfg(), &no_id)
            .notice(false)
            .contains("this device")
    );
    let w = calendar::Workflow {
        project: true,
        flagged: true,
        source: Some(source),
        meeting: Some(calendar::MeetingDeadline {
            calendar: id,
            uid: "event".into(),
            instance: None,
            start: 100,
            timed: true,
            before: 30,
            expected: "2026-12-01".into(),
        }),
        ..Default::default()
    };
    a.db.set_state(
        LOCAL_PIM,
        &format!("task.workflow.v1.{}", item.id()),
        Some(&serde_json::to_string(&w)?),
    )?;
    a.db.set_mark(&[row], Mark::Flag(Some(FlagColor::Blue)))?;
    a.db.set_vip("vip@example.org", true)?;
    a.db.set_blocked("junk@example.org", true)?;
    a.db.set_muted(&["thread".into()], true)?;
    let path = &a.app.paths.config_file;
    let text = std::fs::read_to_string(path)?;
    std::fs::write(
        path,
        format!(
            r##"search_folders=["Research"]
{text}
[calendar]
day_start=9
day_end=17
default_minutes=30
default_alert=5
default_task_list="{}"
private_reminders=true
[[subscription]]
name="Holidays"
url="https://example.org/holidays.ics"
[[signature]]
name="Work"
text="Secret signature"
[[tag]]
name="Team"
color="#abcdef"
[[search]]
name="Important"
query="is:flagged"
"##,
            lists[0].preference_key()
        ),
    )?;
    // A single backup restores the account document and dependent records
    // without joining the live history or copying the source's SQLite IDs.
    {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            config_file: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
        };
        let db = Store::open(&paths)?;
        db.upsert_calendar("other", "unrelated", "Other", "", true, false)?;
        let bytes = crate::accounts::encrypted_snapshot(&a.app.paths, &a.db, pass)?;
        // A missing area must fail preview. A bad later record must roll back
        // previously inserted task lists and contacts and leave no config.
        let mut broken: Value = serde_json::from_slice(&secrets::open_backup(pass, &bytes)?)?;
        let areas = broken["sync"]["areas"].as_object_mut().unwrap();
        areas.remove("mail");
        let seal = |v: &Value| secrets::seal_backup(pass, &serde_json::to_vec(v).unwrap());
        assert!(crate::accounts::review_setup(&paths, &seal(&broken)?, pass).is_err());
        broken["sync"]["areas"]["mail"] = serde_json::json!({"threads": "invalid"});
        let invalid = crate::accounts::review_setup(&paths, &seal(&broken)?, pass)?;
        assert!(invalid.install(&paths, false).is_err());
        assert!(!paths.config_file.exists());
        assert!(db.cards(None)?.is_empty() && db.events(None)?.is_empty());

        let review = crate::accounts::review_setup(&paths, &bytes, pass)?;
        assert!(review.includes_sync());
        let (cfg, _) = review.install(&paths, false)?;
        assert_eq!(cfg.accounts[0].user(), "first");
        assert_eq!(cfg.signatures[0].text, "Secret signature");
        assert_eq!(cfg.subscriptions[0].name, "Holidays");
        assert!(db.is_vip("vip@example.org")? && db.is_blocked("junk@example.org")?);
        assert_eq!(db.cards(None)?.len(), 1);
        assert_eq!(db.events(None)?.len(), 1);
        let restored = calendar::visible_calendars(&db, &cfg)?;
        assert_eq!(restored.len(), 1);
        assert_ne!(restored[0].id, id);
        assert!(!restored[0].visible);
        assert_eq!(
            cfg.calendar.default_task_list,
            Some(restored[0].preference_key())
        );
        let task = calendar::task_items(&db, &restored)?.remove(0);
        assert!(task.workflow.flagged && task.workflow.source.is_some());
        assert!(selection(&db)?.is_none());
    }
    now(&a.app.paths)?;
    {
        let server = bucket.lock().unwrap();
        for (path, (_, bytes)) in &server.data {
            if path.contains("/manifests/") {
                continue;
            }
            let area = path.split('/').rev().nth(1).unwrap();
            let changes = decode(pass, area, bytes)?;
            let plain = serde_json::to_string(&changes)?;
            for forbidden in [
                "Private event",
                "password",
                "unused",
                "sender1@example.org",
                "Subject:",
                "Test 1",
            ] {
                assert!(!plain.contains(forbidden), "{area} leaked {forbidden}");
            }
            assert!(!String::from_utf8_lossy(bytes).contains("Secret"));
        }
    }
    let uploads = bucket.lock().unwrap().uploads;
    now(&b.app.paths)?;
    let cfg = Config::existing(&b.app.paths.config_file)?;
    assert_eq!(cfg.calendar.day_start, Some(9));
    assert_eq!(cfg.calendar.default_alert, Some(5));
    assert!(!cfg.calendar.private_reminders);
    assert!(cfg.tags.iter().any(|t| t.name == "Team"));
    assert_eq!(cfg.signatures[0].text, "Secret signature");
    assert_eq!(cfg.searches[0].query, "is:flagged");
    assert_eq!(cfg.subscriptions[0].name, "Holidays");
    assert!(
        b.db.is_blocked("junk@example.org")?
            && b.db.is_muted("thread")?
            && b.db.is_vip("vip@example.org")?
    );
    assert_eq!(b.db.row(1)?.unwrap().flag_color, FlagColor::Blue);
    assert_eq!(b.db.cards(None)?.len(), 1);
    let other = calendar::visible_calendars(&b.db, &cfg)?;
    assert_eq!(other.len(), 1);
    assert_ne!(other[0].id, id);
    assert!(!other[0].visible);
    assert_eq!(
        Some(other[0].preference_key()),
        cfg.calendar.default_task_list
    );
    assert_eq!(b.db.events(None)?.len(), 1);
    let copied = calendar::task_items(&b.db, &other)?.remove(0);
    assert!(copied.workflow.flagged);
    assert_eq!(
        copied.workflow.source.as_ref().unwrap().resolve(&b.db)?.id,
        1
    );
    assert!(stale.save(&b.db).is_err());
    stale.refresh_definitions(&b.db)?;
    assert_eq!(stale.organize.filing[&copied.id()], "folder");
    assert_eq!(stale.organize.tags[&tag].order, [copied.id()]);
    assert_eq!(
        stale.saved[0].orders.values().next().unwrap(),
        &[copied.id()]
    );
    // Only tasks were restored. The meeting link waits for an event-capable collection.
    assert!(copied.workflow.meeting.is_none());
    b.db.set_calendar_components(other[0].id, "VEVENT,VTODO")?;
    now(&b.app.paths)?;
    let copied = calendar::task_items(&b.db, &calendar::calendars(&b.db)?)?.remove(0);
    assert_eq!(copied.workflow.meeting.unwrap().calendar, other[0].id);
    now(&a.app.paths)?;
    assert_eq!(
        bucket.lock().unwrap().uploads,
        uploads,
        "clean sync rewrote a record"
    );
    b.db.set_vip("vip@example.org", false)?;
    b.db.set_mark(&[b.db.row(1)?.unwrap()], Mark::Flag(None))?;
    a.db.set_mark(
        &[a.db.row(1)?.unwrap()],
        Mark::Priority(Some(Priority::High)),
    )?;
    b.db.delete_event(other[0].id, &url)?;
    b.db.delete_card(b.db.books()?[0].id, &card_url)?;
    now(&b.app.paths)?;
    now(&a.app.paths)?;
    now(&b.app.paths)?;
    assert!(!a.db.is_vip("vip@example.org")?);
    assert!(a.db.cards(None)?.is_empty());
    assert_eq!(a.db.events(Some(id))?.len(), 1);
    assert!(a.db.events(Some(id))?[0].data.contains("Private event"));
    assert_eq!(b.db.row(1)?.unwrap().priority, Priority::High);
    assert_eq!(a.db.row(1)?.unwrap().flag_color, FlagColor::Orange);
    Ok(())
}

#[test]
fn bounded_batches_are_restartable_and_order_parent_changes() -> Result<()> {
    let mut log = Log::default();
    for name in ["item/1", "item/2", "list/parent", "list/deleted"] {
        log.pending.insert(name.into());
        log.heads.insert(
            name.into(),
            Revision {
                clock: 1,
                author: "author".into(),
                value: (name != "list/deleted").then(|| Value::from("x".repeat(110))),
            },
        );
    }
    assert!(log.batch("contacts", 50).is_err());
    let mut published = vec![];
    while !log.pending.is_empty() {
        let batch = log.batch("contacts", 255)?;
        assert!(serde_json::to_vec(&batch)?.len() <= 255);
        published.extend(batch.changes.keys().cloned());
        log.receive(batch.changes);
    }
    assert_eq!(
        published,
        ["list/parent", "item/1", "item/2", "list/deleted"]
    );
    Ok(())
}

fn expire(s: &Session) -> Result<()> {
    let e = enrolled(&s.db)?.unwrap();
    for area in e.areas(Services::ALL, true) {
        s.db.set_state("", &format!("{ENROLLMENT}.{}.{area}.last", e.target), None)?;
    }
    Ok(())
}
#[test]
fn clean_checks_skip_lists_and_snapshots_and_compaction_preserves_deletions() -> Result<()> {
    assert!(secrets::isolated());
    let a = Session::new(0)?;
    let b = Session::new(0)?;
    let c = Session::new(0)?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let bucket = Arc::new(Mutex::new(Bucket::default()));
    let storage = Settings {
        enabled: true,
        tasks_database: true,
        bucket: "bucket".into(),
        name: "Storage".into(),
        access_key: "EXAMPLE".into(),
        endpoint: format!("http://{}", listener.local_addr()?),
        ..Default::default()
    };
    let rt = tokio::runtime::Runtime::new()?;
    let served = bucket.clone();
    rt.spawn(
        async move { mock(tokio::net::TcpListener::from_std(listener).unwrap(), served).await },
    );
    let pass = "only a test passphrase";
    for s in [&a, &b, &c] {
        Accounts::save(&s.app.paths, storage.clone(), "synthetic")?;
        enable_selected(
            &s.app.paths,
            "Storage",
            false,
            Options {
                annotations: true,
                ..Default::default()
            },
            pass,
        )?;
    }
    a.db.set_vip("person@example.org", true)?;
    now(&a.app.paths)?;
    now(&b.app.paths)?;
    let before = bucket.lock().unwrap().listings;
    expire(&b)?;
    run(&b.app.paths, Services::ALL, false, None)?;
    let state = enrolled(&b.db)?.unwrap();
    let check: checks::Check =
        checks::read(&b.db, &checks::Check::key(&state.target, "annotations"))?;
    assert!(check.quick);
    assert_eq!(bucket.lock().unwrap().listings, before);
    assert!(bucket.lock().unwrap().conditional > 0);
    b.db.set_vip("person@example.org", false)?;
    expire(&b)?;
    run(&b.app.paths, Services::ALL, false, None)?;
    assert_eq!(bucket.lock().unwrap().listings, before);
    expire(&a)?;
    run(&a.app.paths, Services::ALL, false, None)?;
    assert!(!a.db.is_vip("person@example.org")?);
    a.db.set_muted(&["one".into()], true)?;
    now(&a.app.paths)?;
    bucket.lock().unwrap().tamper = true;
    assert!(compact(&a.app.paths, Services::ALL, None).is_err());
    assert_eq!(bucket.lock().unwrap().deletes, 0);
    bucket.lock().unwrap().tamper = false;
    compact(&a.app.paths, Services::ALL, None)?;
    assert!(bucket.lock().unwrap().deletes >= 3);
    c.db.set_vip("person@example.org", true)?;
    now(&c.app.paths)?;
    assert!(!c.db.is_vip("person@example.org")?);
    assert!(c.db.is_muted("one")?);

    // Simulate a v1 client or a crash between a batch PUT and publication
    // of the marker. The forced daily history check must still pick it up.
    let mut remote = storage.open(&a.app.paths)?;
    let key = format!("{ENROLLMENT}.{}.annotations", state.target);
    let existing: Log = checks::read(&b.db, &key)?;
    let (k, mut rev) = existing
        .heads
        .into_iter()
        .find(|(_, r)| r.value.is_none())
        .unwrap();
    rev.clock += 5;
    rev.value = Some(true.into());
    let data = secrets::seal_backup(
        pass,
        &serde_json::to_vec(&Batch {
            format: "thurn-sync-v1/annotations".into(),
            changes: Changes::from([(k, rev)]),
        })?,
    )?;
    block_on(remote.put_change(&a.app.paths, "annotations", &data))?;
    let key = checks::Check::key(&enrolled(&c.db)?.unwrap().target, "annotations");
    let mut hint: checks::Check = checks::read(&c.db, &key)?;
    hint.full -= checks::DAY;
    checks::write(&c.db, &key, &hint)?;
    expire(&c)?;
    run(&c.app.paths, Services::ALL, false, None)?;
    assert!(c.db.is_vip("person@example.org")?);
    Ok(())
}

#[test]
fn recovery_snapshots_are_opt_in_reviewed_and_independent_of_history() -> Result<()> {
    assert!(secrets::isolated());
    let a = Session::new(0)?;
    let paths = &a.app.paths;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let bucket = Arc::new(Mutex::new(Bucket::default()));
    let storage = Settings {
        enabled: true,
        bucket: "bucket".into(),
        name: "Storage".into(),
        access_key: "EXAMPLE".into(),
        endpoint: format!("http://{}", listener.local_addr()?),
        ..Default::default()
    };
    let rt = tokio::runtime::Runtime::new()?;
    let served = bucket.clone();
    rt.spawn(
        async move { mock(tokio::net::TcpListener::from_std(listener).unwrap(), served).await },
    );
    Accounts::save(paths, storage.clone(), "synthetic")?;
    let pass = "only a test passphrase";
    let mut opts = Options {
        annotations: true,
        ..Default::default()
    };
    let services = Services::ALL;
    enable_selected(paths, "Storage", false, opts, pass)?;
    a.db.set_vip("person@example.org", true)?;
    now(paths)?;
    assert!(snapshots(paths, services, None)?.is_empty());
    let events = std::cell::RefCell::new(Vec::new());
    let report = |event| events.borrow_mut().push(event);
    enable_with_progress(paths, "Storage", false, opts, pass, &report)?;
    // Old enrollments may still have the retired daily snapshot flag set.
    let mut legacy: Value = checks::read(&a.db, ENROLLMENT)?;
    legacy["extra"]["automatic"] = true.into();
    legacy["extra"]["account_backup"] = true.into();
    checks::write(&a.db, ENROLLMENT, &legacy)?;
    sync_with_progress(paths, &storage.id, services, false, &report)?;
    assert_eq!(
        events.take(),
        [
            Progress::Checking {
                area: "annotations",
                current: 1,
                total: 1
            },
            Progress::CheckingRemote,
            Progress::Syncing {
                area: "annotations",
                current: 1,
                total: 1
            },
        ]
    );
    sync_with_progress(paths, &storage.id, services, false, &report)?;
    assert_eq!(
        events.take(),
        [
            Progress::CheckingRemote,
            Progress::Syncing {
                area: "annotations",
                current: 1,
                total: 1
            }
        ]
    );
    assert!(snapshots(paths, services, None)?.is_empty());
    assert_eq!(backup(paths, services, None)?, 1);
    let names = snapshots(paths, services, None)?;
    assert_eq!(names.len(), 1);
    let name = &names[0];
    let remote = storage.open(paths)?;
    assert_eq!(block_on(remote.list_settings_backups())?, names);
    assert!(
        !String::from_utf8_lossy(&block_on(remote.settings_backup(name))?)
            .contains("person@example.org")
    );
    assert!(preview(paths, services, None, "../settings.backup").is_err());
    a.db.set_vip("person@example.org", false)?;
    now(paths)?;
    // Desktop restore stops the mail engine before replacing the profile.
    a.hold_commands();
    let original = std::fs::read_to_string(&paths.config_file)?;
    std::fs::write(
        &paths.config_file,
        original.replace("first@example.org", "changed@example.org"),
    )?;
    let review = preview(paths, services, None, name)?;
    assert!(review.detail.contains("sync records"));
    assert!(!a.db.is_vip("person@example.org")?);
    a.db.set_muted(&["new".into()], true)?;
    assert!(
        restore(paths, services, None, review)
            .unwrap_err()
            .to_string()
            .contains("changed after preview")
    );
    assert!(std::fs::read_to_string(&paths.config_file)?.contains("changed@example.org"));
    assert!(!a.db.is_vip("person@example.org")?);
    restore(paths, services, None, preview(paths, services, None, name)?)?;
    assert!(std::fs::read_to_string(&paths.config_file)?.contains("first@example.org"));
    assert!(a.db.is_vip("person@example.org")?);
    assert!(a.db.is_muted("new")?);
    run(paths, services, false, None)?;
    assert!(usage(paths, services, None)?.contains("2 records"));
    assert_eq!(backup(paths, services, None)?, 1);
    delete_snapshot(paths, services, None, name)?;
    assert_eq!(snapshots(paths, services, None)?.len(), 1);
    now(paths)?;
    now(paths)?;
    let account = block_on(remote.list_settings_backups())?;
    assert_eq!(account.len(), 1);
    let file = paths.data_dir.join("fixture.backup");
    block_on(remote.fetch_settings_backup(&file, &account[0]))?;
    let bytes = secrets::open_backup(pass, &std::fs::read(file)?)?;
    let bundle: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(bundle["storage_keys"], serde_json::json!({}));
    assert!(bundle.get("tokens").is_none() && bundle.get("secrets").is_none());
    assert!(
        crate::config::edit::validate_text(bundle["config"].as_str().unwrap())?
            .plain_passwords()
            .is_empty()
    );
    assert_eq!(bundle["version"], 5);
    assert!(bundle["sync"]["areas"]["annotations"].is_object());
    assert!(backup_status(&a.db)?.contains("Last verified backup"));
    assert_eq!(backup_with_progress(paths, services, None, &report)?, 1);
    assert_eq!(block_on(remote.list_settings_backups())?.len(), 2);
    assert_eq!(snapshots(paths, services, None)?.len(), 2);
    opts.task_details = Some(true);
    opts.links = true;
    enable_selected(paths, "Storage", false, opts, pass)?;
    assert!(status(paths)?.contains("tasks, links"));
    opts.task_details = Some(false);
    assert!(enable_selected(paths, "Storage", false, opts, pass).is_err());

    let review = review_full_setup(paths, &storage.id, pass, &|_| {})?;
    assert!(!selection(&a.db)?.unwrap().extra.profiles);
    let choices = review.choices();
    review.confirm(paths, &choices)?;
    let full = enrolled(&a.db)?.unwrap();
    assert_eq!(
        full.areas(Services::ALL, false),
        [
            "profiles",
            "mail",
            "annotations",
            "preferences",
            "contacts",
            "local-tasks",
            "subscriptions",
            "calendar",
            "visibility",
            "tasks",
            "links"
        ]
    );
    Ok(())
}

#[test]
fn review_matches_case_insensitively_and_binds_only_after_confirmation() -> Result<()> {
    let a = Session::new(1)?;
    let b = Session::new(1)?;
    let c = Session::new(1)?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let bucket = Arc::new(Mutex::new(Bucket::default()));
    let storage = Settings {
        enabled: true,
        bucket: "bucket".into(),
        name: "Storage".into(),
        access_key: "EXAMPLE".into(),
        endpoint: format!("http://{}", listener.local_addr()?),
        ..Settings::default()
    };
    let rt = tokio::runtime::Runtime::new()?;
    let served = bucket.clone();
    rt.spawn(
        async move { mock(tokio::net::TcpListener::from_std(listener).unwrap(), served).await },
    );
    let pass = "private test phrase";
    let opts = Options {
        annotations: true,
        ..Default::default()
    };
    for (s, label, user) in [
        (&a, "Office", "FiRsT"),
        (&b, "Work", "first"),
        (&c, "Personal", "alias"),
    ] {
        let paths = &s.app.paths;
        Accounts::save(paths, storage.clone(), "synthetic")?;
        let text = std::fs::read_to_string(&paths.config_file)?
            .replace("user = \"first\"", &format!("user = \"{user}\""))
            .replace(
                "[[account]]",
                &format!("[[account]]\ndisplay_name = \"{label}\""),
            );
        std::fs::write(&paths.config_file, text)?;
    }
    let review = |s: &Session| review_enable(&s.app.paths, "Storage", false, opts, pass, &|_| {});
    let initial = review(&a)?;
    assert!(!initial.joining());
    let choices = initial.choices();
    initial.confirm(&a.app.paths, &choices)?;
    // Simulate an enrolled older client whose scope was based on the exact spelling.
    let key = format!(
        "{ENROLLMENT}.{}.bindings",
        profile_target(&storage, &a.app.paths, DEFAULT_PROFILE)?
    );
    a.db.set_state("", &key, None)?;
    a.db.set_mark(
        &a.db.selected_rows(&[1])?,
        Mark::Flag(Some(FlagColor::Purple)),
    )?;
    let old = Snapshot::read(
        &a.db,
        &Config::existing(&a.app.paths.config_file)?,
        "annotations",
        false,
    )?;
    let old_scope = store::sha_hex(&serde_json::to_vec(&("imap://127.0.0.1:1", "FiRsT"))?);
    assert!(old.values.keys().any(|k| k.contains(&old_scope)));
    now(&a.app.paths)?;
    let before = bucket.lock().unwrap().data.clone();
    // A device with only old logs still has to confirm. A new directory
    // appearing while the review is open requires the matches to be reviewed again.
    bucket
        .lock()
        .unwrap()
        .data
        .retain(|k, _| !k.contains("/manifests/"));
    let older = review(&b)?;
    assert!(older.joining() && older.legacy);
    let choices = older.choices();
    bucket.lock().unwrap().data = before.clone();
    assert!(older.confirm(&b.app.paths, &choices).is_err());
    assert!(selection(&b.db)?.is_none());
    assert!(
        before
            .values()
            .all(|(_, bytes)| !String::from_utf8_lossy(bytes).contains("Office"))
    );
    let peer = review(&b)?;
    assert!(peer.joining() && !peer.legacy);
    assert_eq!(peer.areas, ["annotations"]);
    assert!(peer.rows[0].account.contains("Work"));
    assert!(peer.rows[0].choices[peer.rows[0].selected].contains("Office"));
    assert!(peer.unmatched(&peer.choices())?.is_empty());
    drop(peer);
    assert!(selection(&b.db)?.is_none());
    assert!(
        secrets::lookup(
            KEY_KIND,
            &profile_target(&storage, &b.app.paths, DEFAULT_PROFILE)?
        )?
        .is_none()
    );
    assert_eq!(bucket.lock().unwrap().data, before);
    let peer = review(&b)?;
    let choices = peer.choices();
    peer.confirm(&b.app.paths, &choices)?;
    now(&b.app.paths)?;
    assert_eq!(b.db.row(1)?.unwrap().flag_color, FlagColor::Purple);
    let peer = review(&c)?;
    assert_eq!(peer.unmatched(&peer.choices())?.len(), 1);
    let other = peer.rows[0]
        .choices
        .iter()
        .position(|s| s.contains("Office") || s.contains("Work"))
        .unwrap();
    peer.confirm(&c.app.paths, &[other])?;
    now(&c.app.paths)?;
    assert_eq!(c.db.row(1)?.unwrap().flag_color, FlagColor::Purple);
    disable(&c.app.paths)?;
    let peer = review(&c)?;
    assert_eq!(peer.rows[0].status, "Saved choice");
    assert!(peer.unmatched(&peer.choices())?.is_empty());
    std::fs::write(&c.app.paths.config_file, "")?;
    assert!(peer.confirm(&c.app.paths, &[0]).is_err());
    assert!(selection(&c.db)?.is_none());
    Ok(())
}

#[test]
fn live_accounts_bootstrap_and_propagate_edits_and_deletions() -> Result<()> {
    let source = Session::new(0)?;
    let phone = Session::new(0)?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let storage = Settings {
        enabled: true,
        name: "Storage".into(),
        bucket: "bucket".into(),
        access_key: "EXAMPLE".into(),
        endpoint: format!("http://{}", listener.local_addr()?),
        ..Default::default()
    };
    let bucket = Arc::new(Mutex::new(Bucket::default()));
    let served = bucket.clone();
    let rt = tokio::runtime::Runtime::new()?;
    rt.spawn(
        async move { mock(tokio::net::TcpListener::from_std(listener).unwrap(), served).await },
    );
    let src = &source.app.paths;
    let dst = &phone.app.paths;
    Accounts::save(src, storage.clone(), "source-key")?;
    Accounts::save(dst, storage.clone(), "phone-key")?;
    let file = std::fs::read(Settings::file(dst))?;
    let pass = "profiles test password";
    let opts = Options {
        profiles: true,
        annotations: true,
        calendar: true,
        ..Default::default()
    };
    let mut text = std::fs::read_to_string(&src.config_file)?.replace(
        "name = \"first\"",
        "id = \"desktop-id\"\ndisplay_name = \"Work\"\n[account.sync]\nbodies = \"7d\"",
    );
    text.push_str(
        r#"
[[account]]
id="paused"
display_name="Home"
enabled=false
mail_enabled=false
identity=[{address="home@example.org"}]
jmap={url="https://api.example.org",user="home"}
auth={method="token",token_cmd="NEVER_EXPORT"}
[[dav]]
name="dav-home"
kind="caldav"
user="cal"
url="https://cal.example.org/"
mail_accounts=["desktop-id"]
password="NEVER_EXPORT"
"#,
    );
    std::fs::write(&src.config_file, &text)?;
    std::fs::write(&dst.config_file, "[view]\nnotify=false\n")?;
    enable_selected(src, "Storage", false, opts, pass)?;
    now(src)?;
    let start = || review_enable(dst, "Storage", false, opts, pass, &|_| {});
    let review = start()?;
    assert_eq!(review.account_plan().len(), 3);
    assert!(
        review
            .account_plan()
            .iter()
            .any(|account| account.paused && account.title == "Home")
    );
    assert!(review.rows.iter().all(|r| r.status == "Matched"));
    assert!(review.joining());
    assert!(Config::existing(&dst.config_file)?.accounts.is_empty());
    let choices = review.choices();
    review.confirm(dst, &choices)?;
    now(dst)?;
    let cfg = Config::existing(&dst.config_file)?;
    assert_eq!(cfg.accounts.len(), 2);
    assert_eq!(cfg.dav.len(), 1);
    assert!(
        cfg.accounts
            .iter()
            .any(|a| a.label() == "Home" && !a.enabled)
    );
    let work = cfg.accounts.iter().find(|a| a.label() == "Work").unwrap();
    assert_ne!(work.name, "desktop-id");
    assert_eq!(
        cfg.dav[0].mail_accounts.as_ref().unwrap(),
        std::slice::from_ref(&work.name)
    );
    assert_eq!(work.sync, Default::default());
    assert!(!std::fs::read_to_string(&dst.config_file)?.contains("NEVER_EXPORT"));
    assert!(cfg.plain_passwords().is_empty());
    let id = work.name.clone();
    let before = bucket.lock().unwrap().data.clone();
    now(dst)?;
    assert_eq!(bucket.lock().unwrap().data, before);
    text = text.replace("\"Work\"", "\"Projects\"");
    text.push_str(
        r#"
[[dav]]
name="contacts"
kind="carddav"
user="alice"
url="https://contacts.example.org/"
"#,
    );
    std::fs::write(&src.config_file, &text)?;
    now(src)?;
    now(dst)?;
    let cfg = Config::existing(&dst.config_file)?;
    assert_eq!(cfg.account(&id)?.label(), "Projects");
    assert_eq!(cfg.dav.len(), 2);
    assert_eq!(std::fs::read(Settings::file(dst))?, file);
    assert_eq!(&**storage.secret(dst)?, "phone-key");
    assert!(!cfg.view.notify);
    assert!(
        bucket
            .lock()
            .unwrap()
            .data
            .values()
            .all(|(_, bytes)| !String::from_utf8_lossy(bytes).contains("Projects"))
    );
    // Propagate identity and folder edits, keeping the receiving device's
    // credentials and service choices even after unrelated account updates.
    let mut phone: toml::Table = toml::from_str(&std::fs::read_to_string(&dst.config_file)?)?;
    let row = phone["account"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|a| a["id"].as_str() == Some(&id))
        .unwrap()
        .as_table_mut()
        .unwrap();
    row.insert("mail_enabled".into(), false.into());
    row.insert("sync".into(), toml::from_str::<toml::Value>("bodies='3d'")?);
    row.get_mut("auth")
        .unwrap()
        .as_table_mut()
        .unwrap()
        .insert("password_cmd".into(), "phone-only".into());
    std::fs::write(&dst.config_file, toml::to_string(&phone)?)?;
    let mut desktop: toml::Table = toml::from_str(&text)?;
    let row = desktop["account"][0].as_table_mut().unwrap();
    row.get_mut("identity").unwrap()[0]
        .as_table_mut()
        .unwrap()
        .insert("name".into(), "New sender".into());
    row.insert(
        "folders".into(),
        toml::from_str::<toml::Value>("sent='Sent items'")?,
    );
    std::fs::write(&src.config_file, toml::to_string(&desktop)?)?;
    now(src)?;
    now(dst)?;
    let local_text = std::fs::read_to_string(&dst.config_file)?;
    let cfg = Config::existing(&dst.config_file)?;
    let a = cfg.account(&id)?;
    assert_eq!(a.identities[0].name.as_deref(), Some("New sender"));
    assert_eq!(a.folders.sent.as_deref(), Some("Sent items"));
    assert!(!a.mail_enabled && local_text.contains("phone-only") && local_text.contains("3d"));
    now(src)?;
    assert!(
        Config::existing(&src.config_file)?
            .account("desktop-id")?
            .mail_enabled
    );
    let text = crate::config::edit::without_account_text(
        &std::fs::read_to_string(&src.config_file)?,
        "desktop-id",
    )?;
    let text = crate::config::edit::without_account_text(&text, "contacts")?;
    std::fs::write(&src.config_file, text)?;
    now(src)?;
    now(dst)?;
    let cfg = Config::existing(&dst.config_file)?;
    assert_eq!(cfg.accounts.len(), 1);
    assert_eq!(cfg.dav.len(), 1);
    assert!(cfg.account(&id).is_err());
    assert!(cfg.dav[0].mail_accounts.as_ref().unwrap().is_empty());
    now(dst)?;
    now(src)?;
    assert_eq!(Config::existing(&src.config_file)?.accounts.len(), 1);
    Ok(())
}

#[test]
fn named_profiles_isolate_accounts_backups_and_passphrases() -> Result<()> {
    let a = Session::new(0)?;
    let b = Session::new(0)?;
    let c = Session::new(0)?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let storage = Settings {
        enabled: true,
        name: "Storage".into(),
        bucket: "bucket".into(),
        access_key: "EXAMPLE".into(),
        endpoint: format!("http://{}", listener.local_addr()?),
        ..Default::default()
    };
    let bucket = Arc::new(Mutex::new(Bucket::default()));
    let server = bucket.clone();
    let rt = tokio::runtime::Runtime::new()?;
    rt.spawn(
        async move { mock(tokio::net::TcpListener::from_std(listener).unwrap(), server).await },
    );
    for session in [&a, &b, &c] {
        Accounts::save(&session.app.paths, storage.clone(), "fixture")?;
    }
    for invalid in ["", "../escape", "work/project", " work", "work.", "\n"] {
        assert!(validate_profile(invalid).is_err());
    }
    let (a, b, c) = (&a.app.paths, &b.app.paths, &c.app.paths);
    std::fs::write(&b.config_file, "[view]\nnotify=false\n")?;
    std::fs::write(&c.config_file, "[view]\nnotify=false\n")?;
    let pass = "a work passphrase";
    let other = "another private passphrase";
    let join = |p: &Paths, name: &str, key: &str| -> Result<()> {
        let review = review_profile(p, "Storage", name, key, &|_| {})?;
        let choices = review.choices();
        review.confirm(p, &choices)?;
        now(p)?;
        Ok(())
    };
    set_profile_name(a, &storage.id, "Work")?;
    assert_eq!(storage_profile(a, "Storage")?, "Work");
    assert!(list_profiles(a, "Storage")?.is_empty());
    assert!(set_profile_name(a, "Storage", "../other").is_err());
    assert!(choose_profile(b, "Storage", "Work", ProfileChoice::Existing(pass)).is_err());
    bucket.lock().unwrap().fail_upload = true;
    assert!(choose_profile(b, "Storage", "Work", ProfileChoice::Create(pass)).is_err());
    assert_eq!(storage_profile(b, "Storage")?, DEFAULT_PROFILE);
    let target = profile_target(&storage, a, "Work")?;
    assert!(review_saved_profile(a, "Storage", "Work", &|_| {})?.is_none());
    assert!(choose_profile(a, "Storage", "Work", ProfileChoice::Create("short")).is_err());
    secrets::fail_next_write();
    assert!(choose_profile(a, "Storage", "Work", ProfileChoice::Create(pass)).is_err());
    assert!(list_profiles(a, "Storage")?.is_empty());
    choose_profile(a, "Storage", "Work", ProfileChoice::Create(pass))?;
    assert_eq!(secrets::lookup(KEY_KIND, &target)?.as_deref(), Some(pass));
    assert!(choose_profile(b, "Storage", "Work", ProfileChoice::Existing(other)).is_err());
    assert!(review_profile(c, "Storage", "Work", other, &|_| {}).is_err());
    assert!(secrets::lookup(KEY_KIND, &profile_target(&storage, b, "Work")?)?.is_none());
    assert_eq!(list_profiles(b, "Storage")?, ["Work"]);
    assert!(choose_profile(b, "Storage", "Work", ProfileChoice::Create(pass)).is_err());
    assert_eq!(storage_profile(b, "Storage")?, DEFAULT_PROFILE);
    choose_profile(b, "Storage", "Work", ProfileChoice::Existing(pass))?;
    assert_eq!(storage_profile(b, "Storage")?, "Work");
    assert!(selection(&Store::open(b)?)?.is_none());
    assert_eq!(bucket.lock().unwrap().data.len(), 1);
    let setup = review_saved_profile(a, "Storage", "Work", &|_| {})?.unwrap();
    let choices = setup.choices();
    setup.confirm(a, &choices)?;
    now(a)?;
    assert!(set_profile_name(a, "Storage", "Other").is_err());
    assert!(choose_profile(a, "Storage", "Other", ProfileChoice::Create(pass)).is_err());
    assert_eq!(storage_profile(a, "Storage")?, "Work");
    backup(a, Services::ALL, None)?;
    join(b, "Personal Mail", other)?;
    assert!(Config::existing(&b.config_file)?.accounts.is_empty());
    assert!(snapshots(b, Services::ALL, None)?.is_empty());
    assert_eq!(list_profiles(c, "Storage")?, ["Personal Mail", "Work"]);
    assert!(review_profile(c, "Storage", "Work", other, &|_| {}).is_err());
    assert!(review_profile(b, "Storage", "Work", pass, &|_| {}).is_err());
    join(c, "Work", pass)?;
    assert_eq!(Config::existing(&c.config_file)?.accounts.len(), 1);
    assert_eq!(snapshots(c, Services::ALL, None)?.len(), 1);
    assert!(status(c)?.contains("Work"));
    disable(b)?;
    assert_eq!(storage_profile(b, "Storage")?, "Personal Mail");
    assert!(review_saved_profile(b, "Storage", "Personal Mail", &|_| {})?.is_some());
    assert!(choose_profile(b, "Storage", "Work", ProfileChoice::Existing(other)).is_err());
    assert_eq!(storage_profile(b, "Storage")?, "Personal Mail");
    assert_eq!(
        secrets::lookup(KEY_KIND, &profile_target(&storage, b, "Work")?)?.as_deref(),
        Some(pass)
    );
    let db = Store::open(b)?;
    let backups = || {
        let remote = storage
            .open(b)?
            .with_profile(&storage_profile(b, "Storage")?)?;
        block_on(remote.list_settings_backups())
    };
    assert!(backups()?.is_empty());
    choose_profile(b, &storage.id, "Work", ProfileChoice::Existing(pass))?;
    assert_eq!(backups()?.len(), 1);
    assert!(selection(&db)?.is_none());
    Ok(())
}
