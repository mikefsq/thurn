#[test]
fn list_date_prefers_header_but_not_forged_future() {
    let day = 86_400;
    assert_eq!(list_date(Some(1000), Some(5 * day)), 1000);  // Preserve sender dates when importing old mail.
    assert_eq!(list_date(None, Some(5 * day)), 5 * day);
    assert_eq!(list_date(Some(9 * day), Some(5 * day)), 5 * day);
    assert_eq!(list_date(Some(5 * day + 3600), Some(5 * day)), 5 * day + 3600);  // Allow modest clock skew between sender and server.
    assert_eq!(list_date(None, None), 0);
}

use super::*;
use super::test_util::*;

#[test]
fn bounded_selection_and_folder_read() -> Result<()> {
    let (store, dir) = temp_store("bulk-read");
    let a = store.upsert_folder("test", "a", None, None, true)?;
    let b = store.upsert_folder("test", "b", None, None, true)?;
    store.insert_headers(a, &(1..=301).map(|uid| parse_header(uid, b"Subject: bulk\n\n", None, 1, 0)).collect::<Vec<_>>())?;
    store.insert_headers(b, &[parse_header(1, b"Subject: other\n\n", None, 1, 0)])?;
    let ids: Vec<_> = store.search("is:unread", Some(&[a]), 500)?.into_iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), 301);
    let order = [ids[300],ids[0],ids[150]];
    store.set_keyword(order[1], "work", true)?;
    let meta = store.selection_meta(&order,Some("work"))?;
    assert!(!meta[0].tagged && meta[1].tagged && !meta[2].tagged);
    assert_eq!(store.selected_rows(&order)?.iter().map(|r| r.id).collect::<Vec<_>>(), order);
    assert!(store.selected_rows(&ids).is_err());
    assert!(store.selection_meta(&[-1],None).is_err());
    assert_eq!(store.mark_folder_read(a)?,301);
    assert_eq!(store.mark_folder_read(a)?,0);
    assert_eq!(store.search("is:unread", Some(&[a, b]), 500)?.iter().map(|r| r.folder_id).collect::<Vec<_>>(), [b]);
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn counts_follow_moves_flags_rollback_and_upgrade() -> Result<()> {
    let (mut store, dir) = temp_store("counts");
    let a = store.upsert_folder("test", "a", None, None, true)?;
    let b = store.upsert_folder("test", "b", None, None, true)?;
    store.insert_headers(a, &[parse_header(1, b"Subject: A\n\n", None, 1, 0),
                              parse_header(2, b"Subject: B\n\n", None, 1, SEEN)])?;
    let counts = |s: &Store| -> Result<Vec<_>> {
        Ok(s.folders()?.iter().map(|f| (f.total,f.unread)).collect())
    };
    assert_eq!(counts(&store)?, [(2,1),(0,0)]);
    store.db.execute_batch("DELETE FROM folder_counts; DELETE FROM meta WHERE key='schema_revision'")?;
    initialize_schema(&mut store.db)?;
    assert_eq!(counts(&store)?, [(2,1),(0,0)]);
    store.db.execute("UPDATE messages SET flags=1,folder_id=?1 WHERE uid=1", [b])?;
    assert_eq!(counts(&store)?, [(1,0),(1,0)]);
    store.db.execute("UPDATE messages SET flags=0", [])?;
    assert_eq!(counts(&store)?, [(1,1),(1,1)]);
    store.db.execute_batch("BEGIN; DELETE FROM messages; ROLLBACK;")?;
    assert_eq!(store.folder_count(&[a,b])?, 2);
    store.db.execute("DELETE FROM messages WHERE folder_id=?1", [a])?;
    store.db.execute("DELETE FROM folders WHERE id=?1", [b])?;
    assert_eq!(counts(&store)?, [(0,0)]);
    assert_eq!(store.folder_count(&[a,b])?, 0);
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn sender_history_index_upgrades_existing_stores_without_a_sort() -> Result<()> {
    let (mut store, dir) = temp_store("sender-history");
    let inbox = store.upsert_folder("home", "INBOX", None, Some("inbox"), true)?;
    store.db.execute("DROP INDEX messages_sender_history", [])?;
    for uid in 1..=3 {
        add(&mut store, inbox, uid, &msg(uid, "Test"), SEEN);
    }
    store.db.execute("UPDATE messages SET sender_addr='ALICE@example.com' WHERE uid=2", [])?;
    store.db.execute("UPDATE messages SET sender_addr='' WHERE uid=3", [])?;
    drop(store);

    let store = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
    let rows = store.senders()?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.to_ascii_lowercase(), "alice@example.com");
    assert_eq!(rows[0].2, 2);
    let plan = store.db.prepare(&format!("EXPLAIN QUERY PLAN {}", Store::SENDERS_SQL))?
        .query_map([], |r| r.get::<_, String>(3))?.collect::<rusqlite::Result<Vec<_>>>()?;
    assert!(plan.iter().any(|s| s.contains("messages_sender_history")), "{plan:?}");
    assert!(!plan.iter().any(|s| s.contains("TEMP B-TREE")), "{plan:?}");
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn sent_actions_follow_moves_separate_accounts_and_only_index_direct_replies() -> Result<()> {
    use crate::compose::{MessageOrigin, SentAction};
    let (mut store, dir) = temp_store("sent-action-index");
    let inbox = store.upsert_folder("home", "INBOX", None, Some("inbox"), true)?;
    let sent = store.upsert_folder("home", "Sent", None, Some("sent"), true)?;
    let work = store.upsert_folder("work", "Sent", None, Some("sent"), true)?;
    let archive = store.upsert_folder("work", "Archive", None, None, true)?;
    let original = "m1@example.com";
    add(&mut store, inbox, 1, &msg(1, "Schedule"), SEEN);
    let id = store.find_in_folder(inbox, original)?.unwrap();
    let reply = |mid, parent: &str| format!("Message-ID: <{mid}>\r\nReferences: <{original}>\r\n{parent}Subject: Re: Schedule\r\n\r\nText");
    for (uid, mid, parent) in [(1,"one@home","In-Reply-To: <m1@example.com>\r\n"),
        (2,"two@home","In-Reply-To: <m1@example.com>\r\n"), (3,"ancestor@home","")] {
        add(&mut store, sent, uid, reply(mid,parent).as_bytes(), SEEN);
    }
    // Reproduce the old index. Only the Maildir headers distinguish direct replies from ancestors.
    store.db.execute("DELETE FROM sent_actions", [])?;
    assert_eq!(store.backfill_sent_headers(sent)?, 3);
    assert_eq!(store.backfill_sent_headers(sent)?, 0);
    assert_eq!(store.sent_history(id)?.iter().map(|(a, _)| *a).collect::<Vec<_>>(), [SentAction::Reply; 2]);
    let forward = msg(9,"Fwd: Schedule");
    add(&mut store, work, 1, &forward, SEEN);
    add(&mut store, archive, 1, &forward, SEEN);
    let origin = MessageOrigin { account: "home".into(), message_id: original.into(), action: SentAction::Forward };
    for _ in 0..2 { store.record_sent_action(&origin, "work", "m9@example.com")?; }
    assert_eq!(store.row(id)?.unwrap().sent_actions, 3);
    // Arrival order and folder duplicates must not determine the arrow or menu order.
    store.db.execute("UPDATE messages SET date=CASE message_id WHEN 'one@home' THEN 300
            WHEN 'two@home' THEN 100 ELSE 200 END", [])?;
    assert_eq!(store.row(id)?.unwrap().latest_sent_action, Some(SentAction::Reply));
    let history = store.sent_history(id)?;
    assert_eq!(history.iter().map(|(action, row)| (*action, row.date)).collect::<Vec<_>>(),
        [(SentAction::Reply, 300), (SentAction::Forward, 200), (SentAction::Reply, 100)]);
    store.db.execute("UPDATE messages SET date=400 WHERE message_id='m9@example.com'", [])?;
    assert_eq!(store.row(id)?.unwrap().latest_sent_action, Some(SentAction::Forward));
    let history = store.sent_history(id)?;
    assert_eq!(history.iter().map(|(a, _)| *a).collect::<Vec<_>>(), [SentAction::Forward, SentAction::Reply, SentAction::Reply]);
    assert_eq!(history[0].1.folder_id, work);
    store.discard(history[0].1.id)?;
    let history = store.sent_history(id)?;
    assert_eq!((history[0].0, history[0].1.folder_id), (SentAction::Forward, archive));
    add(&mut store, archive, 2, &msg(1, "Another copy"), SEEN);
    let other = store.find_in_folder(archive, original)?.unwrap();
    assert_eq!(store.row(other)?.unwrap().sent_actions, 0);
    store.forget_account("work")?;
    assert_eq!(store.row(id)?.unwrap().sent_actions, 1);
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn imported_forwards_use_the_direct_parent_and_outermost_prefix() -> Result<()> {
    use crate::compose::{MessageOrigin, SentAction};
    let (mut store, dir) = temp_store("imported-forward");
    let inbox = store.upsert_folder("home", "INBOX", None, Some("inbox"), true)?;
    let sent = store.upsert_folder("home", "Sent", None, Some("sent"), true)?;
    let parent = "m1@example.com";
    add(&mut store, inbox, 1, &msg(1, "Schedule"), SEEN);
    let id = store.find_in_folder(inbox, parent)?.unwrap();
    let outgoing = |mid, subject, headers| format!("Message-ID: <{mid}>\r\nSubject: {subject}\r\n{headers}\r\nBody");
    let direct = "In-Reply-To: <m1@example.com>\r\n";
    let local_id = "0123456789abcdef0123456789abcdef@example.com";
    let origin = MessageOrigin { account: "home".into(), message_id: parent.into(), action: SentAction::Reply };
    store.record_sent_action(&origin, "home", local_id)?;
    for (uid, mid, subject, headers) in [
        (1, "reply@elsewhere", "Re: Fwd: Schedule", direct),
        (2, "forward@elsewhere", "fWd: Re: Schedule", direct),
        (3, "unrelated@elsewhere", "FW: Schedule", "References: <m1@example.com>\r\n"),
        (4, local_id, "FW: Manually edited subject", direct),
    ] {
        add(&mut store, sent, uid, outgoing(mid, subject, headers).as_bytes(), SEEN);
    }
    let verify = |s: &Store| -> Result<()> {
        let history = s.sent_history(id)?;
        assert_eq!(history.len(), 3);
        assert_eq!(history.iter().filter(|(a, _)| *a == SentAction::Reply).count(), 2);
        let (_, forward) = history.iter().find(|(a, _)| *a == SentAction::Forward).unwrap();
        assert_eq!(forward.message_id.as_deref(), Some("forward@elsewhere"));
        Ok(())
    };
    verify(&store)?;
    // Upgrade an existing index whose importer labeled every direct parent a reply.
    store.db.execute_batch("ALTER TABLE sent_actions DROP COLUMN recorded; UPDATE sent_actions SET kind=1;")?;
    initialize_schema(&mut store.db)?;
    verify(&store)?;
    store.backfill_sent_headers(sent)?;
    verify(&store)?;
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn folder_reader_can_switch_while_sync_holds_the_writer() {
    let (writer, dir) = temp_store("folder-reader");
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let fid = writer.upsert_folder("test", "INBOX", None, Some("inbox"), true).unwrap();
    writer.transaction(|_| {
        let mut reader = Store::open_reader(&paths)?;
        assert_eq!(reader.folders()?[0].id, fid);
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        reader.cancel_reads_when(cancelled)?;
        let error = reader.db.query_row(
            "WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n WHERE x<10000) SELECT sum(x) FROM n",
            [], |r| r.get::<_, i64>(0),
        ).unwrap_err();
        assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::OperationInterrupted));
        assert!(Store::open_reader(&paths)?.list(&[fid])?.is_empty());
        Ok(())
    }).unwrap();
    drop(writer);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inbox_opening_merges_cached_headers_and_refreshes_changed_folders() -> Result<()> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let (mut store, dir) = temp_store("opening-headers");
    let a = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    let b = store.upsert_folder("b", "INBOX", None, Some("inbox"), true)?;
    let cache = browse::OpeningCache::default();
    assert!(cache.read(&store, &[a,b], false)?.complete);
    for (folder, end) in [(a, 100), (b, 101)] {
        store.db.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?2)
                INSERT INTO messages(folder_id,uid,date,sender,subject,recipients,size)
                SELECT ?1,i,i,'Tester','Hello','reader',10 FROM n",params![folder,end])?;
    }
    let first = cache.read(&store, &[a], false)?;
    assert!(first.complete);
    assert_eq!(first.rows.len(), 100);
    cache.warm(&store,b,false)?;
    // A merged view and subsequent individual visits must work even if
    // SQLite refuses to hydrate any message header a second time.
    store.db.authorizer(Some(|ctx:AuthContext<'_>| match ctx.action {
        AuthAction::Read { table_name:"messages", .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }))?;
    let merged = cache.read(&store, &[a,b], false)?;
    let second = cache.read(&store, &[b], false)?;
    assert!(!second.complete);
    assert_eq!(second.rows.len(), 100);
    assert_eq!(second.rows[99].date, 2);
    assert!(!merged.complete);
    assert_eq!(merged.rows.len(), 100);
    assert!(merged.rows.windows(2).all(|r|(r[0].date,r[0].id)>(r[1].date,r[1].id)));
    assert_eq!(merged.rows[0].date, 101);
    assert!(merged.rows.iter().any(|r|r.folder_id==a));
    store.db.authorizer(None::<fn(AuthContext<'_>)->Authorization>)?;
    store.db.execute("UPDATE messages SET date=102,subject='Revised' WHERE folder_id=? AND uid=1",[a])?;
    assert_eq!(cache.read(&store,&[a,b],false)?.rows[0].subject,"Revised");
    assert_eq!(cache.read(&store,&[a,b],true)?.rows[0].date,1);
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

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
fn upgrade_change_log_preserves_cursor_and_distinguishes_reorders() -> Result<()> {
    use browse::{Browse, SortKey};
    let (writer, dir) = temp_store("change-kinds");
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let a = writer.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    let b = writer.upsert_folder("a", "Archive", None, None, true)?;
    let raw = msg(1, "One");
    writer.insert_headers(a, &[parse_header(1, &raw, None, raw.len() as u32, SEEN)])?;
    let seq = writer.change_seq()?;
    writer.db.execute_batch(
        "DROP TRIGGER changes_insert; DROP TRIGGER changes_update; DROP TRIGGER changes_delete;
             DROP TRIGGER changes_attachment; DROP TRIGGER changes_attachment_delete; DROP TRIGGER changes_list_fields;
             ALTER TABLE changes DROP COLUMN old_date; ALTER TABLE changes DROP COLUMN old_folder;
             ALTER TABLE changes DROP COLUMN kind;
             CREATE TRIGGER changes_update AFTER UPDATE ON messages
               BEGIN INSERT INTO changes(message) VALUES(new.id); END;"
    )?;
    drop(writer);
    let writer = Store::open(&paths)?;
    assert_eq!(writer.change_seq()?, seq);
    let build = |folder, sort| Browse::new(Store::open_reader(&paths)?, &[folder], false, sort, &[]);
    let mut inbox = build(a, None)?;
    let mut attachments = build(a, Some((SortKey::Attach, false)))?;
    let mut archive = build(b, None)?;
    let empty = Default::default();
    // The date view already includes the pre-upgrade change in its snapshot.
    assert!(inbox.refresh_since(0, &empty)?.unwrap().2.is_none());
    assert_eq!(inbox.message_ids()?, [1]);
    writer.store_body(a, 1, &raw)?;
    assert!(inbox.refresh_since(seq, &empty)?.unwrap().1.is_empty());
    let seq = writer.change_seq()?;
    writer.db.execute("INSERT INTO attachments(message,name,type,size) VALUES(1,'a','text/plain',1)", [])?;
    assert!(inbox.refresh_since(seq, &empty)?.is_some());
    assert!(attachments.refresh_since(seq, &empty)?.is_none());
    let seq = writer.change_seq()?;
    writer.db.execute("UPDATE messages SET folder_id=?1 WHERE folder_id=?2", params![b,a])?;
    assert!(inbox.refresh_since(seq, &empty)?.unwrap().2.is_some());
    assert!(archive.refresh_since(seq, &empty)?.unwrap().2.is_some());
    assert!(inbox.message_ids()?.is_empty());
    assert_eq!(archive.message_ids()?, [1]);
    drop((inbox, attachments, archive, writer));
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn warmed_folder_revision_tracks_changes_to_either_side_of_a_move() -> Result<()> {
    let (mut writer, dir) = temp_store("folder-revisions");
    let a = writer.upsert_folder("test","INBOX",None,Some("inbox"),true)?;
    let b = writer.upsert_folder("test","Archive",None,None,true)?;
    add(&mut writer,a,1,&msg(1,"One"),SEEN);
    let ar = writer.folder_revision(&[a])?;
    let br = writer.folder_revision(&[b])?;
    writer.db.execute("UPDATE messages SET flags=0 WHERE folder_id=?1",[a])?;
    assert!(writer.folder_revision(&[a])? > ar);
    assert_eq!(writer.folder_revision(&[b])?,br);
    let ar = writer.folder_revision(&[a])?;
    writer.db.execute("UPDATE messages SET folder_id=?1 WHERE folder_id=?2",params![b,a])?;
    assert!(writer.folder_revision(&[a])? > ar);
    assert!(writer.folder_revision(&[b])? > br);
    let both = writer.folder_revision(&[a,b])?;
    writer.db.execute("DELETE FROM messages WHERE folder_id=?1",[b])?;
    assert!(writer.folder_revision(&[a,b])? > both);
    drop(writer);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

const INVITE: &[u8] = b"From: Alice <alice@example.com>\r\nTo: me@example.com\r\nSubject: Board meeting\r\nMessage-ID: <abc@example.com>\r\nDate: Tue, 1 Dec 2026 10:00:00 +0000\r\nContent-Type: multipart/mixed; boundary=XX\r\n\r\n--XX\r\nContent-Type: text/plain\r\n\r\nPlease review the quarterly widgets report.\r\n--XX\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n--XX--\r\n";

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
fn mail_moves_with_mail_dir() {
    let dir = std::env::temp_dir().join(format!("thurn-test-{}-maildir", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.join("data") };
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = |extra: &str| std::fs::write(&paths.config_file, format!("[[account]]\nname = \"a\"\n{extra}\n[[account.identity]]\naddress = \"a@x.org\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"p\"\n")).unwrap();
    cfg("");
    let raw = msg(1, "Kept");
    {
        let s = Store::open(&paths).unwrap();
        let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        s.insert_headers(f, &[parse_header(1, &raw, None, raw.len() as u32, 0)]).unwrap();
        s.store_body(f, 1, &raw).unwrap();
        assert!(s.dir(f).unwrap().starts_with(dir.join("data/mail")));
    }
    // A relocated mail root must survive reopening.
    let other = dir.join("elsewhere");
    cfg(&format!("mail_dir = {}", toml_edit::value(other.to_str().unwrap())));
    let s = Store::open(&paths).unwrap();
    assert!(!dir.join("data/mail/a").exists(), "moved, not copied");
    assert!(other.join("a/INBOX").is_dir());
    let id = s.search("subject:kept", None, 10).unwrap()[0].id;
    assert_eq!(s.load_body(id).unwrap().unwrap(), raw);
    drop(s);
    cfg("");
    let s = Store::open(&paths).unwrap();
    assert!(dir.join("data/mail/a/INBOX").is_dir() && !other.join("a").exists());
    assert_eq!(s.load_body(id).unwrap().unwrap(), raw);
    // Exercise cross-device copying when a second filesystem is available.
    let shm = std::path::Path::new("/dev/shm").join(format!("thurn-test-{}", std::process::id()));
    if cfg!(unix) && std::fs::create_dir_all(&shm).is_ok() {
        drop(s);
        cfg(&format!("mail_dir = \"{}\"", shm.display()));
        let s = Store::open(&paths).unwrap();
        assert!(!dir.join("data/mail/a").exists() && shm.join("a/INBOX").is_dir());
        assert_eq!(s.load_body(id).unwrap().unwrap(), raw);
        let _ = std::fs::remove_dir_all(&shm);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn downloads_preserve_header_indexes_and_match_across_fields() -> Result<()> {
    let (s, dir) = temp_store("fts-download");
    let f = s.upsert_folder("test", "INBOX", None, None, true)?;
    let raw = msg(1, "Café minutes");
    s.insert_headers(f, &[parse_header(1, &raw, None, raw.len() as u32, 0)])?;
    let id = s.ids_for_uids(f, &[1])?[0];
    // A delete + reinsert would move the row to a new FTS5 segment.
    let origins = || s.db.query_row(
        "SELECT a.origin, b.origin FROM fts_docsize a JOIN fts_sub_docsize b USING(id) WHERE id=?1",
        [id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    );
    let initial = origins()?;
    assert_eq!(s.search("cafe", None, 10)?.len(), 1);
    s.store_partial(f, 1, b"Subject: minutes\r\n\r\nplaceholder")?;
    assert!(s.load_for_scan(id)?.is_none());
    assert_eq!(s.matching("minutes body:placeholder", &[id])?, [id]);
    s.store_body(f, 1, &raw)?;
    assert_eq!(s.load_for_scan(id)?, Some((raw.clone(), digest(&raw))));
    assert_eq!(digest(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(origins()?, initial);
    for q in ["cafe quarterly widg", "from:al body:widgets", "subject:min \"quarterly widgets\"", "widgets minutes"] {
        assert_eq!(s.search(q, None, 10)?.len(), 1, "{q}");
        assert_eq!(s.matching(q, &[id])?, [id], "{q}");
    }
    for q in ["body:minutes", "placeholder", "subject:widgets", "\"minutes body\""] {
        assert!(s.search(q, None, 10)?.is_empty(), "{q}");
    }
    s.forget(f, 1)?;
    assert_eq!(s.db.query_row("SELECT count(*) FROM fts_body", [], |r| r.get::<_, i64>(0))?, 0);
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn combined_word_index_remains_searchable_until_replacement() -> Result<()> {
    let (mut s, dir) = temp_store("fts-existing");
    let f = s.upsert_folder("test", "INBOX", None, None, true)?;
    let raw = msg(1, "notes");
    add(&mut s, f, 1, &raw, 0);
    let id = s.ids_for_uids(f, &[1])?[0];
    s.db.execute_batch("DROP TRIGGER messages_fts_body_delete; DROP TABLE fts_body;")?;
    s.db.execute("INSERT OR REPLACE INTO fts(rowid, subject, body) VALUES (?1, 'notes', 'legacy')", [id])?;
    assert_eq!(s.matching("notes body:legacy", &[id])?, [id]);
    initialize_schema(&mut s.db)?;
    assert_eq!(s.matching("notes body:legacy", &[id])?, [id]);
    // A missing file can be scheduled for backfill despite an existing index.
    s.db.execute("UPDATE messages SET body_state = 0 WHERE id = ?1", [id])?;
    s.store_body(f, 1, &raw)?;
    assert!(s.search("legacy", None, 10)?.is_empty());
    assert_eq!(s.matching("notes body:widgets", &[id])?, [id]);
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn copy_and_reindex() {
    let (s, dir) = temp_store("copy");
    let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    s.upsert_folder("a", "Keep", Some("/"), None, true).unwrap();
    let raw = msg(3, "Copy me");
    s.insert_headers(f, &[parse_header(3, &raw, None, raw.len() as u32, 0)]).unwrap();
    s.store_body(f, 3, &raw).unwrap();
    let p = s.copy_local("a", "Keep", &raw, SEEN).unwrap();
    assert!(p.starts_with(dir.join("mail/a/Keep")), "{p:?}");
    assert_eq!(std::fs::read(&p).unwrap(), raw);
    assert!(s.copy_local("a", "Nowhere", &raw, 0).is_err());
    assert_eq!(s.reindex_folder(f).unwrap(), 1);
    assert_eq!(s.search("quarterly", None, 10).unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn indexing_preserves_files_and_searches_only_the_body_and_filenames() {
    let (mut s, dir) = temp_store("metadata-only");
    let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let raw = concat!("From: Test <sender@example.org>\r\nMessage-ID: <test@example.org>\r\n",
        "Content-Type: multipart/mixed; boundary=X\r\n\r\n",
        "--X\r\nContent-Type: text/plain\r\n\r\nquarterly review\r\n",
        "--X\r\nContent-Type: application/pdf; name=itinerary.pdf\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\nY29uZmlkZW50aWFs\r\n",
        "--X\r\nContent-Type: text/calendar\r\nContent-Transfer-Encoding: base64\r\n\r\n",
        "QkVHSU46VkNBTEVOREFSDQpFTkQ6VkNBTEVOREFSDQo=\r\n--X--\r\n").as_bytes();
    add(&mut s, f, 1, raw, SEEN);
    let id = s.ids_for_uids(f, &[1]).unwrap()[0];
    assert_eq!(s.search("quarterly", None, 10).unwrap().len(), 1);
    assert_eq!(s.search("itinerary", None, 10).unwrap().len(), 1);
    assert!(s.search("confidential", None, 10).unwrap().is_empty());
    let size: i64 = s.db.query_row("SELECT size FROM attachments WHERE message=?1 AND name='itinerary.pdf' AND type='application/pdf'",
        [id], |r| r.get(0)).unwrap();
    assert_eq!(size, 12);
    let saved = s.load_complete_body(id).unwrap().unwrap();
    assert_eq!(saved, raw);
    assert_eq!(crate::attachments::bytes(&saved, 0).unwrap(), b"confidential");
    let invite = std::fs::read_dir(dir.join("invites")).unwrap().next().unwrap().unwrap();
    assert_eq!(std::fs::read(invite.path()).unwrap(), b"BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn maildir_index_search_and_invites() {
    let (s, dir) = temp_store("basic");
    let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let h = parse_header(7, INVITE, None, INVITE.len() as u32, 0);
    assert_eq!((h.sender.as_str(), h.subject.as_str()), ("Alice", "Board meeting"));
    assert_eq!(s.insert_headers(f, &[h]).unwrap(), 1);
    assert_eq!(s.search("board", None, 10).unwrap().len(), 1);
    assert_eq!(s.search("widgets", None, 10).unwrap().len(), 0);

    s.store_body(f, 7, INVITE).unwrap();
    assert_eq!(s.search("quarterly widg", None, 10).unwrap().len(), 1);
    assert_eq!(s.search("from:alice", None, 10).unwrap().len(), 1);
    assert_eq!(s.search("\"weird", None, 10).unwrap().len(), 0);

    let files: Vec<_> = std::fs::read_dir(dir.join("mail/a/INBOX/new")).unwrap().flatten().collect();
    assert_eq!(files.len(), 1);
    assert_eq!(std::fs::read(files[0].path()).unwrap(), INVITE);
    let id = s.list(&[f]).unwrap()[0].id;
    assert_eq!(s.load_body(id).unwrap().unwrap(), INVITE);
    assert_eq!(std::fs::read_dir(dir.join("invites")).unwrap().count(), 1);

    s.set_flag(id, SEEN, true).unwrap();
    let cur: Vec<_> = std::fs::read_dir(dir.join("mail/a/INBOX/cur")).unwrap().flatten().collect();
    assert!(cur[0].file_name().to_str().unwrap().ends_with(&crate::maildir::fixture_name(",U=7:2,S")));

    s.delete_uids(f, &[7]).unwrap();
    assert_eq!(s.search("board", None, 10).unwrap().len(), 0);
    assert_eq!(std::fs::read_dir(dir.join("mail/a/INBOX/cur")).unwrap().count(), 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cached_body_reads_for_account_with_slash() -> Result<()> {
    let (mut s, dir) = temp_store("slash-read");
    let inbox = s.upsert_folder("older/account", "INBOX", Some("/"), None, true)?;
    let raw = msg(1, "legacy");
    add(&mut s, inbox, 1, &raw, SEEN);
    let id = s.ids_for_uids(inbox, &[1])?[0];
    assert_eq!(s.read_cached_body(id, false, None)?.unwrap().0, raw);
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn duplicates_hard_link_for_account_with_slash() -> Result<()> {
    let (mut s, dir) = temp_store("slash-dedup");
    let inbox = s.upsert_folder("a/b", "INBOX", Some("/"), None, true)?;
    let archive = s.upsert_folder("a/b", "Archive", Some("/"), None, true)?;
    let raw = msg(1, "legacy");
    add(&mut s, inbox, 1, &raw, SEEN);
    add(&mut s, archive, 9, &raw, SEEN);
    let original = s.file_path(s.ids_for_uids(inbox, &[1])?[0])?.unwrap();
    let copy = s.file_path(s.ids_for_uids(archive, &[9])?[0])?.unwrap();
    assert_ne!(original, copy);
    assert_eq!(filesystem::file_id(&original)?, filesystem::file_id(&copy)?);
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn duplicates_are_hard_linked() {
    let (mut s, dir) = temp_store("dedup");
    let a = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    let b = s.upsert_folder("a", "Archive", Some("/"), None, true).unwrap();
    let raw = msg(1, "same");
    add(&mut s, a, 1, &raw, SEEN);
    add(&mut s, b, 9, &raw, SEEN);
    let p = std::fs::read_dir(dir.join("mail/a/Archive/cur")).unwrap().next().unwrap().unwrap().path();
    let original = std::fs::read_dir(dir.join("mail/a/INBOX/cur")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(filesystem::file_id(&p).unwrap(), filesystem::file_id(&original).unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn catches_up_with_other_clients() {
    let (mut s, dir) = temp_store("scan");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let arch = s.upsert_folder("a", "Archive", Some("/"), None, true).unwrap();
    s.set_folder_state(arch, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    for uid in 1..=4 {
        add(&mut s, inbox, uid, &msg(uid, &format!("m{uid}")), SEEN);
    }
    s.scan("a").unwrap();
    let idir = dir.join("mail/a/INBOX");
    let name = |uid: u32| {
        std::fs::read_dir(idir.join("cur")).unwrap().flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .find(|n| n.contains(&format!(",U={uid}{}", maildir::FLAGS))).unwrap()
    };
    // Simulate an external client flagging, deleting, moving and delivering mail between
    // scans.
    let n1 = name(1);
    std::fs::rename(idir.join("cur").join(&n1), idir.join("cur").join(n1.replace("2,S", "2,FS"))).unwrap();
    std::fs::remove_file(idir.join("cur").join(name(2))).unwrap();
    let n3 = name(3);
    std::fs::copy(idir.join("cur").join(&n3), dir.join(crate::maildir::fixture_name("mail/a/Archive/cur/1701.M1P2.laptop:2,S"))).unwrap();
    std::fs::remove_file(idir.join("cur").join(n3)).unwrap();
    std::fs::write(dir.join("mail/a/Archive/new/1702.M2P2.laptop"), msg(50, "draft")).unwrap();
    // Force distinct timestamps even on coarse filesystems.
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();

    let c = s.scan("a").unwrap();
    assert_eq!(c.flagged, vec![inbox]);
    assert_eq!(c.deleted, vec![(inbox, "INBOX".to_string(), 2, s.ids_for_uids(inbox, &[2]).unwrap()[0])]);
    assert_eq!(c.moved, vec![(inbox, "INBOX".to_string(), 3, "Archive".to_string())]);
    let ups = s.uploads("a").unwrap();
    assert_eq!(ups.len(), 1);
    assert!(ups[0].path.ends_with("new/1702.M2P2.laptop"));

    // A stale server listing must preserve an unacknowledged local flag edit.
    let pushes = s.merge_flags(inbox, &[(1, SEEN)], IdentityKind::Imap).unwrap();
    assert_eq!(pushes.iter().map(|(t, a, r)| (t.uid, *a, *r)).collect::<Vec<_>>(), [(1, FLAGGED, 0)]);

    // Adopt the moved file when the destination reports its new UID.
    let retry = s.scan("a").unwrap();
    assert_eq!(retry.moved, c.moved);
    assert_eq!(retry.deleted, c.deleted);
    s.finish_move(s.move_source(inbox, 3, "Archive").unwrap().unwrap()).unwrap();
    let raw3 = msg(3, "m3");
    s.insert_headers(arch, &[parse_header(77, &raw3, Some(1), raw3.len() as u32, SEEN)]).unwrap();
    let rows = s.list(&[arch]).unwrap();
    assert!(rows[0].has_body);
    assert!(std::fs::read_dir(dir.join("mail/a/Archive/cur")).unwrap().flatten()
        .any(|e| e.file_name().to_str().unwrap() == crate::maildir::fixture_name("1701.M1P2.laptop,U=77:2,S")));
    s.forget(inbox, 2).unwrap();
    let c2 = s.scan("a").unwrap();
    assert!(c2.deleted.is_empty() && c2.moved.is_empty() && s.uploads("a").unwrap().len() == 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn pending_move_follows_the_file_until_acknowledgement() {
    let (mut store, dir) = temp_store("move-again");
    let inbox = store.upsert_folder("a", "INBOX", None, None, true).unwrap();
    let first = store.upsert_folder("a", "First", None, None, true).unwrap();
    let second = store.upsert_folder("a", "Second", None, None, true).unwrap();
    for folder in [first, second] {
        store.set_folder_state(folder, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    }
    add(&mut store, inbox, 1, &msg(1, "move twice"), 0);
    let file = maildir::list(&store.dir(inbox).unwrap()).unwrap()[0].rel();
    let path = |folder| store.dir(folder).unwrap().join(&file);
    std::fs::rename(path(inbox), path(first)).unwrap();
    assert_eq!(store.scan("a").unwrap().moved[0].3, "First");
    std::fs::rename(path(first), path(second)).unwrap();
    assert!(store.move_source(inbox, 1, "First").unwrap().is_none());
    let changes = store.scan("a").unwrap();
    assert_eq!(changes.moved, [(inbox, "INBOX".into(), 1, "Second".into())]);
    assert!(changes.deleted.is_empty() && store.uploads("a").unwrap().is_empty());
    std::fs::rename(path(second), path(inbox)).unwrap();
    let changes = store.scan("a").unwrap();
    assert!(changes.moved.is_empty() && changes.deleted.is_empty() && store.uploads("a").unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn unmatched_cache_files_are_held_while_moves_copies_and_new_files_sync() {
    let (mut s, dir) = temp_store("unmatched-cache");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let arch = s.upsert_folder("a", "Archive", Some("/"), None, true).unwrap();
    s.set_folder_state(arch, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    for uid in 1..=3 {
        add(&mut s, inbox, uid, &msg(uid, &format!("m{uid}")), SEEN);
    }
    s.scan("a").unwrap();
    let (idir, adir) = (s.dir(inbox).unwrap(), s.dir(arch).unwrap());
    let file = |uid| maildir::list(&idir).unwrap().into_iter().find(|e| e.uid() == Some(uid)).unwrap().rel();
    // Simulate a cached file left behind after a server expunge.
    let stale = file(1);
    s.forget(inbox, 1).unwrap();
    // Preserve download-style names during external moves and copies.
    let (moved, copied) = (file(2), file(3));
    std::fs::rename(idir.join(&moved), adir.join(&moved)).unwrap();
    std::fs::copy(idir.join(&copied), adir.join(&copied)).unwrap();
    std::fs::write(adir.join("new/1702.M2P2.laptop"), msg(50, "new")).unwrap();
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();

    let c = s.scan("a").unwrap();
    assert_eq!(c.moved, [(inbox, "INBOX".into(), 2, "Archive".into())]);
    assert!(c.deleted.is_empty());
    assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
    let mut ups: Vec<_> = s.uploads("a").unwrap().into_iter().map(|u| u.path).collect();
    ups.sort();
    assert_eq!(ups, [adir.join(&copied), adir.join("new/1702.M2P2.laptop")]);
    assert_eq!(std::fs::read(idir.join(&stale)).unwrap(), msg(1, "m1"), "the expunged message's bytes are kept");
    // Warn once and keep the stale file out of the upload queue.
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let c = s.scan("a").unwrap();
    assert!(c.warnings.is_empty() && c.deleted.is_empty());
    assert_eq!(s.uploads("a").unwrap().len(), 2);
    assert!(idir.join(&stale).exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_copy_check_ignores_identical_mail_in_another_account() {
    let (mut s, dir) = temp_store("copy-other-account");
    let a = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let b = s.upsert_folder("b", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let raw = msg(1, "same bytes");
    add(&mut s, a, 1, &raw, SEEN);
    add(&mut s, b, 1, &raw, SEEN);
    s.scan("a").unwrap();
    // Identical UIDs in another account cannot identify the source.
    s.forget(a, 1).unwrap();
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let c = s.scan("a").unwrap();
    assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
    assert!(c.warnings[0].contains("no longer on the server"));
    assert!(s.uploads("a").unwrap().is_empty() && c.deleted.is_empty());
    assert_eq!(maildir::list(&s.dir(a).unwrap()).unwrap().len(), 1, "the bytes are kept");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_missing_maildir_is_not_read_as_deleted_mail() {
    let (mut s, dir) = temp_store("missing-maildir");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    add(&mut s, inbox, 1, &msg(1, "kept"), SEEN);
    add(&mut s, inbox, 2, &msg(2, "unseen"), 0);
    assert!(s.scan("a").unwrap().deleted.is_empty());
    let idir = s.dir(inbox).unwrap();
    let (aside, sides) = (dir.join("aside"), ["cur", "new"].map(|sub| idir.join(sub)));
    assert!(maildir::list(&idir).unwrap().iter().any(|e| e.sub == "cur") && maildir::list(&idir).unwrap().iter().any(|e| e.sub == "new"));
    // Check each missing directory before and after refreshing the server listing.
    let gone = [
        idir.clone(),
        sides[0].clone(),
        sides[1].clone(),
        dir.join("mail"),  // Simulate an unmounted mail volume.
        dir.join("mail/a"),
    ];
    for path in gone {
        std::fs::rename(&path, &aside).unwrap();
        s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
        for _ in 0..2 {
            let c = s.scan("a").unwrap();
            assert!(c.deleted.is_empty() && c.moved.is_empty() && c.warnings.is_empty(), "{path:?}: {c:?}");
            assert_eq!(s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap(), inbox);
            assert!(!path.exists(), "{path:?}: not recreated empty");
        }
        std::fs::rename(&aside, &path).unwrap();
        let c = s.scan("a").unwrap();
        assert!(c.deleted.is_empty() && c.warnings.is_empty(), "{path:?} back: {c:?}");
        assert_eq!(s.list(&[inbox]).unwrap().len(), 2, "{path:?}: the index is kept");
    }
    // An intact listing can confirm a deletion.
    let e = maildir::list(&idir).unwrap().into_iter().find(|e| e.uid() == Some(2)).unwrap();
    std::fs::remove_file(idir.join(e.rel())).unwrap();
    assert_eq!(s.scan("a").unwrap().deleted, [(inbox, "INBOX".into(), 2, s.ids_for_uids(inbox, &[2]).unwrap()[0])]);
    // An intact empty folder can confirm deletion of its last message.
    for e in maildir::list(&idir).unwrap() {
        std::fs::remove_file(idir.join(e.rel())).unwrap();
    }
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let mut deleted: Vec<_> = s.scan("a").unwrap().deleted.into_iter().map(|d| d.2).collect();
    deleted.sort();
    assert_eq!(deleted, [1, 2]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_file_renamed_during_the_scan_rolls_the_scan_back() {
    let (mut s, dir) = temp_store("scan-rename");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    add(&mut s, inbox, 1, &msg(1, "legacy partial"), 0);
    add(&mut s, inbox, 2, &msg(2, "kept"), 0);
    s.scan("a").unwrap();
    s.db.execute("UPDATE messages SET body_state = 3, partial_sha256 = NULL WHERE uid = 1", []).unwrap();
    let idir = s.dir(inbox).unwrap();
    std::fs::write(idir.join("new/1702.M2P2.laptop"), msg(50, "new")).unwrap();
    // Simulate flag renames between directory listing and file inspection.
    let listed = maildir::list(&idir).unwrap();
    for e in &listed {
        std::fs::rename(idir.join(e.rel()), idir.join(e.with_flags(SEEN).rel())).unwrap();
    }
    let only_new: Vec<_> = listed.iter().filter(|e| !maildir::is_own_file(e)).cloned().collect();
    for files in [listed, only_new] {
        let mut plan = scan::ScanPlan::default();
        let err = s.inspect_folder(inbox, "INBOX".into(), files, 0, &mut plan)
            .and_then(|()| s.read_deliveries(&mut plan))
            .unwrap_err();
        assert!(err.is::<scan::Changed>(), "{err:#}");
    }
    let count = |sql: &str| s.db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT count(*) FROM pending"), 0, "nothing was queued from the stale listing");
    assert_eq!(count("SELECT count(*) FROM messages WHERE partial_sha256 IS NOT NULL"), 0);
    // A stable retry must recover the flags and queue the new file exactly once.
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let c = s.scan("a").unwrap();
    assert!(c.deleted.is_empty() && c.moved.is_empty() && c.warnings.is_empty());
    assert_eq!(c.flagged, [inbox]);
    assert_eq!(s.uploads("a").unwrap().len(), 1);
    assert_eq!(count("SELECT count(*) FROM messages WHERE partial_sha256 IS NOT NULL"), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn mass_deletion_is_refused() {
    let (mut s, dir) = temp_store("mass");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    for uid in 1..=60 {
        add(&mut s, f, uid, &msg(uid, "x"), SEEN);
    }
    s.scan("a").unwrap();
    std::fs::remove_dir_all(dir.join("mail/a/INBOX/cur")).unwrap();
    std::fs::create_dir(dir.join("mail/a/INBOX/cur")).unwrap();
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let c = s.scan("a").unwrap();
    assert!(c.deleted.is_empty());
    assert_eq!(c.warnings.len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rebuild_relinks_without_download() {
    let (mut s, dir) = temp_store("rebuild");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    let raw = msg(5, "keep me");
    add(&mut s, f, 5, &raw, SEEN);
    drop(s);
    std::fs::remove_file(dir.join("thurn.db")).unwrap();
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    // A scan before the first sync must recognize cached downloads.
    let c = s.scan("a").unwrap();
    assert!(c.deleted.is_empty() && c.moved.is_empty() && s.uploads("a").unwrap().is_empty());
    s.insert_headers(f, &[parse_header(5, &raw, Some(1), raw.len() as u32, FLAGGED)]).unwrap();
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    assert_eq!(s.relink(f).unwrap(), 1);
    assert_eq!(maildir::list(&s.dir(f).unwrap()).unwrap()[0].flags(), FLAGGED);
    assert!(s.merge_flags(f, &[(5, FLAGGED)], IdentityKind::Imap).unwrap().is_empty(), "stale file flags must not be pushed");
    assert!(s.scan("a").unwrap().deleted.is_empty() && s.uploads("a").unwrap().is_empty());
    assert!(s.list(&[f]).unwrap()[0].has_body);
    assert_eq!(s.search("widgets", None, 10).unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// A move of account "a" to another drive, as far as `stage` says, in a
/// fresh store: (store, its folder, the move).
fn interrupted_move(tag: &str) -> (Store, PathBuf, MailMove) {
    let (s, dir) = temp_store(tag);
    let m = MailMove { id: "m1".into(), from: dir.join("old/a"), to: dir.join("new/a"), root: dir.join("new"), placed: false };
    write_tree(&m.from, &[("INBOX/cur/1", "one"), ("Lists/new/2", "two")]);
    s.set_state("a", "mail_root", Some(&dir.join("old").to_string_lossy())).unwrap();
    s.set_mail_move("a", Some(&m)).unwrap();
    (s, dir, m)
}

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// The move ended well: the mail is at the destination and nowhere else.
fn assert_moved(s: &Store, m: &MailMove) {
    assert_eq!(std::fs::read_to_string(m.to.join("INBOX/cur/1")).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(m.to.join("Lists/new/2")).unwrap(), "two");
    assert!(!m.from.exists(), "the original is removed");
    assert!(!m.to.join(MOVE_MARKER).exists() && !m.staging().exists(), "nothing of the move is left behind");
    assert_eq!(s.state("a", "mail_root").unwrap().as_deref(), Some(&*m.root.to_string_lossy()));
    assert!(s.mail_moves().unwrap().is_empty());
}

#[test]
fn failed_flush_leaves_an_unpublished_copy_and_a_retryable_move() -> Result<()> {
    let (s, dir, m) = interrupted_move("move-flush");
    let err = s.copy_into_place(&m, |_| Err(std::io::Error::other("flush failed"))).unwrap_err();
    assert_eq!(err.to_string(), "flush failed");
    assert!(m.staging().is_dir() && !m.staging().join(MOVE_MARKER).exists());
    assert!(!m.to.exists());
    assert_eq!(std::fs::read(m.from.join("INBOX/cur/1"))?, b"one");
    assert_eq!(s.mail_moves()?.len(), 1);
    s.finish_mail_move("a", m.clone())?;
    assert_moved(&s, &m);
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn a_mail_move_to_another_drive_resumes_from_each_place_it_can_stop() {
    // An empty destination is safe to reuse before copying starts.
    let (s, dir, m) = interrupted_move("move-start");
    std::fs::create_dir_all(&m.to).unwrap();
    s.finish_mail_move("a", m.clone()).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // Restart an interrupted staging copy from its intact source.
    let (s, dir, m) = interrupted_move("move-copying");
    write_tree(&m.staging(), &[("INBOX/cur/1", "on")]);
    s.finish_mail_move("a", m.clone()).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // The completion marker survives a crash before the index update.
    let (s, dir, m) = interrupted_move("move-renamed");
    copy_tree(&m.from, &m.to).unwrap();
    std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
    s.finish_mail_move("a", m.clone()).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // Simulate a crash after the index switches to the destination.
    let (s, dir, m) = interrupted_move("move-placed");
    copy_tree(&m.from, &m.to).unwrap();
    std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
    let placed = MailMove { placed: true, ..m.clone() };
    s.set_state("a", "mail_root", Some(&m.root.to_string_lossy())).unwrap();
    s.set_mail_move("a", Some(&placed)).unwrap();
    s.finish_mail_move("a", placed.clone()).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // Resume cleanup even when the original tree has already disappeared.
    for left in [true, false] {
        let (s, dir, m) = interrupted_move("move-cleanup");
        copy_tree(&m.from, &m.to).unwrap();
        std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
        std::fs::remove_dir_all(m.from.join("INBOX")).unwrap();
        if !left {
            std::fs::remove_dir_all(&m.from).unwrap();
        }
        let placed = MailMove { placed: true, ..m.clone() };
        s.set_state("a", "mail_root", Some(&m.root.to_string_lossy())).unwrap();
        s.set_mail_move("a", Some(&placed)).unwrap();
        s.finish_mail_move("a", placed).unwrap();
        assert_moved(&s, &m);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_mail_move_removes_nothing_unless_the_destination_is_its_own_finished_copy() {
    let untouched = |s: &Store, m: &MailMove| {
        assert_eq!(std::fs::read_to_string(m.from.join("INBOX/cur/1")).unwrap(), "one", "the original stays");
        assert_eq!(std::fs::read_to_string(m.from.join("Lists/new/2")).unwrap(), "two");
        assert_eq!(s.mail_moves().unwrap().len(), 1, "the move stays on record");
    };
    // Preserve unrelated mail at an unmarked destination.
    let (s, dir, m) = interrupted_move("move-foreign");
    write_tree(&m.to, &[("INBOX/cur/9", "someone else's")]);
    assert!(s.finish_mail_move("a", m.clone()).unwrap_err().to_string().contains("other mail at the destination"));
    untouched(&s, &m);
    assert_eq!(std::fs::read_to_string(m.to.join("INBOX/cur/9")).unwrap(), "someone else's");
    assert_ne!(s.state("a", "mail_root").unwrap().as_deref(), Some(&*m.root.to_string_lossy()));
    let _ = std::fs::remove_dir_all(dir);

    // Reject a completion marker belonging to another move.
    let (s, dir, m) = interrupted_move("move-other-marker");
    write_tree(&m.to, &[(MOVE_MARKER, "m0")]);
    assert!(s.finish_mail_move("a", m.clone()).is_err());
    untouched(&s, &m);
    assert_eq!(move_marker(&m.to).as_deref(), Some("m0"));
    let _ = std::fs::remove_dir_all(dir);

    // The index alone cannot prove the destination copy is complete.
    let (s, dir, m) = interrupted_move("move-unmarked");
    copy_tree(&m.from, &m.to).unwrap();
    let placed = MailMove { placed: true, ..m.clone() };
    s.set_mail_move("a", Some(&placed)).unwrap();
    assert!(s.finish_mail_move("a", placed).unwrap_err().to_string().contains("Nothing was removed"));
    untouched(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // Leave the move pending while the source volume is unavailable.
    let (s, dir, m) = interrupted_move("move-no-source");
    std::fs::remove_dir_all(&m.from).unwrap();
    assert!(s.finish_mail_move("a", m.clone()).unwrap_err().to_string().contains("isn't there"));
    assert_eq!(s.mail_moves().unwrap().len(), 1);
    assert_ne!(s.state("a", "mail_root").unwrap().as_deref(), Some(&*m.root.to_string_lossy()));
    let _ = std::fs::remove_dir_all(dir);
}

/// The copy is in place and recorded; the original is still there.
fn placed_move(tag: &str) -> (Store, PathBuf, MailMove) {
    let (s, dir, m) = interrupted_move(tag);
    copy_tree(&m.from, &m.to).unwrap();
    std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
    let placed = MailMove { placed: true, ..m.clone() };
    s.set_state("a", "mail_root", Some(&m.root.to_string_lossy())).unwrap();
    s.set_mail_move("a", Some(&placed)).unwrap();
    (s, dir, placed)
}

#[test]
fn mail_delivered_to_the_original_after_the_copy_is_not_lost() {
    let (s, dir, m) = placed_move("move-late");
    // Concurrent deliveries and edits must survive source cleanup.
    write_tree(&m.from, &[
        ("INBOX/new/3", "three"),
        ("Late/cur/5", "five"),  // Include folders created after copying began.
        ("Lists/new/2", "changed"),  // Preserve a source file edited since copying.
        ("INBOX/tmp/4", "being written"),
        (crate::maildir::fixture_name("INBOX/cur/1:2,S").as_str(), "one"),  // Match a copied message despite a filename change.
    ]);
    s.finish_mail_move("a", m.clone()).unwrap();
    let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
    assert_eq!(read(m.to.join("INBOX/new/3")), "three");
    assert_eq!(read(m.to.join("Late/cur/5")), "five");
    assert_eq!(read(m.to.join("INBOX/cur/1")), "one");
    assert_eq!(read(m.to.join("Lists/new/2")), "two");
    assert!(!m.from.join("INBOX/new/3").exists() && !m.from.join("Late").exists() && !m.from.join("INBOX/cur/1").exists());
    assert_eq!(read(m.from.join("Lists/new/2")), "changed", "kept for you to check");
    assert_eq!(read(m.from.join("INBOX/tmp/4")), "being written");
    assert_eq!(read(m.from.join(crate::maildir::fixture_name("INBOX/cur/1:2,S"))), "one");
    assert!(!m.to.join("INBOX/tmp/4").exists() && !m.to.join(crate::maildir::fixture_name("INBOX/cur/1:2,S")).exists());
    assert!(s.mail_moves().unwrap().is_empty() && !m.to.join(MOVE_MARKER).exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_cleanup_stopped_midway_carries_late_mail_over_on_the_next_start() {
    let (s, dir, m) = placed_move("move-late-restart");
    write_tree(&m.from, &[("INBOX/new/3", "three"), ("INBOX/new/6", "six")]);
    // Resume after one completed transfer and one partial copy.
    write_tree(&m.to, &[("INBOX/new/3", "three"), ("INBOX/new/.6.thurn-copy", "si")]);
    std::fs::remove_file(m.from.join("INBOX/cur/1")).unwrap();
    drop(s);
    // Simulate a delivery during downtime.
    write_tree(&m.from, &[("Lists/cur/7", "seven")]);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    assert_moved(&s, &m);
    for (file, text) in [("INBOX/new/3", "three"), ("INBOX/new/6", "six"), ("Lists/cur/7", "seven")] {
        assert_eq!(std::fs::read_to_string(m.to.join(file)).unwrap(), text);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn interrupted_mail_move_resumes_on_reopen() {
    let (s, dir, m) = interrupted_move("move-reopen");
    assert_eq!(MailMove::parse(&m.text()).unwrap(), m);
    drop(s);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_unsubscribed_folder_keeps_its_files_for_when_it_is_subscribed_again() {
    let (mut s, dir) = temp_store("set-aside");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let lists = s.upsert_folder("a", "Lists", Some("/"), None, true).unwrap();
    let gone = s.upsert_folder("a", "Gone", Some("/"), None, true).unwrap();
    let raw = msg(1, "kept");
    add(&mut s, lists, 7, &raw, SEEN);
    add(&mut s, gone, 8, &msg(2, "deleted on the server"), 0);
    let (lists_dir, gone_dir) = (s.dir(lists).unwrap(), s.dir(gone).unwrap());
    // Distinguish an unsubscribed folder from a deleted one.
    s.retain_folders("a", &[inbox], &HashSet::from(["Lists"])).unwrap();
    assert_eq!(s.folders().unwrap().len(), 1);
    assert_eq!(maildir::list(&lists_dir).unwrap().len(), 1, "the unsubscribed folder's file stays");
    assert!(maildir::list(&gone_dir).unwrap().is_empty(), "the deleted folder's file is removed");
    // Reuse the cached file after resubscription.
    let lists = s.upsert_folder("a", "Lists", Some("/"), None, true).unwrap();
    assert!(s.scan("a").unwrap().deleted.is_empty() && s.uploads("a").unwrap().is_empty());
    s.insert_headers(lists, &[parse_header(7, &raw, Some(1), raw.len() as u32, SEEN)]).unwrap();
    s.set_folder_state(lists, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    assert_eq!(s.relink(lists).unwrap(), 1);
    assert!(s.list(&[lists]).unwrap()[0].has_body);
    assert!(s.scan("a").unwrap().deleted.is_empty() && s.uploads("a").unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn unsupported_indexes_are_left_untouched() -> Result<()> {
    for version in [0, 1, 2, 3, 4, 5, 6, SCHEMA_VERSION + 1] {
        let dir = tempfile::tempdir()?;
        let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
        let db = Connection::open(paths.db())?;
        db.pragma_update(None, "user_version", version)?;
        db.execute_batch("CREATE TABLE messages (id INTEGER PRIMARY KEY, subject TEXT);
                              INSERT INTO messages VALUES (1, 'keep me')")?;
        drop(db);
        let before = std::fs::read(paths.db())?;
        let blobs = dir.path().join("blobs");
        std::fs::create_dir(&blobs)?;
        std::fs::write(blobs.join("example"), b"keep")?;

        let error = Store::open(&paths).err().expect("unsupported database opened").to_string();
        match version {
            0 => assert!(error.contains("nonempty"), "{error}"),
            SCHEMA_VERSION.. => assert!(error.contains("newer version"), "{error}"),
            _ => assert!(error.contains(&format!("version {version}.")), "{error}"),
        }
        assert!(Store::open_reader(&paths).is_err());
        assert_eq!(std::fs::read(paths.db())?, before);
        assert_eq!(std::fs::read(blobs.join("example"))?, b"keep");
    }
    Ok(())
}

#[test]
fn failed_schema_setup_rolls_back_earlier_changes() -> Result<()> {
    let mut db = Connection::open_in_memory()?;
    db.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    // The last setup step cannot index this incomplete outbox.
    db.execute_batch("CREATE TABLE outbox (id INTEGER PRIMARY KEY); INSERT INTO outbox VALUES (1)")?;
    assert!(initialize_schema(&mut db).is_err());
    assert_eq!(db.query_row("SELECT count(*) FROM sqlite_schema WHERE name='messages'", [], |r| r.get::<_, i64>(0))?, 0);
    assert_eq!(db.query_row("SELECT id FROM outbox", [], |r| r.get::<_, i64>(0))?, 1);
    Ok(())
}

#[test]
fn empty_index_initializes_once_and_keeps_sync_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
    drop(Connection::open(paths.db())?);
    let mut store = Store::open(&paths)?;
    assert_eq!(store.db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?, SCHEMA_VERSION);
    let folder = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    add(&mut store, folder, 1, &msg(1, "first"), 0);
    let first = store.ids_for_uids(folder, &[1])?[0];
    store.discard(first)?;
    store.set_state("a", "rules_mark", Some(&first.to_string()))?;
    drop(store);

    let mut store = Store::open(&paths)?;
    assert_eq!(store.state("a", "rules_mark")?, Some(first.to_string()));
    add(&mut store, folder, 2, &msg(2, "next"), 0);
    assert!(store.ids_for_uids(folder, &[2])?[0] > first);
    Ok(())
}

#[test]
fn reset_matches_adopted_files_without_message_id_by_content() {
    let (mut s, dir) = temp_store("reset-adopted");
    let f = s.upsert_folder("a", "Drafts", None, None, true).unwrap();
    let raw = b"From: me@example.org\r\nSubject: draft\r\n\r\ntext\r\n";
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    std::fs::write(s.dir(f).unwrap().join("new/external"), raw).unwrap();
    s.scan("a").unwrap();
    add(&mut s, f, 1, raw, 0);
    s.reset_folder(f).unwrap();
    let other = b"Subject: other\r\n\r\nother\r\n";
    s.insert_headers(f, &[parse_header(1, other, None, other.len() as u32, 0)]).unwrap();
    assert_eq!(s.relink(f).unwrap(), 0, "a reused UID cannot identify the file");
    s.set_folder_state(f, FolderState { uidvalidity: 2, ..Default::default() }).unwrap();
    s.scan("a").unwrap();
    assert!(s.uploads("a").unwrap().is_empty());
    add(&mut s, f, 2, raw, FLAGGED);
    let files = maildir::list(&s.dir(f).unwrap()).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].uid(), Some(2));
    assert_eq!(files[0].flags(), FLAGGED);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn relink_keeps_messages_sharing_a_message_id() {
    let (mut s, dir) = temp_store("dupid");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    let raw = msg(5, "same id");
    add(&mut s, f, 5, &raw, SEEN);
    add(&mut s, f, 6, &raw, SEEN);  // Resends can share a Message-ID across distinct UIDs.
    drop(s);
    std::fs::remove_file(dir.join("thurn.db")).unwrap();
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    s.insert_headers(f, &[parse_header(5, &raw, Some(1), raw.len() as u32, SEEN), parse_header(6, &raw, Some(1), raw.len() as u32, SEEN)])
        .unwrap();
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    assert_eq!(s.relink(f).unwrap(), 2, "both files linked, neither removed");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn opening_at_the_same_time() {
    let (s, dir) = temp_store("race");
    drop(s);
    // Recreate a schema from before these columns existed.
    let db = Connection::open(dir.join("thurn.db")).unwrap();
    db.execute_batch(
        "DROP TRIGGER changes_check_update; DROP INDEX messages_by_domain; ALTER TABLE messages DROP COLUMN sender_domain;
             ALTER TABLE checks DROP COLUMN new_sender;",
    )
    .unwrap();
    drop(db);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let opens: Vec<_> = (0..8).map(|_| {
        let p = paths.clone();
        std::thread::spawn(move || Store::open(&p).map(|_| ()).map_err(|e| e.to_string()))
    }).collect();
    for t in opens {
        assert_eq!(t.join().unwrap(), Ok(()));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn muted_threads_and_blocked_senders() {
    let (s, dir) = temp_store("mute");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let mk = |uid: u32, id: &str, refs: &str, from: &str, received: i64| {
        let raw = format!("From: X <{from}>\r\nSubject: s\r\nMessage-ID: <{id}>\r\nReferences: {refs}\r\n\r\nhi\r\n");
        parse_header(uid, raw.as_bytes(), Some(received), 10, 0)
    };
    s.insert_headers(inbox, &[mk(1, "root@x", "", "a@x.example", 100)]).unwrap();
    s.set_muted(&["root@x".into()], true).unwrap();
    s.insert_headers(inbox, &[mk(2, "r1@x", "<root@x>", "b@x.example", 200), mk(3, "other@x", "", "c@x.example", 200)]).unwrap();
    // Later replies must inherit the mute.
    s.insert_headers(inbox, &[mk(4, "r2@x", "<r1@x>", "d@x.example", 300)]).unwrap();
    let flags = |uid| s.list(&[inbox]).unwrap().into_iter().find(|r| r.message_id.as_deref() == Some(uid)).unwrap().flags;
    assert_ne!(flags("r1@x") & SEEN, 0, "reply in a muted thread arrives read");
    assert_ne!(flags("r2@x") & SEEN, 0, "and replies to it");
    assert_eq!(flags("other@x") & SEEN, 0, "other mail untouched");
    let pushed = s.merge_flags(inbox, &[(2, 0), (4, 0)], IdentityKind::Imap).unwrap();
    assert!([2, 4].iter().all(|u| pushed.iter().any(|(t, a, r)| (t.uid, *a, *r) == (*u, SEEN, 0))));
    assert!(s.is_muted("r1@x").unwrap());
    // Blocking affects only subsequent arrivals.
    s.set_blocked("spam@bad.example", true).unwrap();
    let now = jiff::Timestamp::now().as_second();
    s.insert_headers(inbox, &[mk(5, "old@x", "", "spam@bad.example", now - 3600), mk(6, "new@x", "", "SPAM@bad.example", now + 5)]).unwrap();
    let ids = s.blocked_in_inbox("a").unwrap();
    assert_eq!(ids.len(), 1, "only the one after the block (address case ignored)");
    assert!(s.matching("from:", &ids).unwrap().is_empty());
    s.set_blocked("spam@bad.example", false).unwrap();
    assert!(s.blocked_in_inbox("a").unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

fn followup_store() -> Result<(tempfile::TempDir, Store, i64)> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
    let store = Store::open(&paths)?;
    let f = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    Ok((dir, store, f))
}

#[test]
fn transaction_effects_fire_for_header_insert() -> Result<()> {
    let (dir, store, f) = followup_store()?;
    let signal = dir.path().join(Store::CALENDAR_SIGNAL);
    // Headers alone are not calendar objects. Queue an actual calendar
    // change in the same transaction and ensure the nested insert defers it.
    let write = |s: &Store| -> Result<()> {
        s.events_changed();
        s.insert_headers(f, &[parse_header(1, INVITE, None, 100, 0)])?;
        assert!(!signal.exists());
        Ok(())
    };
    let failed: Result<()> = store.transaction(|s| { write(s)?; anyhow::bail!("rollback") });
    assert!(failed.is_err() && !signal.exists());
    store.transaction(write)?;
    assert!(signal.exists());
    Ok(())
}

#[test]
fn write_inside_snapshot_is_rejected() -> Result<()> {
    let (_dir, store, f) = followup_store()?;
    let snapshot = store.snapshot()?;
    assert!(store.insert_headers(f, &[parse_header(1, INVITE, None, 100, 0)]).is_err());
    snapshot.commit()?;
    assert!(store.uids(f)?.is_empty());
    assert_eq!(store.insert_headers(f, &[parse_header(1, INVITE, None, 100, 0)])?, 1);
    Ok(())
}

#[test]
fn poisoned_download_lock_recovers() -> Result<()> {
    let (_dir, store, _) = followup_store()?;
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = lock(&store.downloads);
        panic!("interrupt worker")
    }));
    assert!(store.downloads.is_poisoned());
    store.transaction(|s| { s.incoming.borrow_mut().push(1); Ok(()) })?;
    assert!(!store.downloads.is_poisoned());
    Ok(())
}

#[test]
fn schema_revision_tracks_migrations() {
    let source = include_str!("schema.rs").replace("\r\n", "\n");
    let migration = source.split_once("fn update_schema(").unwrap().1;
    let hash = sha_hex([SCHEMA, migration, browse::THREAD_SCHEMA, outbox::SCHEMA, event_index::SCHEMA,
        marks::SCHEMA, sent_actions::SCHEMA].join("\n").replace("\r\n", "\n").as_bytes());
    assert_eq!((SCHEMA_REVISION, hash.as_str()), (1, "cc227504f3f7d4b94c6ca6cc7fa1488fcefb56a7155e6a70c53a8952d186dc3a"), "bump SCHEMA_REVISION and record the schema hash");
}

#[test]
fn open_migrates_when_revision_old() -> Result<()> {
    let (_dir, mut store, _) = followup_store()?;
    store.db.execute("UPDATE meta SET value='0:'||?1 WHERE key='schema_revision'",
        [store.db.pragma_query_value(None, "schema_version", |r| r.get::<_,i64>(0))?])?;
    assert!(!schema_current(&store.db)?);
    initialize_schema(&mut store.db)?;
    assert!(schema_current(&store.db)?);
    Ok(())
}

#[test]
fn draft_schedule_reads_bounded_header() -> Result<()> {
    let (dir, store, _) = followup_store()?;
    let path = dir.path().join("draft");
    std::fs::write(&path, vec![b'x'; 1024*1024])?;
    assert_eq!(store.draft_schedule_for_file(&path, Some("bad".into())), None);
    std::fs::write(&path, b"X-Thurn-Send-At: 100\r\n\r\nBody")?;
    assert_eq!(store.draft_schedule_for_file(&path, Some("bad".into())), None);
    assert_eq!(store.draft_schedule_for_file(&path, Some("new".into())), Some(DraftSchedule::NeedsReview));
    Ok(())
}

#[test]
fn list_search_and_row_agree() -> Result<()> {
    let (_dir, mut store, f) = followup_store()?;
    add(&mut store, f, 1, &msg(1, "sample"), FLAGGED);
    let rows = store.list(&[f])?;
    assert_eq!(rows, store.search("sample", Some(&[f]), 5)?);
    assert_eq!(store.row(rows[0].id)?.as_ref(), rows.first());
    Ok(())
}

#[test]
fn deliver_local_missing_special_returns_none() -> Result<()> {
    let (_dir, store, _) = followup_store()?;
    assert!(store.deliver_local("a", "sent", INVITE, 0)?.is_none());
    Ok(())
}

#[test]
fn download_counts_match_lists() -> Result<()> {
    let (_dir, store, f) = followup_store()?;
    let headers: Vec<_> = (1..=5).map(|n| parse_header(n, &msg(n, "sample"), Some(n.into()), n*10, 0)).collect();
    store.insert_headers(f, &headers)?;
    store.db.execute("UPDATE messages SET body_state=uid-1 WHERE uid<=4", [])?;
    for partial in [false, true] {
        let due = store.downloads_due(f, None, 100, 10, partial)?;
        assert_eq!(store.body_count(f, None, 100, partial)?, due.len());
        let mut items = due.iter().map(|&(uid,_,size)| (uid,size)).collect::<Vec<_>>();
        items.sort();
        assert_eq!(items, if partial { vec![(4,40)] } else { vec![(1,10),(5,50)] });
        store.defer_body(f, items[0].0)?;
        assert_eq!(store.body_count(f, None, 100, partial)?, due.len());
        assert_eq!(store.downloads_due(f, None, 100, 10, partial)?.len(), due.len()-1);
    }
    Ok(())
}

#[test]
fn changes_cover_edges() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE changes(seq INTEGER)")?;
    assert!(!changes_cover(&db, 2)?);
    db.execute("INSERT INTO changes VALUES(4)", [])?;
    assert!(!changes_cover(&db, 2)?);
    assert!(changes_cover(&db, 3)?);
    Ok(())
}

#[test]
fn nested_writes_rollback_and_current_schema_needs_no_writer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
    let store = Store::open(&paths)?;
    let f = store.upsert_folder("a", "INBOX", None, None, true)?;
    let write = |s: &Store| -> Result<()> {
        s.insert_headers(f, &[parse_header(1, b"Subject: test\n\n", None, 1, 0)])?;
        s.transaction(|s| s.set_flag(s.ids_for_uids(f, &[1])?[0], SEEN, true))
    };
    let failed: Result<()> = store.transaction(|s| { write(s)?; anyhow::bail!("rollback") });
    assert_eq!(failed.unwrap_err().to_string(), "rollback");
    assert!(store.uids(f)?.is_empty());
    let mut store = store;
    let commits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = commits.clone();
    store.db.commit_hook(Some(move || { count.fetch_add(1, std::sync::atomic::Ordering::Relaxed); false }))?;
    store.transaction(write)?;
    assert_eq!(commits.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(store.list(&[f])?[0].flags & SEEN, SEEN);
    let _writer = rusqlite::Transaction::new_unchecked(&store.db, rusqlite::TransactionBehavior::Immediate)?;
    let mut db = Connection::open(paths.db())?;
    db.busy_timeout(std::time::Duration::ZERO)?;
    initialize_schema(&mut db)?;
    assert_eq!(db.total_changes(), 0);
    for (dir, local) in [("/a", true), (r"\a", true), (r"C:\a", true), ("Z:/a", true), ("C:a", false), ("1:/x", false), ("mail", false)] {
        assert_eq!(db.query_row("SELECT is_local_dir(?1)", [dir], |r| r.get::<_, bool>(0))?, local);
    }
    Ok(())
}

#[test]
fn reopening_keeps_added_columns() {
    let (s, dir) = temp_store("reopen");
    drop(s);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).expect("second open: columns added once only");
    assert_eq!(s.count_from_domain("example.com", i64::MAX).unwrap(), 0);
    drop(s);
    let _ = std::fs::remove_dir_all(dir);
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
    cmd.args(["--ignored", "--exact", "store::tests::train_in_child"]).env("THURN_TRAIN_TEST", &dir);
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
    for version in [0, 1] {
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

/// Recover an interrupted rebuild by relinking cached bytes and dropping obsolete duplicates.
#[test]
fn interrupted_rebuild_heals_on_scan() {
    let (mut s, dir) = temp_store("heal");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    let (r5, r6) = (msg(5, "five"), msg(6, "six"));
    add(&mut s, f, 5, &r5, SEEN);
    add(&mut s, f, 6, &r6, SEEN);
    drop(s);
    std::fs::remove_file(dir.join("thurn.db")).unwrap();
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    // Simulate a crash after header sync but before linking cached bodies.
    s.insert_headers(f, &[parse_header(5, &r5, Some(1), r5.len() as u32, SEEN), parse_header(6, &r6, Some(2), r6.len() as u32, SEEN)])
        .unwrap();
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    let id6 = s.ids_for_uids(f, &[6]).unwrap()[0];
    s.store_body(f, 6, &r6).unwrap();
    let files = |d: &std::path::Path| std::fs::read_dir(d.join("cur")).map(|r| r.count()).unwrap_or(0) + std::fs::read_dir(d.join("new")).map(|r| r.count()).unwrap_or(0);
    let fdir = s.dir(f).unwrap();
    assert_eq!(files(&fdir), 3, "two old files + one new download");
    let c = s.scan("a").unwrap();
    let up = s.uploads("a").unwrap().len();
    assert!(c.warnings.is_empty() && c.deleted.is_empty() && up == 0, "{:?} deleted {:?} uploads {up}", c.warnings, c.deleted);
    assert_eq!(files(&fdir), 2, "the stale duplicate of 6 is gone");
    assert!(s.list(&[f]).unwrap().iter().all(|r| r.has_body), "5 is linked again");
    let _ = id6;
    let _ = std::fs::remove_dir_all(dir);
}
