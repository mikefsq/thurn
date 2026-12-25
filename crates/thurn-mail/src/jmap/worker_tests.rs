use super::*;
use super::test_support::*;
use jmap_client::Error as E;

#[tokio::test]
async fn mailbox_discovery_reuses_only_the_same_server_state() -> Result<()> {
    let (_dir, mut ctx, mut store, _, _, _) = crate::sync::testing::fixture();
    let mut call = 0;
    let port = fake_jmap(move |method, args| {
        assert_eq!(method, "Mailbox/get");
        call += 1;
        assert_eq!(args.get("ids") == Some(&json!([])), matches!(call, 2 | 3));
        let state = if call < 3 { "a" } else { "b" };
        let list = if matches!(call, 2 | 3) { json!([]) } else {
            json!([{"id":"box","name":state,"totalEmails":0,"isSubscribed":true}])
        };
        Ok(json!({"accountId":"a","state":state,"list":list,"notFound":[]}))
    }).await;
    ctx.acct = account(port);
    let client = connect(&ctx.acct, &ctx.paths).await?;
    let mut cache = MailboxCache::default();
    for expected in ["a","a","b"] {
        let folders = sync_mailboxes(&ctx,&client,&mut store,&mut cache).await?;
        assert_eq!(folders[0].1, expected);
    }
    Ok(())
}

#[tokio::test]
async fn scheduled_check_renews_once_and_surfaces_persistent_unauthorized() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for persistent in [false, true] {
        let (_dir, mut ctx, _store, _, _, _) = crate::sync::testing::fixture();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let port = fake_jmap(move |method, _| match method {
            "Mailbox/get" => {
                if seen.fetch_add(1, Ordering::Relaxed) == 0 || persistent {
                    return Err("401 Unauthorized");
                }
                Ok(json!({"accountId":"a","state":"s","list":[],"notFound":[]}))
            }
            "Email/get" => Ok(json!({"accountId":"a","state":"s","list":[],"notFound":[]})),
            _ => panic!("unexpected method {method}"),
        }).await;
        ctx.acct = account(port);
        let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut connection = ctx.network.subscribe();
        let result = run_syncer(&ctx, &mut rx, true, &mut 0, &mut connection).await;
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        if persistent {
            assert!(unauthorized(&result.unwrap_err()));
        } else {
            result?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn renewal_preserves_progress_and_successful_in_flight_bodies() -> Result<()> {
    let (_dir, mut ctx, mut store, inbox, _, events) = crate::sync::testing::fixture();
    let port = fake_jmap(|method, _| panic!("unexpected method {method}")).await;
    ctx.acct = account(port);
    let mut remote = JmapRemote::connect(&ctx.acct, &ctx.paths).await?;
    let headers: Vec<_> = (1..=3).map(|uid| store::parse_header(uid, b"Subject: test\r\n\r\n", None, 8, 0)).collect();
    store.insert_headers(inbox, &headers)?;
    let mut queue = Backfill::default();
    queue.progress.begin(&ctx, &store, inbox, "INBOX", 3, BODY_BATCH)?;
    let body = |uid, result| DownloadedBody {
        target: store.capture(store.ids_for_uids(inbox, &[uid]).unwrap()[0], IdentityKind::Imap).unwrap().unwrap(), blob: uid.to_string(), result
    };
    let first = body(1, Ok(b"first".to_vec()));
    let second = body(2, Ok(b"second".to_vec()));
    let rejected = body(3, Err(E::Server("401 Unauthorized".into()).into()));
    let retry = body(3, Ok(b"third".to_vec()));
    queue.save(&ctx, &mut store, inbox, "INBOX", first, false)?;
    queue.ready.commit(&ctx, &store, inbox, "INBOX", &mut queue.progress)?;
    for download in [second, rejected] {
        queue.active.insert(download.target.id);
        queue.downloads.spawn(async move { download });
    }
    remote.renew(&ctx, &mut queue).await?;
    while !queue.active.is_empty() {
        queue.finish_one(&ctx, &mut store, inbox, "INBOX").await?;
    }
    queue.ready.commit(&ctx, &store, inbox, "INBOX", &mut queue.progress)?;
    assert_eq!(store.downloads_due(inbox, None, 8, 3, false)?.into_iter().map(|(uid, _, size)| (uid, size)).collect::<Vec<_>>(), [(3, 8)]);
    queue.progress.begin(&ctx, &store, inbox, "INBOX", 1, BODY_BATCH)?;
    queue.save(&ctx, &mut store, inbox, "INBOX", retry, false)?;
    queue.ready.commit(&ctx, &store, inbox, "INBOX", &mut queue.progress)?;
    assert!(events.try_iter().any(|e| matches!(e, Event::Status(s) if s.contains("3 of 3 messages processed"))));
    Ok(())
}

#[tokio::test]
async fn empty_push_reconnects_and_rechecks_but_repeated_errors_surface() -> Result<()> {
    let (_dir, mut ctx, _store, _, _, _) = crate::sync::testing::fixture();
    ctx.acct = account(fake_jmap(|method, _| {
        assert_eq!(method, "EventSource");
        Ok(json!("event: close\ndata: {}\n\n"))
    }).await);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut connected = false;
    run_pusher(&ctx, &tx, &mut 0, &mut connected, PUSH_IDLE).await?;
    assert!(rx.try_recv().is_err());
    let error = run_pusher(&ctx, &tx, &mut 1, &mut connected, PUSH_IDLE).await.unwrap_err();
    assert!(matches!(error.downcast_ref::<E>(), Some(E::Parse(_))));
    assert_eq!(rx.try_recv()?, Kick::All);
    Ok(())
}

#[test]
fn push_reconnects_are_bounded_during_delayed_recovery() -> Result<()> {
    crate::sync::loopback_test(async {
        let (_dir, mut ctx, _store, _, _, _events) = crate::sync::testing::fixture();
        let (seen, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let start = Instant::now();
        let port = fake_jmap(move |method, _| {
            assert_eq!(method, "EventSource");
            let elapsed = start.elapsed().as_secs();
            seen.send(elapsed).unwrap();
            match elapsed {
                0 => Ok(json!(": heartbeat\n\n")), // break a previously working stream
                1..600 => Err("503 Unavailable"),
                _ => Ok(json!(0)),
            }
        }).await;
        ctx.acct = account(port);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(pusher(ctx, tx));
        assert_eq!(tokio::time::timeout(Duration::from_secs(1000), rx.recv()).await?, Some(Kick::All));
        for expected in [0, 2, 32, 92, 212, 452, 932] {
            assert_eq!(attempts.try_recv()?, expected);
        }
        assert!(attempts.try_recv().is_err() && rx.try_recv().is_err());
        drop(rx);
        worker.await?;
        Ok(())
    })
}

#[test]
fn heartbeats_extend_push_deadline_and_silence_forces_catchup() -> Result<()> {
    crate::sync::loopback_test(async {
        let (_dir, mut ctx, _store, _, _, _events) = crate::sync::testing::fixture();
        ctx.acct = account(
            fake_jmap(|method, _| {
                assert_eq!(method, "EventSource");
                Ok(json!(10))
            })
            .await,
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut connected = false;
        let start = Instant::now();
        tokio::time::timeout(PUSH_IDLE * 6, run_pusher(&ctx, &tx, &mut 0, &mut connected, PUSH_IDLE)).await??;
        assert_eq!(start.elapsed().as_secs(), 10 * PING + PUSH_IDLE.as_secs());
        assert!(rx.try_recv().is_err());
        // Reconnect after backoff was reset, without any new state event.
        ctx.acct = account(fake_jmap(|_, _| Ok(json!(0))).await);
        tokio::time::timeout(PUSH_IDLE * 2, run_pusher(&ctx, &tx, &mut 0, &mut connected, PUSH_IDLE)).await??;
        assert_eq!(rx.try_recv()?, Kick::All);
        assert!(rx.try_recv().is_err());
        Ok(())
    })
}

#[tokio::test]
async fn interrupted_push_catches_up_after_reconnecting_without_a_new_event() -> Result<()> {
    let (_dir, mut ctx, _store, _, _, events) = crate::sync::testing::fixture();
    let port = fake_jmap(|method, _| {
        assert_eq!(method, "EventSource");
        Ok(json!(": heartbeat\n\n"))
    }).await;
    ctx.acct = account(port);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let worker = tokio::spawn(pusher(ctx, tx));
    assert_eq!(tokio::time::timeout(Duration::from_secs(6), rx.recv()).await?, Some(Kick::All));
    drop(rx);
    tokio::time::timeout(Duration::from_secs(1), worker).await??;
    assert!(!events.try_iter().any(|ev| matches!(ev, Event::Error(_) | Event::Status(_))));
    Ok(())
}

#[tokio::test]
async fn calendar_push_is_scoped_and_optional() -> Result<()> {
    let cap = thurn_net::jmap::transport::CALENDARS;
    for (enabled, advertised, refused) in [
        (true, true, false),
        (true, true, true),
        (false, true, false),
        (true, false, false),
    ] {
        let (_dir, mut ctx, _store, _, _, events) = crate::sync::testing::fixture();
        let (paths, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let port = mock_server(
            move |method, path| {
                assert_eq!(method, "EventSource");
                let path = path.as_str().unwrap();
                paths.send(path.to_owned()).unwrap();
                if refused && path.contains("Calendar") {
                    return Err("400 Bad Request");
                }
                let mut states = String::new();
                if path.contains("Calendar") {
                    for changed in [json!({"team":{"Calendar":"1"}}), json!({"a":{"CalendarEvent":"2"}})] {
                        states += &format!(
                            "event: state\ndata: {}\n\n",
                            json!({"@type":"StateChange","changed":changed})
                        );
                    }
                }
                states += &format!(
                    "event: state\ndata: {}\n\n",
                    json!({"@type":"StateChange","changed":{"a":{"Email":"3","Calendar":"4"}}})
                );
                Ok(json!(states))
            },
            move |path, v| {
                assert_eq!(path, "/jmap/session");
                if advertised {
                    v["capabilities"][cap] = json!({});
                    v["accounts"]["a"]["accountCapabilities"][cap] = json!({});
                    v["primaryAccounts"][cap] = json!("a");
                }
                v["eventSourceUrl"] = json!(format!("{}?types={{types}}", v["eventSourceUrl"].as_str().unwrap()));
            },
        )
        .await;
        ctx.acct = account(port);
        ctx.acct.cal = Some(crate::config::Dav {
            jmap: true,
            enabled: Some(enabled),
            ..Default::default()
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        run_pusher(&ctx, &tx, &mut 0, &mut false, PUSH_IDLE).await?;
        if enabled && advertised {
            assert_eq!(requests.try_recv()?, "/e?types=Email,Mailbox,Calendar,CalendarEvent");
        }
        if !enabled || !advertised || refused {
            assert_eq!(requests.try_recv()?, "/e?types=Email,Mailbox");
        }
        assert!(requests.try_recv().is_err());
        assert_eq!(rx.try_recv()?, Kick::All);
        assert!(rx.try_recv().is_err());
        let hints = events
            .try_iter()
            .filter(|e| matches!(e,Event::Calendar(a) if a=="a"))
            .count();
        assert_eq!(
            hints,
            if !enabled {
                0
            } else if advertised && !refused {
                3
            } else {
                1
            }
        );
    }
    Ok(())
}
