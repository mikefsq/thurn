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
    let w = calendar::Workflow {
        project: true,
        flagged: true,
        source: Some(calendar::MailSource::capture(&a.db, &row)?),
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
    opts.automatic = true;
    let events = std::cell::RefCell::new(Vec::new());
    let report = |event| events.borrow_mut().push(event);
    enable_with_progress(paths, "Storage", false, opts, pass, &report)?;
    sync_with_progress(paths, &storage.id, services, false, &report)?;
    assert_eq!(
        events.take(),
        [
            Progress::Checking {
                area: "annotations",
                current: 1,
                total: 1
            },
            Progress::Backup {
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
    let key = format!(
        "{ENROLLMENT}.{}.annotations.backup",
        enrolled(&a.db)?.unwrap().target
    );
    let mut saved: Value = checks::read(&a.db, &key)?;
    saved["checked"] = 0.into();
    checks::write(&a.db, &key, &saved)?;
    now(paths)?;
    let names = snapshots(paths, services, None)?;
    assert_eq!(names.len(), 1);
    let name = &names[0];
    let remote = storage.open(paths)?;
    assert!(block_on(remote.list_settings_backups())?.is_empty());
    assert!(
        !String::from_utf8_lossy(&block_on(remote.snapshot(name))?).contains("person@example.org")
    );
    assert!(preview(paths, services, None, "../settings.backup").is_err());
    a.db.set_vip("person@example.org", false)?;
    now(paths)?;
    let review = preview(paths, services, None, name)?;
    assert_eq!(review.changes, 1);
    assert!(!a.db.is_vip("person@example.org")?);
    a.db.set_muted(&["new".into()], true)?;
    assert!(restore(paths, services, None, review).is_err());
    restore(paths, services, None, preview(paths, services, None, name)?)?;
    assert!(a.db.is_vip("person@example.org")?);
    assert!(a.db.is_muted("new")?);
    run(paths, services, false, None)?;
    assert!(usage(paths, services, None)?.contains("2 records"));
    assert_eq!(backup(paths, services, None)?, 1);
    delete_snapshot(paths, services, None, name)?;
    assert_eq!(snapshots(paths, services, None)?.len(), 1);
    assert!(set_daily(paths, "unrelated", true, true).is_err());
    set_daily(paths, &storage.id, true, true)?;
    let selected = selection(&a.db)?.unwrap();
    assert!(
        selected.extra.automatic && selected.extra.account_backup && selected.extra.annotations
    );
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
    assert!(backup_status(&a.db, services, false)?.contains("Account settings backed up"));
    set_daily(paths, &storage.id, true, false)?;
    assert!(!selection(&a.db)?.unwrap().extra.account_backup);
    assert_eq!(
        backup_with_progress(paths, services, None, BackupScope::Both, &report)?,
        2
    );
    assert_eq!(block_on(remote.list_settings_backups())?.len(), 2);
    assert_eq!(snapshots(paths, services, None)?.len(), 2);
    opts.task_details = Some(true);
    opts.links = true;
    enable_selected(paths, "Storage", false, opts, pass)?;
    assert!(status(paths)?.contains("tasks, links"));
    opts.task_details = Some(false);
    assert!(enable_selected(paths, "Storage", false, opts, pass).is_err());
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
    let key = format!("{ENROLLMENT}.{}.bindings", storage.key(&a.app.paths));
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
    assert!(secrets::lookup(KEY_KIND, &storage.key(&b.app.paths))?.is_none());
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
