use super::*;
use thurn_ical::ical;
use super::test_support::*;

#[test]
fn manual_reply_changes_only_the_verified_attendee() -> Result<()> {
    let (cfg, paths, mut store) = two_accounts("manual-reply");
    let cal = store.upsert_calendar(crate::config::LOCAL_PIM, "/local", "Local", "", false, false)?;
    let saved = REQ.replace("alice@example.com", "me@a.example");
    store.put_event(cal, "event", "1", &saved)?;
    let reply = saved.replace("METHOD:REQUEST", "METHOD:REPLY")
        .replace("PARTSTAT=ACCEPTED", "PARTSTAT=DECLINED")
        .replace("PARTSTAT=NEEDS-ACTION", "PARTSTAT=DECLINED");
    for (uid, trusted) in [(1, false), (2, true)] {
        let raw = invitation_mail(&format!("reply{uid}@x"), "bob@example.com", trusted, &[&reply]);
        let folder = receive(&mut store, "a", "INBOX", None, uid, &raw);
        let mut inv = find(&raw, "a").unwrap();
        inv.check_message(&cfg, &store, store.ids_for_uids(folder, &[uid])?[0]);
        let original = selected_event(&cfg, &store, &inv, cal)?.0;
        let result = crate::send::block_on(apply_change(&cfg, &paths, &inv, cal, Some(&original)));
        if !trusted {
            assert!(result.unwrap_err().to_string().contains("didn't confirm"));
            assert_eq!(store.events(Some(cal))?[0].data, saved);
            assert_eq!(selected_event(&cfg, &store, &inv, cal)?.0, original);
        } else {
            result?;
            let updated = selected_event(&cfg, &store, &inv, cal)?.0;
            let event = updated.ical.children_named("VEVENT").next().unwrap();
            assert_eq!(my_partstat(event, "bob@example.com").as_deref(), Some("DECLINED"));
            assert_eq!(my_partstat(event, "me@gmail.example").as_deref(), Some("NEEDS-ACTION"));
        }
    }
    drop(store);
    std::fs::remove_dir_all(paths.data_dir)?;
    Ok(())
}

#[test]
fn manual_changes_require_the_original_verified_message_and_eligible_target() -> Result<()> {
    let (mut cfg, paths, mut store) = two_accounts("manual");
    let local = store.upsert_calendar(crate::config::LOCAL_PIM, "/local", "Local", "", false, false)?;
    let other = store.upsert_calendar("b", "/other", "Other", "", false, false)?;
    for cal in [local, other] { store.put_event(cal, "event", "1", REQ)?; }
    let cancel = REQ.replace("METHOD:REQUEST", "METHOD:CANCEL");
    let raw = invitation_mail("cancel@x", "alice@example.com", true, &[&cancel]);
    let folder = receive(&mut store, "a", "INBOX", None, 1, &raw);
    let row = store.ids_for_uids(folder, &[1])?[0];
    let mut inv = find(&raw, "a").unwrap();
    let apply = |cfg: &Config, inv: &Invite, cal, expected| crate::send::block_on(apply_change(cfg, &paths, inv, cal, expected));
    assert!(apply(&cfg, &inv, local, None).is_err());
    inv.check_message(&cfg, &store, row);
    let original = selected_event(&cfg, &store, &inv, local)?.0;
    inv.check_change(&cfg, &original)?;
    assert!(apply(&cfg, &inv, other, None).is_err());
    cfg.accounts[1].cal.as_mut().unwrap().mail_accounts.push("a".into());
    let associated = selected_event(&cfg, &store, &inv, other)?.0;
    inv.check_change(&cfg, &associated)?;
    cfg.accounts[1].cal.as_mut().unwrap().mail_accounts.clear();
    assert!(apply(&cfg, &inv, other, None).is_err());
    let mut wrong = inv.clone();
    wrong.receiving_account = "b".into();
    assert!(apply(&cfg, &wrong, local, None).is_err());
    let mut changed = inv.clone();
    changed.ical = parse(REQ).unwrap().ical;
    assert!(apply(&cfg, &changed, local, None).is_err());
    let mut incomplete = match preview(&invitation_mail("cancel@x", "alice@example.com", true,
        &[cancel.split("END:VCALENDAR").next().unwrap()]), "a").unwrap() {
        InvitationPreview::Incomplete(i) => i, _ => panic!("expected incomplete"),
    };
    incomplete.check_message(&cfg, &store, row);
    assert!(apply(&cfg, &incomplete, local, None).is_err());
    store.put_event(local, "event", "2", REQ)?;
    assert!(apply(&cfg, &inv, local, Some(&original)).unwrap_err().to_string().contains("calendar changed"));
    store.put_event(local, "event", "3", &REQ.replace("SEQUENCE:0", "SEQUENCE:1"))?;
    assert!(apply(&cfg, &inv, local, None).unwrap_err().to_string().contains("older"));
    store.put_event(local, "event", "4", REQ)?;
    let forged = invitation_mail("cancel@x", "alice@example.com", true, &[&cancel.replace("Board", "Changed")]);
    store.store_body(folder, 1, &forged)?;
    assert!(apply(&cfg, &inv, local, None).is_err());
    assert_eq!(selected_event(&cfg, &store, &inv, local)?.0.ical, original.ical);
    store.store_body(folder, 1, &raw)?;
    apply(&cfg, &inv, local, None)?;
    assert!(store.events(Some(local))?.is_empty());
    assert_eq!(store.events(Some(other))?.len(), 1);
    drop(store);
    std::fs::remove_dir_all(&paths.data_dir)?;
    Ok(())
}
#[test]
fn preview_distinguishes_saved_copies_and_never_overwrites_a_late_arrival() -> Result<()> {
    let (cfg, paths, store) = two_accounts("destinations");
    let id = store.upsert_calendar("a", "/mine", "Mine", "", false, false)?;
    let other = store.upsert_calendar("b", "/other", "Other", "", false, false)?;
    let shared = store.upsert_calendar("standalone", "/shared", "Shared", "", true, false)?;
    let mut inv = parse(REQ).unwrap();
    inv.receiving_account = "a".into();
    store.put_event(other, "copy", "1", REQ)?;
    store.put_event(id, "different", "1", &REQ.replace("UID:inv1", "UID:other"))?;
    let targets = destinations(&cfg, &store, "a", &inv.uid)?;
    assert!(matches!(targets.as_slice(), [(c, None)] if c.id == id));
    store.put_event(shared, "copy", "1", REQ)?;
    store.put_event(id, "copy", "1", &REQ.replace("Board meeting", "Saved title"))?;
    let targets = destinations(&cfg, &store, "a", &inv.uid)?;
    assert_eq!(targets.len(), 2);
    assert!(targets.iter().all(|(c, o)| (c.id == id || c.id == shared) && o.is_some()));
    let (cal, obj) = targets.iter().find(|(c, _)| c.id == id).unwrap();
    let obj = obj.as_ref().unwrap();
    assert_eq!(saved_occurrence(&inv, obj, Tz::UTC).unwrap().summary, "Saved title");
    assert!(!can_update(&cfg, &inv, cal, obj));
    let me = Addr { name: None, email: "me@a.example".into() };
    let err = crate::send::block_on(save_from_preview(&cfg, &paths, &inv, "a", &me, cal, None)).unwrap_err();
    assert!(err.to_string().contains("calendar changed"));
    let newer = parse(&REQ.replace("SEQUENCE:0", "SEQUENCE:1")).unwrap();
    assert!(!can_update(&cfg, &newer, cal, obj), "newer, but not from a confirmed message");
    assert!(update_refused(&cfg, &newer, cal, obj).is_some());
    Ok(())
}

#[test]
fn opens_the_rescheduled_occurrence_by_its_original_slot() {
    let master = REQ.replace("SUMMARY:Board meeting", "RRULE:FREQ=WEEKLY;COUNT=3\r\nSUMMARY:Board meeting");
    let moved = REQ.replace("DTSTART:", "RECURRENCE-ID:20261217T220000Z\r\nDTSTART:")
        .replace("20261210", "20261219").replace("Board meeting", "Moved");
    let inv = parse(&moved).unwrap();
    let mut ical = calendar::parse_ical(&master).unwrap();
    ical.children.push(inv.ical.children_named("VEVENT").next().unwrap().clone());
    let object = Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: String::new(), etag: String::new(), ical };
    let occ = saved_occurrence(&inv, &object, Tz::UTC).unwrap();
    assert_eq!(occ.summary, "Moved");
    assert_eq!(occ.start, inv.start.unwrap());
}

#[test]
fn reply_creates_only_the_senders_occurrence_exception() -> Result<()> {
    let text = REQ.replace("SUMMARY:Board meeting", "RRULE:FREQ=WEEKLY;COUNT=3\r\nSUMMARY:Board meeting");
    let o = Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: "event".into(), etag: "1".into(), ical: ical::parse(&text).unwrap() };
    let part = REQ.replace("METHOD:REQUEST", "METHOD:REPLY")
        .replace("SUMMARY:", "RECURRENCE-ID:20261217T220000Z\r\nSUMMARY:")
        .replace("PARTSTAT=ACCEPTED:mailto:bob", "PARTSTAT=DECLINED:mailto:bob")
        .replace("PARTSTAT=NEEDS-ACTION:mailto:me", "PARTSTAT=DECLINED:mailto:me");
    let mail = invitation_mail("reply@x", "bob@example.com", false, &[&part]);
    let inv = find(&mail, "a").unwrap();
    let (root, _) = reply_update(&o, &inv, inv.sender.as_deref().unwrap())?;
    let events: Vec<_> = root.children_named("VEVENT").collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0], o.ical.children_named("VEVENT").next().unwrap());
    assert_eq!(events[1].text("RECURRENCE-ID"), "20261217T220000Z");
    assert_eq!(events[1].text("DTEND"), "20261217T230000Z");
    assert_eq!(my_partstat(events[1], "bob@example.com").as_deref(), Some("DECLINED"));
    assert_eq!(my_partstat(events[1], "me@gmail.example").as_deref(), Some("NEEDS-ACTION"));
    let o = Object { ical: root.clone(), ..o };
    assert_eq!(reply_update(&o, &inv, "bob@example.com")?.0, root);
    for invalid in [part.replace("20261217T220000Z", "invalid"), part.replace("20261217T220000Z", "20261218T220000Z"), part.replace("SEQUENCE:0", "SEQUENCE:2")] {
        assert!(reply_update(&o, &parse(&invalid).unwrap(), "bob@example.com").is_err());
    }
    Ok(())
}
#[test]
fn only_the_organizer_advances_a_stored_sequence() -> Result<()> {
    let (cfg, paths, _) = two_accounts("sequence");
    let mut ev = ical::parse(REQ).unwrap().children_named("VEVENT").next().unwrap().clone();
    ev.set_raw("SEQUENCE", &[], "7");
    calendar::advance_if_organizer(&mut ev, cfg.account("a")?, &paths)?;
    assert_eq!(sequence(&ev)?, 7);
    ev.set_raw("ORGANIZER", &[], "mailto:me@a.example");
    calendar::advance_if_organizer(&mut ev, cfg.account("a")?, &paths)?;
    assert_eq!(sequence(&ev)?, 8);
    let o = Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: "event".into(), etag: "1".into(), ical: ical::parse(&REQ.replace("SEQUENCE:0", "SEQUENCE:7")).unwrap() };
    assert!(current_revision(&parse(&REQ.replace("SEQUENCE:0", "SEQUENCE:8")).unwrap(), &o, true)?);
    assert!(!current_revision(&parse(REQ).unwrap(), &o, false)?);
    Ok(())
}
#[test]
fn room_change_keeps_local_reminders_and_reply_omits_them() -> Result<()> {
    let (cfg, paths, store) = two_accounts("personal-reminders");
    crate::store::local_pim::create_calendar(&paths, "Home", "")?;
    let cal = calendar::visible_calendars(&store, &cfg)?.remove(0);
    let request = REQ.replace("me@gmail.example", "me@a.example")
        .replace("SUMMARY:", "RRULE:FREQ=WEEKLY;COUNT=4\r\nSUMMARY:");
    let mut old = ical::parse(&request.replace("-PT10M", "-P1D")).unwrap();
    old.remove("METHOD");
    let master = &old.children[0];
    let (start, len) = calendar::span(master).unwrap();
    let slot = |i: i64| calendar::key(start) + i * 7 * 86400;
    let mut muted = one_time(master, slot(1), len)?;
    muted.children.clear();
    let mut moved = one_time(master, slot(2), len)?;
    moved.children[0].set_raw("TRIGGER", &[], "-PT5M");
    moved.set_raw("DTSTART", &[], "20261224T210000Z");
    old.children.extend([muted, moved]);
    crate::store::local_pim::save_event(&paths, &cal, None, &old)?;
    let mut updated = ical::parse(&request.replace("-PT10M", "-PT15M").replace("SEQUENCE:0", "SEQUENCE:1")).unwrap();
    updated.children[0].set_text("LOCATION", "New room");
    let mut changed = one_time(&updated.children[0], slot(2), len)?;
    changed.set_raw("DTSTART", &[], "20261224T200000Z");
    updated.children.push(changed);
    let apply = |root: &Component| -> Result<Component> {
        let mut inv = parse(&root.to_string()).unwrap();
        inv.receiving_account = "a".into();
        // As if read from the organizer's confirmed message.
        inv.checked = Some(Ok((0, Source { account: "a".into(), sender: "alice@example.com".into() })));
        let me = Addr { email: "me@a.example".into(), name: None };
        crate::send::block_on(accept_into(&cfg, &paths, &inv, "a", &me, &cal, None, ""))?;
        Ok(selected_event(&cfg, &store, &inv, cal.id)?.0.ical)
    };
    let saved = apply(&updated)?;
    let alarm = |key| saved.children_named("VEVENT").find(|e| instance_of(e) == key).unwrap()
        .children_named("VALARM").map(|a| a.text("TRIGGER")).collect::<Vec<_>>();
    assert_eq!(alarm(None), ["-P1D"]);
    assert!(alarm(Some(slot(1))).is_empty());
    assert_eq!(alarm(Some(slot(2))), ["-PT5M"]);
    assert!(saved.children_named("VEVENT").all(|e| e.text("LOCATION") == "New room"));
    assert!(saved.to_string().contains("DTSTART:20261224T200000Z"));
    for method in ["REPLY", "REQUEST"] {
        let events = saved.children_named("VEVENT").map(itip_event).collect();
        assert!(!itip(method, &saved, events).to_string().contains("VALARM"));
    }
    updated.children = vec![one_time(&updated.children[0], slot(3), len)?];
    let single = apply(&updated)?;
    let added = single.children_named("VEVENT").find(|e| instance_of(e) == Some(slot(3))).unwrap();
    assert_eq!(added.children[0].text("TRIGGER"), "-P1D");
    Ok(())
}

#[test]
fn series_updates_preserve_personal_alarms_and_muted_slots() -> Result<()> {
    let request = REQ.replace("SUMMARY:", "RRULE:FREQ=WEEKLY;COUNT=4\r\nSUMMARY:");
    let mut old = Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: "url".into(), etag: "1".into(),
        ical: ical::parse(&request.replace("-PT10M", "-P1D")).unwrap() };
    let m = old.ical.children[0].clone();
    let (start, len) = calendar::span(&m).unwrap();
    let slot = |i: i64| calendar::key(start) + i * 7 * 86400;
    let mut muted = one_time(&m, slot(1), len)?;
    muted.children.clear();
    set_answer(&mut muted, "me@gmail.example", "ACCEPTED");
    let mut moved = one_time(&m, slot(2), len)?;
    moved.set_text("SUMMARY", "Old organizer exception");
    old.ical.children.extend([muted, moved, one_time(&m, slot(3), len)?]);
    let mut full = ical::parse(&request.replace("Board meeting", "Updated").replace("COUNT=4", "COUNT=3")).unwrap();
    keep_personal(&old, &mut full, "inv1", "me@gmail.example", true)?;
    assert_eq!(full.children.len(), 2);
    assert_eq!(full.children[0].children[0].text("TRIGGER"), "-P1D");
    assert_eq!(full.children[1].text("SUMMARY"), "Updated");
    assert_eq!(my_partstat(&full.children[1], "me@gmail.example").as_deref(), Some("ACCEPTED"));
    assert!(full.children[1].children.is_empty());
    assert!(itip_event(&full.children[0]).children.is_empty());
    let mut changes = Component::new("VCALENDAR");
    changes.children = vec![one_time(&m, slot(1), len)?, one_time(&m, slot(0), len)?];
    changes.children[1].children.clear();
    keep_personal(&old, &mut changes, "inv1", "me@gmail.example", false)?;
    assert!(changes.children[0].children.is_empty());
    assert_eq!(changes.children[1].children[0].text("TRIGGER"), "-P1D");
    Ok(())
}

#[test]
fn updates_keep_answers_unless_moved() {
    let mut old = ical::parse(REQ).unwrap();
    set_partstat(&mut old, "me@gmail.example", "ACCEPTED");
    let old = Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: "url".into(), etag: "1".into(), ical: old };
    // Renaming an event alone preserves the recipient's response.
    let mut new = ical::parse(&REQ.replace("Board meeting", "Board meeting (agenda)")).unwrap();
    keep_personal(&old, &mut new, "inv1", "me@gmail.example", true).unwrap();
    assert_eq!(my_partstat(new.children_named("VEVENT").next().unwrap(), "me@gmail.example").as_deref(), Some("ACCEPTED"));
    // A time change calls for a new response.
    let mut moved = ical::parse(&REQ.replace("20261210T220000Z", "20261211T220000Z")).unwrap();
    keep_personal(&old, &mut moved, "inv1", "me@gmail.example", true).unwrap();
    assert_eq!(my_partstat(moved.children_named("VEVENT").next().unwrap(), "me@gmail.example").as_deref(), Some("NEEDS-ACTION"));
}
