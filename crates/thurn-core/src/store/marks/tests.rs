use crate::store::{*, test_util::*};

#[test]
fn local_marks_follow_copies_and_restore_current_server_priority() -> Result<()> {
    use browse::{Browse, SortKey};
    let (store, dir) = temp_store("local-marks");
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let inbox = store.upsert_folder("home", "INBOX", None, Some("inbox"), true)?;
    let archive = store.upsert_folder("home", "Archive", None, None, true)?;
    let work = store.upsert_folder("work", "INBOX", None, Some("inbox"), true)?;
    let mut h = parse_header(1, b"Subject: delivery\r\nMessage-ID: <one@demo>\r\nImportance: high\r\n\r\n", Some(50), 20, SEEN);
    let low = parse_header(2, b"Subject: delivery\r\nImportance: low\r\n\r\n", Some(60), 20, 0);
    store.insert_headers(inbox, &[h.clone(), low.clone()])?;
    store.insert_headers(work, &[h.clone()])?;
    let first = store.selected_rows(&[1])?;
    store.set_mark(&first, Mark::Priority(Some(Priority::Normal)))?;
    store.set_mark(&first, Mark::Flag(Some(FlagColor::Blue)))?;
    let row = store.row(1)?.unwrap();
    assert_eq!((row.flags, row.flag_color, row.priority), (SEEN, FlagColor::Blue, Priority::Normal));
    let other = store.row(3)?.unwrap();
    assert_eq!((other.flag_color, other.priority), (FlagColor::Orange, Priority::High));
    store.insert_headers(archive, &[h.clone()])?;
    assert_eq!(store.row(4)?.unwrap().flag_color, FlagColor::Blue);
    store.set_mark(&store.selected_rows(&[2])?, Mark::Priority(Some(Priority::High)))?;
    let order = Browse::new(Store::open_reader(&paths)?, &[inbox], false, Some((SortKey::Priority, false)), &[])?;
    assert_eq!(order.message_ids()?, [2, 1]);
    assert_eq!(store.search("delivery", Some(&[inbox]), 10)?.iter().find(|r| r.id==1).unwrap().priority, Priority::Normal);
    h.priority = Priority::Low;
    store.refresh_graph_headers(inbox, &[h])?;
    assert_eq!(store.row(1)?.unwrap().priority, Priority::Normal);
    drop((store, order));
    let store = Store::open(&paths)?;
    assert_eq!(store.row(1)?.unwrap().flag_color, FlagColor::Blue);
    store.set_mark(&first, Mark::Priority(None))?;
    assert_eq!(store.row(1)?.unwrap().priority, Priority::Low);
    assert_eq!(store.row(4)?.unwrap().priority, Priority::High);
    store.set_mark(&first, Mark::Flag(None))?;
    assert_eq!(store.row(1)?.unwrap().flag_color, FlagColor::Orange);
    store.forget_account("home")?;
    assert_eq!(store.db.query_row("SELECT count(*) FROM message_marks", [], |r|r.get::<_, i64>(0))?, 0);
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn priority_survives_index_upgrade_and_sorts_with_flags() -> Result<()> {
    use browse::{Browse, SortKey};
    let (mut store, dir) = temp_store("message-priority");
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let folder = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    for (uid, header, flags) in [(1, "Importance: low", FLAGGED), (2, "X-Priority: 1 (Highest)", 0),
        (3, "Priority: normal", 0)] {
        let raw = format!("{header}\r\nSubject: delivery {uid}\r\nMessage-ID: <p{uid}@example.com>\r\n\r\nPriority: urgent");
        add(&mut store, folder, uid, raw.as_bytes(), flags);
    }
    assert_eq!(store.row(2)?.unwrap().priority, Priority::High);
    assert_eq!(store.row(3)?.unwrap().priority, Priority::Normal);
    assert_eq!(store.search("delivery", None, 10)?.len(), 3);
    store.db.execute_batch("DROP TRIGGER changes_update; ALTER TABLE messages DROP COLUMN priority")?;
    initialize_schema(&mut store.db)?;
    assert_eq!(store.row(1)?.unwrap().priority, Priority::Normal);
    assert_eq!(store.backfill_priorities()?, Some(true));
    assert_eq!(store.backfill_priorities()?, None);
    assert_eq!(store.row(1)?.unwrap().priority, Priority::Low);
    assert_eq!(store.row(2)?.unwrap().priority, Priority::High);
    let sorted = |key| Browse::new(Store::open_reader(&paths)?, &[folder], false, Some((key, false)), &[]);
    let mut priority = sorted(SortKey::Priority)?;
    let mut flags = sorted(SortKey::Flag)?;
    assert_eq!(priority.message_ids()?, [2, 3, 1]);
    assert_eq!(flags.message_ids()?[0], 1);
    let seq = store.change_seq()?;
    store.db.execute("UPDATE messages SET flags=4 WHERE id=2", [])?;
    assert!(flags.refresh_since(seq, &Default::default())?.is_none());
    assert!(priority.refresh_since(seq, &Default::default())?.is_some());
    let seq = store.change_seq()?;
    store.db.execute("UPDATE messages SET priority=-1 WHERE id=2", [])?;
    assert!(priority.refresh_since(seq, &Default::default())?.is_none());
    drop((store, priority, flags));
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn flag_counts_match_color_search_and_require_server_flag() -> Result<()> {
    let (_dir, mut store, inbox) = followup_store()?;
    let sent = store.upsert_folder("work", "Sent", None, Some("sent"), true)?;
    add(&mut store, inbox, 1, &msg(1, "orange"), FLAGGED | SEEN);
    add(&mut store, sent, 2, &msg(2, "blue"), FLAGGED);
    let both = &[inbox, sent];
    let rows = store.selected_rows(&[2])?;
    store.set_mark(&rows, Mark::Flag(Some(FlagColor::Blue)))?;
    let counts = store.flag_counts(both)?;
    assert_eq!(counts[FlagColor::Orange as usize], 1);
    assert_eq!(counts[FlagColor::Blue as usize], 1);
    assert_eq!(store.flag_counts(&[inbox])?[FlagColor::Blue as usize], 0);
    assert_eq!(store.search("flag:orange is:read", Some(both), 10)?[0].id, 1);
    assert_eq!(store.search("flag:BLUE", Some(both), 10)?[0].id, 2);
    store.set_flag(2, FLAGGED, false)?;
    assert!(store.search("flag:Blue", Some(both), 10)?.is_empty());
    assert_eq!(store.flag_counts(both)?.iter().sum::<i64>(), 1);
    assert_eq!(store.flag_counts(&[])?.iter().sum::<i64>(), 0);
    Ok(())
}
