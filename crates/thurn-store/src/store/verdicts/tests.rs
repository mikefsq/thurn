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
