use super::*;
use thurn_dav::ical;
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
    let o = Object { graph: Default::default(), id: 1, calendar: 1, url: "e".into(), etag: "1".into(), ical: root };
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
