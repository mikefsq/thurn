use super::*;
use super::test_util::*;

#[test]
fn graph_properties_are_bound_to_folder_identity_and_version() -> Result<()> {
    let (s, _dir) = temp_store("graph-properties");
    let a = s.upsert_folder("test", "a", None, None, true)?;
    let b = s.upsert_folder("test", "b", None, None, true)?;
    let uid = s.uid_for(a, "msg")?;
    s.uid_for(b, "msg")?;
    s.cache_graph_properties(a, &[(uid, "v1".into(), "[]".into())])?;
    assert_eq!(s.graph_properties(a, "msg", "v1")?.as_deref(), Some("[]"));
    assert_eq!(s.graph_properties(b, "msg", "v1")?, None);
    assert_eq!(s.graph_properties(a, "msg", "v2")?, None);
    s.drop_rid(a, uid)?;
    s.uid_for(a, "msg")?;
    assert_eq!(s.graph_properties(a, "msg", "v1")?, None);
    Ok(())
}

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
fn deliver_local_missing_special_returns_none() -> Result<()> {
    let (_dir, store, _) = followup_store()?;
    assert!(store.deliver_local("a", "sent", INVITE, 0)?.is_none());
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
