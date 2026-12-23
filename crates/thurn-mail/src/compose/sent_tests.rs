use crate::store::{*, test_util::*};
use anyhow::Result;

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
    store.test_db().execute("DELETE FROM sent_actions", [])?;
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
    store.test_db().execute("UPDATE messages SET date=CASE message_id WHEN 'one@home' THEN 300
            WHEN 'two@home' THEN 100 ELSE 200 END", [])?;
    assert_eq!(store.row(id)?.unwrap().latest_sent_action, Some(SentAction::Reply));
    let history = store.sent_history(id)?;
    assert_eq!(history.iter().map(|(action, row)| (*action, row.date)).collect::<Vec<_>>(),
        [(SentAction::Reply, 300), (SentAction::Forward, 200), (SentAction::Reply, 100)]);
    store.test_db().execute("UPDATE messages SET date=400 WHERE message_id='m9@example.com'", [])?;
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
    store.test_db().execute_batch("ALTER TABLE sent_actions DROP COLUMN recorded; UPDATE sent_actions SET kind=1;")?;
    upgrade_schema(&mut store)?;
    verify(&store)?;
    store.backfill_sent_headers(sent)?;
    verify(&store)?;
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
