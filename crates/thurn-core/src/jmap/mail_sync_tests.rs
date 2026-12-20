use super::*;
use super::test_support::*;
use jmap_client::Error as E;

#[tokio::test]
async fn session_change_refreshes_once_before_next_use_without_replaying_writes() -> Result<()> {
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let mut changed = false;
    let port = mock_server(|method, args| match method {
        "Email/set" => Ok(json!({"accountId":"a","updated":{"msg":null}})),
        "Email/get" => Ok(json!({"accountId":"a","state":"e","list":[],"notFound":[]})),
        "Blob/get" => Ok(args.clone()),
        _ => panic!("unexpected {method}"),
    }, move |path, reply| {
        tx.send(path.to_string()).unwrap();
        if path == "/jmap/session" {
            let caps = &mut reply["accounts"]["a"]["accountCapabilities"];
            caps["urn:ietf:params:jmap:calendars"] = json!({"mayCreateCalendar":changed});
            caps["urn:ietf:params:jmap:principals"] = json!({"currentUserPrincipalId":if changed { "new" } else { "old" }});
            if changed {
                reply["state"] = json!("next");
                reply["apiUrl"] = json!(reply["apiUrl"].as_str().unwrap().replace("/api", "/other"));
                reply["downloadUrl"] = json!(reply["downloadUrl"].as_str().unwrap().replace("/d/", "/d/new/"));
                reply["capabilities"]["urn:ietf:params:jmap:core"]["maxConcurrentRequests"] = json!(1);
            }
        } else {
            changed = true;
            reply["sessionState"] = json!("next");
        }
    }).await;
    let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
    let dl = Downloader::new(&client)?;
    let api = collections::CollectionApi::from_session(&account(port), &client, transport::MAIL)?;
    let updated = api.call("Email/set", json!({"update":{"msg":{"keywords/$seen":true}}})).await?;
    assert!(updated["updated"].get("msg").is_some());
    assert_eq!(client.calendar_account("a").principal.as_deref(), Some("old"));
    assert_eq!(client.calendar_account("a").may_create, Some(false));
    let (blob, page) = tokio::join!(dl.get("b"), client.get_page(&[], &[Property::Id]));
    assert_eq!(blob?, b"new/b");
    assert_eq!(client.calendar_account("a").principal.as_deref(), Some("new"));
    assert_eq!(client.calendar_account("a").may_create, Some(true));
    assert_eq!(page?.state(), "e");
    assert_eq!(dl.parallel(), 1);
    api.call("Email/get", json!({"ids":[]})).await?;
    let paths: Vec<_> = std::iter::from_fn(|| requests.try_recv().ok()).collect();
    assert_eq!(paths, ["/jmap/session", "/api", "/jmap/session", "/other", "/other"]);
    Ok(())
}

#[tokio::test]
async fn invalid_replacement_session_blocks_the_next_request() -> Result<()> {
    for changed_account in [false, true] {
        let mut changed = false;
        let port = mock_server(|_, _| Ok(json!({"accountId":"a"})), move |path, reply| {
            if path != "/jmap/session" {
                assert!(!changed, "request was sent after invalid session");
                reply["sessionState"] = json!("new");
                changed = true;
            } else if changed {
                if changed_account {
                    reply["primaryAccounts"][transport::MAIL] = json!("other");
                } else {
                    reply["uploadUrl"] = json!("http://remote.example.org/upload");
                }
            }
        }).await;
        let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
        let api = collections::CollectionApi::from_session(&account(port), &client, transport::MAIL)?;
        api.call("Email/set", json!({"destroy":["id"]})).await?;
        let error = api.call("Email/get", json!({"ids":[]})).await.unwrap_err();
        assert!(matches!(error.downcast_ref::<E>(), Some(E::Internal(_))), "{error:#}");
    }
    Ok(())
}

#[tokio::test]
async fn mail_pages_obey_batch_limits_and_match_response_ids() -> Result<()> {
    for (max_calls, bytes, expected) in [(2, 10000, vec![2,1]), (1, 10000, vec![1,1,1]), (2, 200, vec![1,1,1])] {
        let (tx, mut sizes) = tokio::sync::mpsc::unbounded_channel();
        let port = mock_server(|method, args| {
            assert_eq!(method, "Email/get");
            let list: Vec<_> = args["ids"].as_array().unwrap().iter().map(|id| json!({"id":id})).collect();
            assert!(list.len() <= 2);
            Ok(json!({"accountId":"a","state":"s","list":list,"notFound":[]}))
        }, move |path, reply| {
            if path == "/jmap/session" {
                let core = &mut reply["capabilities"]["urn:ietf:params:jmap:core"];
                core["maxCallsInRequest"] = json!(max_calls);
                core["maxSizeRequest"] = json!(bytes);
                core["maxObjectsInGet"] = json!(2);
            } else {
                let calls = reply["methodResponses"].as_array_mut().unwrap();
                tx.send(calls.len()).unwrap();
                calls.reverse();
            }
        }).await;
        let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
        let ids: Vec<_> = (0..5).map(|n| n.to_string()).collect();
        let emails = get_emails(&client, &ids, &[Property::Id]).await?;
        assert_eq!(emails.iter().map(|e| e.id().unwrap()).collect::<Vec<_>>(), ids);
        assert_eq!(std::iter::from_fn(|| sizes.try_recv().ok()).collect::<Vec<_>>(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn bad_or_failed_batch_members_never_replay_as_single_reads() -> Result<()> {
    for malformed in [false, true] {
        let (tx, mut sizes) = tokio::sync::mpsc::unbounded_channel();
        let port = mock_server(move |method, _| {
            if method == "Mailbox/get" && !malformed { return Err("forbidden"); }
            Ok(json!({"accountId":"a"}))
        }, move |path, reply| {
            if path == "/api" {
                tx.send(reply["methodResponses"].as_array().unwrap().len()).unwrap();
                if malformed { reply["methodResponses"][1][2] = json!("s0"); }
            }
        }).await;
        let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
        let api = collections::CollectionApi::from_session(&account(port), &client, transport::MAIL)?;
        let error = api.list_and_state("Mailbox/get", "Email/get").await.unwrap_err();
        assert!(matches!((malformed, error.downcast_ref::<E>()), (true, Some(E::Internal(_))) | (false, Some(E::Method(_)))));
        assert_eq!(sizes.try_recv()?, 2);
        assert!(sizes.try_recv().is_err());
    }
    Ok(())
}

#[tokio::test]
async fn metadata_retries_the_same_read_and_preserves_auth_errors() -> Result<()> {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let port = fake_jmap(move |method, args| {
        assert_eq!(method, "Email/get");
        assert_eq!(args["ids"], json!(["test-id"]));
        match counter.fetch_add(1, Ordering::SeqCst) {
            0 => Err("drop connection"),
            1 => Ok(json!({"accountId":"a","state":"s","list":[{"id":"test-id","blobId":"b"}],"notFound":[]})),
            _ => Err("401 Unauthorized"),
        }
    }).await;
    let (_dir, ctx, ..) = crate::sync::maildir_tests::fixture();
    let client = connect(&account(port), &ctx.paths).await?;
    let props = [Property::Id, Property::BlobId];
    let email = email_one(&client, "test-id", &props).await?.unwrap();
    assert_eq!(email.blob_id(), Some("b"));
    let denied = email_one(&client, "test-id", &props).await.unwrap_err();
    assert!(unauthorized(&denied));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn partial_download_retries_body_structure_lookup() -> Result<()> {
    let mut first = true;
    let port = fake_jmap(move |method, args| {
        assert_eq!(method, "Email/get");
        assert!(args["properties"].as_array().unwrap().contains(&json!("bodyStructure")));
        if std::mem::take(&mut first) {
            return Err("503 Service Unavailable");
        }
        Ok(json!({"accountId":"a","list":[{"id":"test-id","blobId":"b"}]}))
    }).await;
    let (_dir, ctx, ..) = crate::sync::maildir_tests::fixture();
    let client = connect(&account(port), &ctx.paths).await?;
    let dl = Downloader::new(&client)?;
    let whole = without_attachments(
        &client, &dl, &["test-id".into()], &HashMap::from([("test-id".into(), 42)]), 0,
        |_, _, _| panic!("missing body structure must fall back to a whole message"),
    ).await?;
    assert_eq!(whole, vec![(42, "b".into())]);
    Ok(())
}

#[tokio::test]
async fn metadata_stops_after_three_failures_and_reports_a_private_reason() {
    let url = format!("http://127.0.0.1:{}/private?token=secret", closed_port());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut attempts = 0;
    let result = metadata::read("Email/get", || {
        attempts += 1;
        let request = http.get(&url);
        async move { Ok(request.send().await?) }
    }).await;
    assert_eq!(attempts, 3);
    let message = format!("{:#}", result.unwrap_err());
    assert!(message.contains("Email/get") && message.contains("connection refused"), "{message}");
    assert!(message.contains("[request ") && !message.contains("127.0.0.1") && !message.contains("secret"));
}

#[tokio::test]
async fn disconnect_cancels_metadata_backoff() {
    let network = crate::sync::network::Network::new(true);
    let mut calls = 0;
    {
        let request = network.read(metadata::read::<(), _>("Email/get", || {
            calls += 1;
            std::future::ready(Err(E::Server("503 Service Unavailable".into())))
        }));
        tokio::pin!(request);
        assert!(futures::poll!(&mut request).is_pending());
        network.set_online(false);
        assert!(request.await.unwrap_err().is::<crate::sync::network::NetworkChanged>());
    }
    assert_eq!(calls, 1);
}
