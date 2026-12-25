use crate::store::{*, test_util::*};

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
fn schema_revision_tracks_migrations() {
    let source = include_str!("../schema.rs").replace("\r\n", "\n");
    let migration = source.split_once("fn update_schema(").unwrap().1;
    let hash = sha_hex([SCHEMA, migration, browse::THREAD_SCHEMA, outbox::SCHEMA, event_index::SCHEMA,
        marks::SCHEMA, sent_actions::SCHEMA, contact_index::SCHEMA, include_str!("../sync_work.sql")].join("\n").replace("\r\n", "\n").as_bytes());
    assert_eq!((SCHEMA_REVISION, hash.as_str()), (13, "5ca0cb44ef7a6705de0616b457dd615f2d61209b073edb54ff45b676cbc6999b"), "bump SCHEMA_REVISION and record the schema hash");
}

#[test]
fn graph_cache_upgrade_preserves_remote_ids() -> Result<()> {
    let (_dir, mut store, folder) = followup_store()?;
    let uid = store.uid_for(folder, "immutable")?;
    store.db.execute_batch("DROP TABLE graph_message_properties")?;
    store.db.execute("UPDATE meta SET value='10:'||?1 WHERE key='schema_revision'",
        [store.db.pragma_query_value(None, "schema_version", |r| r.get::<_, i64>(0))?])?;
    initialize_schema(&mut store.db)?;
    assert_eq!(store.uid_for_existing(folder, "immutable")?, Some(uid));
    assert_eq!(store.graph_properties(folder, "immutable", "version")?, None);
    store.cache_graph_properties(folder, &[(uid, "version".into(), "[]".into())])?;
    assert_eq!(store.graph_properties(folder, "immutable", "version")?.as_deref(), Some("[]"));
    Ok(())
}

#[test]
fn existing_schedules_survive_retry_deadline_migration() -> Result<()> {
    let (_dir, mut store, _) = followup_store()?;
    store.db.execute_batch("ALTER TABLE outbox DROP COLUMN retry_at;
        INSERT INTO outbox(account,draft_id,digest,send_at,state) VALUES('a','m','digest',123,'scheduled')")?;
    store.db.execute("UPDATE meta SET value='3:'||?1 WHERE key='schema_revision'",
        [store.db.pragma_query_value(None, "schema_version", |r| r.get::<_, i64>(0))?])?;
    initialize_schema(&mut store.db)?;
    assert_eq!(outbox::next_due(&store, "a")?, Some(123));
    store.db.execute("UPDATE outbox SET retry_at=456", [])?;
    initialize_schema(&mut store.db)?;
    assert_eq!(outbox::next_due(&store, "a")?, Some(456));
    Ok(())
}

#[test]
fn open_migrates_when_revision_old() -> Result<()> {
    let (_dir, mut store, _) = followup_store()?;
    store.db.execute_batch("DROP INDEX messages_dirty_flags; DROP TRIGGER snippet_evicted; DROP TABLE message_snippets")?;
    store.db.execute("UPDATE meta SET value='1:'||?1 WHERE key='schema_revision'",
        [store.db.pragma_query_value(None, "schema_version", |r| r.get::<_,i64>(0))?])?;
    assert!(!schema_current(&store.db)?);
    initialize_schema(&mut store.db)?;
    assert!(schema_current(&store.db)?);
    store.db.prepare("SELECT message, excerpt FROM message_snippets")?;
    // The matching schema cookie alone must not skip sync_work.sql.
    store.db.prepare("SELECT folder_id FROM messages INDEXED BY messages_dirty_flags WHERE flags != synced_flags")?;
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
fn private_sync_revision_counters_follow_committed_changes_only()->Result<()>{
    let (db,_dir)=temp_store("sync-clocks");
    let clocks=db.private_revisions()?;
    assert!(db.transaction::<()>(|s| {s.set_vip("v@example.org",true)?; anyhow::bail!("rollback")}).is_err());
    db.set_state("","private.sync.v1.mock",Some("bookkeeping"))?;
    assert_eq!(db.private_revisions()?,clocks);
    db.set_vip("v@example.org",true)?;
    db.set_state("","tasks.definitions.v1",Some("{}"))?;
    let changed=db.private_revisions()?;
    assert_eq!(changed["annotations"],1);
    assert_eq!(changed["tasks"],1);
    db.set_state("","tasks.definitions.v1",Some("{}"))?;
    assert_eq!(db.private_revisions()?,changed);
    db.db.execute_batch("INSERT INTO calendars(account,url,name) VALUES('provider','test','Calendar')")?;
    let before=db.private_revisions()?;
    db.db.execute_batch("UPDATE calendars SET token='new',ctag='new',name='Calendar'")?;
    assert_eq!(db.private_revisions()?,before);
    db.db.execute_batch("UPDATE calendars SET visible=0")?;
    assert_eq!(db.private_revisions()?["collections"],before["collections"]+1);
    Ok(())
}
