use super::*;
use super::test_support::*;

#[tokio::test]
async fn interactive_flag_retries_one_unauthorized_response() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    for recover in [true, false] {
        let (_dir, mut ctx, store, inbox, _, events) = crate::sync::testing::fixture();
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let port = fake_jmap(move |method, _| match method {
            "Email/set" if calls.fetch_add(1, Ordering::SeqCst) > 0 && recover => {
                Ok(json!({"accountId":"a","oldState":"s","newState":"t","updated":{"message":null}}))
            }
            "Email/set" => Err("401 Unauthorized"),
            _ => Err("unknownMethod"),
        })
        .await;
        ctx.acct = account(port);
        store.set_folder_remote(inbox, "inbox")?;
        let uid = store.uid_for(inbox, "message")?;
        store.insert_headers(
            inbox,
            &[store::parse_header(uid, b"Subject: test\r\n\r\n", None, 42, 0)],
        )?;
        let id = store.list(&[inbox])?[0].id;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (kick, _) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Cmd::SetFlag {
            id,
            flag: store::SEEN,
            on: true,
        })
        .unwrap();
        drop(tx);
        crate::sync::interactive::<JmapRemote>(ctx, rx, kick, None).await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
        let errors: Vec<_> = events
            .try_iter()
            .filter_map(|e| if let Event::Error(s) = e { Some(s) } else { None })
            .collect();
        if recover {
            assert!(errors.is_empty(), "{errors:?}");
        } else {
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains("update message flag") && errors[0].contains("sign-in"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn partial_set_acks_only_confirmed_ids() -> Result<()> {
    let (_dir, ctx, mut db, folder, _, _) = crate::sync::testing::fixture();
    for rid in ["first", "second"] {
        let uid = db.uid_for(folder, rid)?;
        db.insert_headers(folder, &[store::parse_header(uid, b"Subject: test\r\n\r\n", None, 20, 0)])?;
        db.set_flag(db.max_message_id()?, store::SEEN, true)?;
    }
    let mut refused = false;
    let port = fake_jmap(move |method, args| {
        assert_eq!(method, "Email/set");
        if !refused {
            refused = true;
            assert_eq!(args["update"].as_object().unwrap().len(), 2);
            Ok(json!({"accountId":"a","oldState":"s","newState":"t","updated":{"second":null},"notUpdated":{"first":{"type":"forbidden"}}}))
        } else {
            assert_eq!(args["update"], json!({"first":{"keywords/$seen":true}}));
            Ok(json!({"accountId":"a","oldState":"t","newState":"u","updated":{"first":null}}))
        }
    }).await;
    let mut remote = JmapRemote::connect(&account(port), &ctx.paths).await?;
    for refused in [true, false] {
        let pending = db.merge_flags(folder, &[], IdentityKind::Remote)?;
        assert_eq!(pending.len(), if refused { 2 } else { 1 });
        assert_eq!(crate::sync::push(&mut remote, &mut db, pending, vec![]).await.is_err(), refused);
    }
    assert!(db.merge_flags(folder, &[], IdentityKind::Remote)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn move_of_a_message_gone_on_the_server_counts_as_done() -> Result<()> {
    let (_dir, ctx, store, inbox, archive, _events) = crate::sync::testing::fixture();
    store.set_folder_remote(inbox, "in")?;
    store.set_folder_remote(archive, "ar")?;
    let uid = store.uid_for(inbox, "message")?;
    store.insert_headers(inbox, &[store::parse_header(uid, b"Subject: test\r\n\r\n", None, 20, 0)])?;
    let t = store.capture(store.max_message_id()?, IdentityKind::Remote)?.unwrap();
    let mut kind = "notFound";
    let port = fake_jmap(move |_, _| Ok(json!({"accountId":"a","oldState":"s","newState":"s",
        "notUpdated":{"message":{"type":std::mem::replace(&mut kind, "forbidden")}}}))).await;
    let mut remote = JmapRemote::connect(&account(port), &ctx.paths).await?;
    remote.move_msg(&t, "Archive", false).await?;
    // Other refusal stays an error, with its type kept for push_local.
    let refused = remote.move_msg(&t, "Archive", false).await.unwrap_err();
    assert!(matches!(refused.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Set(_))), "{refused:#}");
    Ok(())
}

#[tokio::test]
async fn mailbox_moves_and_keyword_removals_send_membership_patches() {
    let (_dir, ctx, mut store, inbox, _, _events) = crate::sync::testing::fixture();
    let spam = store.upsert_folder("a", "Spam", None, Some("junk"), true).unwrap();
    store.set_folder_remote(spam, "P4-").unwrap();
    store.set_folder_remote(inbox, "P-F").unwrap();
    let uid = store.uid_for(spam, "message").unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let port = fake_jmap(move |method, args| {
        match method {
            "Email/get" => Ok(json!({"accountId":"a","state":"s","list":[{"id":"message","mailboxIds":{"P4-":true,"keep":true}}],"notFound":[]})),
            "Email/set" => {
                tx.send(args.clone()).unwrap();
                Ok(json!({"accountId":"a","oldState":"s","newState":"t","updated":{"message":null}}))
            }
            _ => Err("unknownMethod"),
        }
    }).await;
    let mut remote = JmapRemote::connect(&account(port), &ctx.paths).await.unwrap();
    store.insert_headers(spam, &[store::parse_header(uid, b"Subject: spam\r\n\r\n", None, 10, 0)]).unwrap();
    let batch = [store.capture(store.max_message_id().unwrap(), IdentityKind::Remote).unwrap().unwrap()];
    remote.move_msg(&batch[0], "INBOX", true).await.unwrap();
    remote.edit(&mut store, &batch, &EditDelta::Flags(store::FLAGGED, store::SEEN)).await.unwrap();
    remote.edit(&mut store, &batch, &EditDelta::Keywords(vec![], vec!["a/b~c".into()])).await.unwrap();
    remote.delete_msg(&batch[0]).await.unwrap();
    for patch in [
        json!({"mailboxIds/P4-":null,"mailboxIds/P-F":true}),
        json!({"keywords/$flagged":true,"keywords/$seen":null}),
        json!({"keywords/a~1b~0c":null}),
        json!({"mailboxIds/P4-":null}),
    ] {
        assert_eq!(rx.try_recv().unwrap(), json!({"accountId":"a","update":{"message":patch}}));
    }
    assert!(rx.try_recv().is_err());
}
