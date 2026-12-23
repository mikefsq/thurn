use crate::{Paths, addressbook, calendar, config::Config, store::{Store, local_pim::*}};
use anyhow::Result;
use thurn_ical::vcard::Card;

fn profile() -> Result<(tempfile::TempDir, Paths, Config)> {
    let dir = tempfile::tempdir()?;
    let paths = Paths {
        data_dir: dir.path().join("data"),
        config_file: dir.path().join("config.toml"),
    };
    let cfg = Config::load_for_setup(&paths.config_file)?;
    Ok((dir, paths, cfg))
}

#[test]
fn local_books_reject_stale_edits_and_partial_imports() -> Result<()> {
    let (_dir, paths, cfg) = profile()?;
    create_book(&paths, "Friends")?;
    let s = Store::open(&paths)?;
    assert!(has_collections(&s)?);
    assert!(addressbook::accounts(&cfg).is_empty());
    let b = &addressbook::books(&s, &cfg)?[0];
    rename_book(&paths, b, "Family")?;
    let mut card = Card::new("one", "Robin");
    save_card(&paths, b, None, &card)?;
    let e = &addressbook::entries(&s, std::slice::from_ref(b))?[0];
    card.set_text("FN", "Alex");
    save_card(&paths, b, Some(e), &card)?;
    assert!(delete_card(&paths, e).is_err());
    assert!(save_card(&paths, b, Some(e), &card).is_err());
    assert!(import_cards(&paths, b, vec![Card::new("two", "Two"), card.clone()]).is_err());
    assert_eq!(s.cards(Some(b.id))?.len(), 1);
    assert_eq!(addressbook::books(&s, &cfg)?[0].name, "Family");
    delete_book(&paths, b)?;
    assert!(s.cards(Some(b.id))?.is_empty());
    assert!(!has_collections(&s)?);
    create_book(&paths, "Friends")?;
    assert!(save_card(&paths, b, None, &card).is_err());
    assert!(delete_book(&paths, b).is_err());
    Ok(())
}

#[test]
fn calendar_import_reviews_series_and_checks_versions_inside_transaction() -> Result<()> {
    use crate::calendar::{parse_ical, review_import};
    let (_dir, paths, cfg) = profile()?;
    create_calendar(&paths, "Test", "")?;
    let s = Store::open(&paths)?;
    let c = &calendar::calendars(&s)?[0];
    let data = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:b\nSUMMARY:Series\nDTSTART:20261210T100000Z\nRRULE:FREQ=DAILY;COUNT=4\nEND:VEVENT\nBEGIN:VEVENT\nUID:b\nRECURRENCE-ID:20261211T100000Z\nDTSTART:20261211T120000Z\nEND:VEVENT\nBEGIN:VEVENT\nUID:bad\nEND:VEVENT\nEND:VCALENDAR";
    let plan = review_import(&s, c, parse_ical(data).unwrap())?;
    assert_eq!(plan.new_count(), 1);
    assert_eq!(plan.skipped.len(), 1);
    assert_eq!(crate::send::block_on(plan.apply(&cfg, &paths))?, 1);
    let with_task = data.replace("END:VCALENDAR", "BEGIN:VTODO\nUID:a\nSUMMARY:Task\nEND:VTODO\nEND:VCALENDAR");
    let plan = review_import(&s, c, parse_ical(&with_task).unwrap())?;
    assert_eq!(plan.replacements, ["Series"]);
    assert_eq!(plan.new_count(), 1);
    let fresh = review_import(&s, c, parse_ical(&data.replace("Series", "Changed")).unwrap())?;
    assert_eq!(fresh.replacements, ["Series → Changed"]);
    crate::send::block_on(fresh.apply(&cfg, &paths))?;
    assert!(crate::send::block_on(plan.apply(&cfg, &paths)).is_err());
    let saved = calendar::export_ics(&s, c)?;
    assert!(saved.contains("Changed") && !saved.contains("VTODO"));
    Ok(())
}

#[test]
fn local_calendar_move_rolls_back_on_stale_version() -> Result<()> {
    let (_dir, paths, cfg) = profile()?;
    create_calendar(&paths, "A", "#abcdef")?;
    create_calendar(&paths, "B", "")?;
    assert!(calendar::accounts(&cfg).is_empty());
    let s = Store::open(&paths)?;
    let cals = calendar::visible_calendars(&s, &cfg)?;
    let (a, b) = (&cals[0], &cals[1]);
    set_calendar(&paths, a, "Plans", "")?;
    let item = calendar::parse_ical("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:u1\r\nDTSTART:20270301T140000Z\r\nSUMMARY:One\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").unwrap();
    save_event(&paths, a, None, &item)?;
    let stale = &calendar::objects_in(&s, Some(a.id))?[0];
    save_event(&paths, a, Some(stale), &item)?;
    assert!(move_event(&paths, a, b, stale, &item).is_err());
    assert!(s.events(Some(b.id))?.is_empty());
    assert!(delete_event(&paths, a, stale).is_err());
    let fresh = &calendar::objects_in(&s, Some(a.id))?[0];
    move_event(&paths, a, b, fresh, &item)?;
    assert!(s.events(Some(a.id))?.is_empty());
    assert_eq!(s.events(Some(b.id))?.len(), 1);
    delete_calendar(&paths, b)?;
    assert!(s.events(None)?.is_empty());
    let plans = &calendar::visible_calendars(&s, &cfg)?[0];
    assert_eq!((&*plans.name, &*plans.color), ("Plans", "#abcdef"));
    Ok(())
}
