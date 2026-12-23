use super::*;
use thurn_ical::ical;
use super::test_support::*;

#[test]
fn an_invitation_is_verified_against_the_message_it_came_from() {
    let (cfg, paths, mut store) = two_accounts("source");
    receive(&mut store, "a", "INBOX", Some("inbox"), 1, &invitation_mail("one@x", "Alice <alice@example.com>", true, &[REQ]));
    let q = queued(&paths, &store, "a", "one@x");
    assert_eq!(q.len(), 1);
    let (file, bytes) = &q[0];
    assert_eq!(verify_source(&cfg, &store, file, bytes), Ok(Source { account: "a".into(), sender: "alice@example.com".into() }));
    let changed = [&bytes[..], b"X-ADDED:1\r\n"].concat();
    assert!(verify_source(&cfg, &store, file, &changed).unwrap_err().to_string().contains("queued file"));
    // Legacy or manually queued files may lack provenance.
    std::fs::write(paths.invites().join("one_x-1.ics"), bytes).unwrap();
    assert!(verify_source(&cfg, &store, "one_x-1.ics", bytes).unwrap_err().to_string().contains("before sources were recorded"));
    store.retain_folders("a", &[], &Default::default()).unwrap();
    assert!(verify_source(&cfg, &store, file, bytes).unwrap_err().to_string().contains("no longer"));
    let _ = std::fs::remove_dir_all(&paths.data_dir);
}

#[test]
fn the_same_message_id_in_two_accounts_is_two_invitations() {
    let (cfg, paths, mut store) = two_accounts("two-accounts");
    receive(&mut store, "a", "INBOX", Some("inbox"), 1, &invitation_mail("same@x", "alice@example.com", true, &[REQ]));
    // A matching Message-ID in another account cannot establish provenance.
    let forged = REQ.replace("Board meeting", "Board meeting (moved)");
    receive(&mut store, "b", "INBOX", Some("inbox"), 1, &invitation_mail("same@x", "mallory@example.com", false, &[&forged]));
    let (a, b) = (queued(&paths, &store, "a", "same@x"), queued(&paths, &store, "b", "same@x"));
    assert!(a.len() == 1 && b.len() == 1 && a[0].0 != b[0].0, "a file each: {a:?} {b:?}");
    assert_ne!(a[0].1, b[0].1, "each with its own message's part");
    assert_eq!(verify_source(&cfg, &store, &a[0].0, &a[0].1).unwrap().account, "a");
    assert!(verify_source(&cfg, &store, &b[0].0, &b[0].1).unwrap_err().to_string().contains("didn't confirm"));
    // Reject bytes copied under another account's queue filename.
    assert!(verify_source(&cfg, &store, &a[0].0, &b[0].1).is_err());
    assert!(verify_source(&cfg, &store, &b[0].0, &a[0].1).is_err());
    let _ = std::fs::remove_dir_all(&paths.data_dir);
}

#[test]
fn each_calendar_part_of_a_message_is_checked_as_itself() {
    let (cfg, paths, mut store) = two_accounts("two-parts");
    let second = REQ.replace("UID:inv1", "UID:inv2").replace("Board meeting", "Dinner");
    receive(&mut store, "a", "INBOX", Some("inbox"), 1, &invitation_mail("pair@x", "alice@example.com", true, &[REQ, &second]));
    let q = queued(&paths, &store, "a", "pair@x");
    assert_eq!(q.len(), 2);
    assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).is_ok() && verify_source(&cfg, &store, &q[1].0, &q[1].1).is_ok());
    // A matching message cannot authorize substitution of another MIME part.
    assert!(verify_source(&cfg, &store, &q[0].0, &q[1].1).unwrap_err().to_string().contains("queued file"));
    // Compare with the original MIME part even when the queue file matches its record.
    let third = REQ.replace("Board meeting", "Board meeting, now elsewhere");
    std::fs::write(paths.invites().join(&q[0].0), &third).unwrap();
    assert!(verify_source(&cfg, &store, &q[0].0, third.as_bytes()).is_err());
    let _ = std::fs::remove_dir_all(&paths.data_dir);
}

#[test]
fn an_invitation_is_not_verified_from_a_folder_you_put_mail_aside_in_or_from_an_unconfirmed_sender() {
    let (cfg, paths, mut store) = two_accounts("folders");
    for (uid, (folder, role)) in [("Junk", "junk"), ("Trash", "trash"), ("Sent", "sent"), ("Drafts", "drafts")].into_iter().enumerate() {
        let id = format!("{role}@x");
        receive(&mut store, "a", folder, Some(role), uid as u32 + 1, &invitation_mail(&id, "alice@example.com", true, &[REQ]));
        let q = queued(&paths, &store, "a", &id);
        assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).unwrap_err().to_string().contains(role), "{role}");
    }
    receive(&mut store, "a", "INBOX", Some("inbox"), 9, &invitation_mail("plain@x", "alice@example.com", false, &[REQ]));
    let q = queued(&paths, &store, "a", "plain@x");
    assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).unwrap_err().to_string().contains("didn't confirm"));
    // A trashed copy suppresses automatic processing of duplicates.
    let raw = invitation_mail("copy@x", "alice@example.com", true, &[REQ]);
    receive(&mut store, "a", "INBOX", Some("inbox"), 10, &raw);
    receive(&mut store, "a", "Archive", Some("archive"), 1, &raw);
    let q = queued(&paths, &store, "a", "copy@x");
    assert_eq!(q.len(), 1);
    assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).is_ok());
    receive(&mut store, "a", "Trash", Some("trash"), 20, &raw);
    assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).is_err());
    let _ = std::fs::remove_dir_all(&paths.data_dir);
}

#[test]
fn an_answer_counts_for_the_attendee_who_sent_it() {
    let root = ical::parse(REQ).unwrap();
    // A reply from Bob cannot also set the recipient's status.
    let reply = parse(&REQ.replace("METHOD:REQUEST", "METHOD:REPLY").replace("PARTSTAT=ACCEPTED:mailto:bob", "PARTSTAT=DECLINED:mailto:bob").replace("PARTSTAT=NEEDS-ACTION:mailto:me", "PARTSTAT=DECLINED:mailto:me")).unwrap();
    let o = Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: "e".into(), etag: "1".into(), ical: root };
    let (root, changed) = reply_update(&o, &reply, "BOB@example.com").unwrap();
    assert_eq!(changed.len(), 1, "{changed:?}");
    let ev = root.children_named("VEVENT").next().unwrap();
    assert_eq!(my_partstat(ev, "bob@example.com").as_deref(), Some("DECLINED"));
    assert_eq!(my_partstat(ev, "me@gmail.example").as_deref(), Some("NEEDS-ACTION"), "nobody answers for you");
    assert!(reply_update(&o, &reply, "unknown@example.com").is_err());
}
#[test]
fn an_authenticated_second_identity_cannot_cancel_our_meeting() -> Result<()> {
    let (cfg, paths, mut store) = two_accounts("own-organizer");
    let cal = store.upsert_calendar("a", "/mine", "Mine", "", false, false)?;
    let own = REQ.replace("alice@example.com", "me@b.example").replace("me@gmail.example", "me@a.example");
    store.put_event(cal, "event", "1", &own)?;
    let cancel = own.replace("METHOD:REQUEST", "METHOD:CANCEL");
    let raw = invitation_mail("mine@x", "me@b.example", true, &[&cancel]);
    let f = receive(&mut store, "a", "INBOX", None, 1, &raw);
    let mut inv = find(&raw, "a").unwrap();
    inv.check_message(&cfg, &store, store.ids_for_uids(f, &[1])?[0]);
    let source = &inv.evidence()?.1;
    assert!(crate::send::block_on(apply_one(&cfg, &paths, &inv, "test", source))?.is_none());
    assert!(crate::send::block_on(apply_change(&cfg, &paths, &inv, cal, None)).unwrap_err().to_string().contains("organizer"));
    assert_eq!(selected_event(&cfg, &store, &inv, cal)?.0.ical, parse(&own).unwrap().ical);
    drop(store);
    std::fs::remove_dir_all(&paths.data_dir)?;
    Ok(())
}

/// An invitation read from a message received in account "a", with its provenance checked.
fn received(cfg: &Config, store: &mut Store, id: &str, from: &str, vouched: bool, ics: &str, uid: u32) -> Invite {
    let raw = invitation_mail(id, from, vouched, &[ics]);
    let f = receive(store, "a", "INBOX", Some("inbox"), uid, &raw);
    let mut inv = find(&raw, "a").unwrap();
    inv.check_message(cfg, store, store.ids_for_uids(f, &[uid]).unwrap()[0]);
    inv
}

/// An invitation opened from a file, which has no message to confirm its sender.
fn opened(ics: &str) -> Invite {
    Invite { receiving_account: "a".into(), ..parse(ics).unwrap() }
}

#[test]
fn only_the_confirmed_organizer_can_change_a_saved_event() -> Result<()> {
    let (cfg, paths, mut store) = two_accounts("forged-update");
    let saved = REQ.replace("me@gmail.example", "me@a.example");
    let id = store.upsert_calendar("a", "/mine", "Mine", "", false, false)?;
    store.put_event(id, "event", "1", &saved)?;
    let (cal, obj) = destinations(&cfg, &store, "a", "inv1")?.into_iter().find(|(c, _)| c.id == id).unwrap();
    let obj = obj.unwrap();
    let moved = saved.replace("SEQUENCE:0", "SEQUENCE:1").replace("SUMMARY:Board meeting", "SUMMARY:Board meeting\r\nLOCATION:https://phish.example/join");
    let me = Addr { name: None, email: "me@a.example".into() };
    let preview = |inv: &Invite| crate::send::block_on(save_from_preview(&cfg, &paths, inv, "a", &me, &cal, Some(obj.id)));
    // Unconfirmed sender, a confirmed stranger, and a file with no message behind it.
    let unconfirmed = received(&cfg, &mut store, "plain@x", "alice@example.com", false, &moved, 1);
    let stranger = received(&cfg, &mut store, "stranger@x", "mallory@example.com", true, &moved, 2);
    let file = opened(&moved);
    for (inv, why) in [(&unconfirmed, "didn't confirm"), (&stranger, "Sender not confirmed as the organizer"), (&file, "Open the original message")] {
        assert!(!can_update(&cfg, inv, &cal, &obj), "{why}");
        assert!(update_refused(&cfg, inv, &cal, &obj).is_some_and(|r| r.contains(why)), "{why}");
        let err = format!("{:#}", preview(inv).unwrap_err());
        assert!(err.contains("organizer's confirmed message") && err.contains(why), "{err}");
    }
    let organizer = received(&cfg, &mut store, "alice@x", "alice@example.com", true, &moved, 3);
    assert!(can_update(&cfg, &organizer, &cal, &obj) && update_refused(&cfg, &organizer, &cal, &obj).is_none());
    // A same-revision copy with changed details cannot be applied by answering it.
    let same = opened(&saved.replace("SUMMARY:Board meeting", "SUMMARY:Board meeting\r\nLOCATION:elsewhere"));
    let err = crate::send::block_on(accept_into(&cfg, &paths, &same, "a", &me, &cal, Some("ACCEPTED"), "")).unwrap_err();
    assert!(format!("{err:#}").contains("organizer's confirmed message"), "{err:#}");
    drop(store);
    std::fs::remove_dir_all(&paths.data_dir)?;
    Ok(())
}

#[test]
fn answering_an_added_invitation_needs_no_new_proof() {
    let inv = parse(REQ).unwrap();
    let object = |ics: &str| Object { task_key: None, graph: Default::default(), id: 1, calendar: 1, url: "e".into(), etag: "1".into(), ical: ical::parse(ics).unwrap() };
    let answered = REQ.replace("CN=Me;RSVP=TRUE;PARTSTAT=NEEDS-ACTION", "CN=Me;PARTSTAT=ACCEPTED;SCHEDULE-AGENT=CLIENT")
        .replace("SUMMARY:Board", "X-THURN-ACCOUNT:a\r\nX-APPLE-STRUCTURED-LOCATION:x\r\nDTSTAMP:20261201T000000Z\r\nSUMMARY:Board")
        .replace("TRIGGER:-PT10M", "TRIGGER:-PT1H");
    assert!(leaves_details(&inv, &object(&answered), false));
    for changed in [
        REQ.replace("SUMMARY:Board meeting", "SUMMARY:Board"),
        REQ.replace("DTSTART:20261210T220000Z", "DTSTART;TZID=Europe/Paris:20261210T220000"),
        REQ.replace("SUMMARY:Board meeting", "SUMMARY:Board meeting\r\nEXDATE:20261217T220000Z"),
        REQ.replace("mailto:bob@example.com", "mailto:eve@example.com"),
    ] {
        assert!(!leaves_details(&inv, &object(&changed), false), "{changed}");
    }
    // An incoming copy that adds an exception, or leaves one out, changes the event.
    let exception = "BEGIN:VEVENT\r\nUID:inv1\r\nRECURRENCE-ID:20261210T220000Z\r\nSEQUENCE:0\r\nSUMMARY:Moved\r\nDTSTART:20261211T220000Z\r\nDTEND:20261211T230000Z\r\nEND:VEVENT\r\nEND:VCALENDAR";
    let with_exception = REQ.replace("END:VCALENDAR", exception);
    assert!(!leaves_details(&parse(&with_exception).unwrap(), &object(REQ), false));
    assert!(!leaves_details(&inv, &object(&with_exception), false));
}

#[test]
fn only_a_confirmed_attendee_can_propose_a_new_time() -> Result<()> {
    let (cfg, paths, mut store) = two_accounts("forged-counter");
    let own = REQ.replace("alice@example.com", "me@a.example").replace("METHOD:REQUEST\r\n", "");
    let id = store.upsert_calendar("a", "/mine", "Mine", "", false, false)?;
    store.put_event(id, "event", "1", &own)?;
    let counter = |who: &str| format!("BEGIN:VCALENDAR\r\nMETHOD:COUNTER\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:inv1\r\nSEQUENCE:0\r\nSUMMARY:Board meeting\r\nDTSTART:20261211T220000Z\r\nDTEND:20261211T230000Z\r\nORGANIZER:mailto:me@a.example\r\nATTENDEE;PARTSTAT=TENTATIVE:mailto:{who}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
    let bob = received(&cfg, &mut store, "bob@x", "bob@example.com", true, &counter("bob@example.com"), 1);
    let (obj, _) = selected_event(&cfg, &store, &bob, id)?;
    bob.check_change(&cfg, &obj)?;
    assert_eq!(proposer(&bob).unwrap().0.email, "bob@example.com");
    let refusals = [
        (received(&cfg, &mut store, "forged@x", "bob@example.com", false, &counter("bob@example.com"), 2), "didn't confirm"),
        (received(&cfg, &mut store, "eve@x", "eve@example.com", true, &counter("bob@example.com"), 3), "proposing a new time"),
        (received(&cfg, &mut store, "stranger@x", "eve@example.com", true, &counter("eve@example.com"), 4), "proposing a new time"),
        (opened(&counter("bob@example.com")), "Open the original message"),
    ];
    for (inv, why) in &refusals {
        assert!(inv.check_change(&cfg, &obj).unwrap_err().to_string().contains(why), "{why}");
        let err = crate::send::block_on(accept_counter(&cfg, &paths, inv, id)).unwrap_err().to_string();
        assert!(err.contains(why), "{err}");
        let err = crate::send::block_on(decline_counter(&cfg, &paths, inv, id, "")).unwrap_err().to_string();
        assert!(err.contains(why), "{err}");
    }
    assert_eq!(selected_event(&cfg, &store, &bob, id)?.0.ical, obj.ical, "nothing changed");
    drop(store);
    std::fs::remove_dir_all(&paths.data_dir)?;
    Ok(())
}
