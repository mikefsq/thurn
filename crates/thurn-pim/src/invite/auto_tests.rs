use super::*;
use super::test_support::*;

#[test]
fn migration_preserves_handled_mail_and_rechecks_calendar_ownership() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
    let store = Store::open(&paths)?;
    let id = store.upsert_calendar("a", "/before", "Before", "", false, false)?;
    drop(store);
    rusqlite::Connection::open(paths.db())?.execute_batch(
        // The pre-delegation schema also predates the trigger that reads this column.
        "DROP TRIGGER private_collections_calendars_UPDATE;
             ALTER TABLE calendars DROP COLUMN delegated;
             DROP TABLE applied;
             CREATE TABLE applied (file TEXT PRIMARY KEY);
             INSERT INTO applied VALUES (''), ('old.ics');"
    )?;
    let store = Store::open(&paths)?;
    let cfg: Config = toml::from_str("")?;
    assert!(store.applied()?.contains("old.ics") && store.applied()?.contains(""));
    assert!(!eligible(&cfg, &calendar::calendars(&store)?[0], "a"));
    let before = store.private_revisions()?["collections"];
    assert_eq!(store.upsert_calendar("a", "/before", "Before", "", false, false)?, id);
    assert!(store.private_revisions()?["collections"] > before);
    assert!(eligible(&cfg, &calendar::calendars(&store)?[0], "a"));
    Ok(())
}

#[test]
fn auto_apply_retries_and_records_terminal_outcomes() -> Result<()> {
    let (mut cfg, paths, mut store) = two_accounts("retry");
    cfg.calendar.auto_apply = true;
    cfg.accounts[1].cal.as_mut().unwrap().mail_accounts.push("a".into());
    let run = || crate::send::block_on(auto_apply(&cfg, &paths));
    let state = |file: &str| -> rusqlite::Result<(String, i64, String)> {
        rusqlite::Connection::open(paths.db())?.query_row("SELECT outcome, tries, reason FROM applied WHERE file=?1", [file],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    };
    std::fs::create_dir_all(paths.invites())?;
    std::fs::write(paths.invites().join("old.ics"), REQ)?;
    run()?;
    assert_eq!(state("old.ics")?.0, "baseline");
    let cal = store.upsert_calendar("b", "/associated", "Associated", "", false, false)?;
    let old = REQ.replace("alice@example.com", "me@a.example");
    store.put_event(cal, "event", "1", &old)?;
    let response = old.replace("METHOD:REQUEST", "METHOD:REPLY").replace("PARTSTAT=ACCEPTED:mailto:bob", "PARTSTAT=DECLINED:mailto:bob");
    receive(&mut store, "a", "INBOX", Some("inbox"), 10, &invitation_mail("retry@x", "bob@example.com", true, &[&response]));
    let name = queued(&paths, &store, "a", "retry@x")[0].0.clone();
    // This account has no calendar transport. A write fails before any request.
    run()?;
    assert_eq!(state(&name)?.0, "retry");
    assert_eq!(state(&name)?.1, 1);
    // A concurrent calendar sync brings in the same answer. The retry is now idempotent.
    store.put_event(cal, "event", "2", &old.replace("PARTSTAT=ACCEPTED:mailto:bob", "PARTSTAT=DECLINED:mailto:bob"))?;
    assert_eq!(run()?.len(), 1);
    assert_eq!(state(&name)?.0, "applied");
    assert!(run()?.is_empty());
    std::fs::create_dir(paths.invites().join("unreadable.ics"))?;
    for _ in 0..6 { run()?; }
    let (outcome, tries, reason) = state("unreadable.ics")?;
    assert_eq!((outcome.as_str(), tries), ("failed", 5));
    assert!(reason.contains("Cannot read"));
    Ok(())
}
