use super::*;
use super::test_support::*;

#[test]
fn receiving_account_and_calendar_ownership_limit_matching() -> Result<()> {
    let (cfg, paths, store) = two_accounts("matching");
    let make = |account, url, readonly, delegated| -> Result<i64> {
        let id = store.upsert_calendar(account, url, "Calendar", "", readonly, delegated)?;
        store.put_event(id, "event", "1", REQ)?;
        Ok(id)
    };
    make("b", "/other", false, false)?;
    make("a", "/delegated", false, true)?;
    make("a", "/readonly", true, false)?;
    make(calendar::SUBSCRIPTIONS, "/feed", true, false)?;
    let one = make("a", "/mine", false, false)?;
    assert_eq!(existing(&cfg, &store, "a", "inv1")?.len(), 1);
    let two = make("a", "/second", false, false)?;
    assert_eq!(existing(&cfg, &store, "a", "inv1")?.len(), 2);
    let mut inv = parse(REQ).unwrap();
    inv.receiving_account = "a".into();
    assert_eq!(selected_event(&cfg, &store, &inv, one)?.1.id, one);
    assert_eq!(selected_event(&cfg, &store, &inv, two)?.1.id, two);
    inv.receiving_account = "b".into();
    assert!(selected_event(&cfg, &store, &inv, one).is_err());
    // Standalone DAV calendars can share an identity with a mail account.
    let alone = make("standalone", "/standalone", false, false)?;
    assert_eq!(existing(&cfg, &store, "a", "inv1")?.len(), 3);
    assert!(existing(&cfg, &store, "b", "inv1")?.iter().all(|(_, c)| c.account == "b"));
    inv.receiving_account = "a".into();
    assert_eq!(selected_event(&cfg, &store, &inv, alone)?.1.id, alone);
    inv.receiving_account = "b".into();
    assert!(selected_event(&cfg, &store, &inv, alone).is_err());
    drop(store);
    std::fs::remove_dir_all(&paths.data_dir)?;
    Ok(())
}
