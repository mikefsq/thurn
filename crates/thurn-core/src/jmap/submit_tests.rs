use super::*;
use super::test_support::*;
use jmap_client::Error as E;

#[test]
fn jmap_session_may_use_regional_https_servers_but_cannot_downgrade() {
    let base = server_url("https://api.example.org").unwrap();
    check_endpoint(&base, "https://regional.example.org/d/{accountId}/{blobId}").unwrap();
    assert!(check_endpoint(&base, "http://api.example.org/api").is_err());
    assert!(check_endpoint(&base, "http://localhost/events").is_err());
    let local = server_url("http://[::1]:1234").unwrap();
    check_endpoint(&local, "http://[::1]:1234/u/{accountId}").unwrap();
    assert!(check_endpoint(&local, "http://[::1]:1235/u").is_err());
}

#[tokio::test]
async fn discovery_and_downloads_refuse_http_redirect_to_another_port() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let target = std::net::TcpListener::bind("127.0.0.1:0")?;
    target.set_nonblocking(true)?;
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = server.local_addr()?.port();
    let response = format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/api\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", target.local_addr()?);
    let task = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = server.accept().await?;
            let n = sock.read(&mut [0; 4096]).await?;
            assert!(n > 0, "client closed before sending a request");
            sock.write_all(response.as_bytes()).await?;
        }
        std::io::Result::Ok(())
    });
    let acct = account(port);
    let connect = session_with_credentials(&acct, Credentials::bearer("test"));
    let err = tokio::time::timeout(Duration::from_secs(5), connect).await?.err().unwrap();
    assert!(matches!(err.downcast_ref::<E>(), Some(E::Transport(e)) if e.is_redirect()), "{err:#}");
    let dl = Downloader::http_client("http://127.0.0.1", Default::default(), Duration::from_secs(5))?;
    let err = dl.get(format!("http://127.0.0.1:{port}/file")).send().await.unwrap_err();
    assert!(err.is_redirect(), "{err}");
    task.await??;
    assert_eq!(target.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    Ok(())
}

#[tokio::test]
async fn submission_refusals_are_not_sent_and_lost_answers_are_uncertain() {
    let http = |t: u64| reqwest::Client::builder().no_proxy().timeout(Duration::from_millis(t)).build().unwrap();
    let refused = http(5000).get(format!("http://127.0.0.1:{}/", closed_port())).send().await.unwrap_err();
    assert!(submission_not_sent(&E::Transport(refused)));
    // Loss of the response leaves submission status uncertain.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let silent = tokio::spawn(async move {
        let (_sock, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let lost = http(300).post(url).body("{}").send().await.unwrap_err();
    assert!(lost.is_timeout() && !lost.is_connect());
    assert!(!submission_not_sent(&E::Transport(lost)));
    silent.abort();
    for (status, unsent) in [
        ("401 Unauthorized", true),
        ("403 Forbidden", true),
        ("429 Too Many Requests", true),
        ("500 Internal Server Error", true),
        ("503 Service Unavailable", true),
        ("502 Bad Gateway", false),
        ("504 Gateway Timeout", false),
    ] {
        assert_eq!(submission_not_sent(&E::Server(status.into())), unsent, "{status}");
    }
    let problem: jmap_client::core::error::ProblemDetails =
        serde_json::from_str(r#"{"type":"urn:ietf:params:jmap:error:limit","status":400}"#).unwrap();
    assert!(submission_not_sent(&E::Problem(Box::new(problem))));
    let method: jmap_client::core::error::MethodError = serde_json::from_str(r#"{"type":"forbidden"}"#).unwrap();
    assert!(submission_not_sent(&E::Method(method)));
    let set: jmap_client::core::set::SetError<String> = serde_json::from_str(r#"{"type":"forbidden"}"#).unwrap();
    assert!(submission_not_sent(&E::Set(set)));
    // Permanent refusals need user review. Transient failures remain eligible for retry.
    for (status, permanent) in [("400 Bad Request", true), ("413 Payload Too Large", true), ("401 Unauthorized", false), ("429 Too Many Requests", false), ("503 Service Unavailable", false)] {
        assert_eq!(submission_refused(&E::Server(status.into())), permanent, "{status}");
    }
    for (kind, permanent) in [("forbidden", true), ("serverUnavailable", false), ("serverFail", false)] {
        let m: jmap_client::core::error::MethodError = serde_json::from_str(&format!(r#"{{"type":"{kind}"}}"#)).unwrap();
        assert_eq!(submission_refused(&E::Method(m)), permanent, "{kind}");
    }
    for (kind, permanent) in [("forbiddenToSend", true), ("rateLimit", false)] {
        let s: jmap_client::core::set::SetError<String> = serde_json::from_str(&format!(r#"{{"type":"{kind}"}}"#)).unwrap();
        assert_eq!(submission_refused(&E::Set(s)), permanent, "{kind}");
    }
    // An incomplete or unreadable response leaves acceptance unknown.
    assert!(!submission_not_sent(&E::Parse(serde_json::from_str::<u8>("x").unwrap_err())));
    assert!(!submission_not_sent(&E::Internal("Id send not found.".into())));
}

#[tokio::test]
async fn submit_without_connection_or_sign_in_is_not_sent() {
    let paths = Paths { config_file: "/nonexistent".into(), data_dir: std::env::temp_dir() };
    let cfg: crate::config::Config = toml::from_str(
        "[[account]]\nname=\"a\"\n[[account.identity]]\naddress=\"me@example.org\"\n[account.imap]\nhost=\"x\"\nuser=\"a\"\n[account.auth]\nmethod=\"password\"\npassword=\"p\"\n",
    )
    .unwrap();
    let mut d = crate::compose::Draft::new(&cfg, "a").unwrap();
    d.to = crate::compose::parse_addrs("you@example.org");
    let built = d.build().unwrap();
    let e = submit(&account(closed_port()), &paths, &built).await.unwrap_err();
    assert!(crate::send::not_sent(&e), "{e:#}");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        }
    });
    let e = submit(&account(port), &paths, &built).await.unwrap_err();
    assert!(crate::send::not_sent(&e), "{e:#}");
}

#[tokio::test]
async fn lost_submission_response_never_replays_the_upload_or_send() -> Result<()> {
    let (_dir, ctx, _, _, _, _) = crate::sync::maildir_tests::fixture();
    let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let port = fake_jmap(move |method, args| {
        tx.send(method.to_owned()).unwrap();
        let list = |item: Value| json!({"accountId":"a","state":"s","list":[item],"notFound":[]});
        match method {
            "Identity/get" => Ok(list(json!({"id":"me","email":"me@example.org"}))),
            "Mailbox/get" => Ok(list(json!({"id":"d","name":"Drafts","role":"drafts"}))),
            "Upload" => Ok(json!({"accountId":"a","blobId":"blob","type":"message/rfc822","size":args})),
            "Email/import" => {
                let id = args["emails"].as_object().unwrap().keys().next().unwrap();
                Ok(json!({"accountId":"a","newState":"n","created":{(id):{"id":"draft"}}}))
            }
            "EmailSubmission/set" => Err("drop connection"),
            "Email/set" => Ok(json!({"accountId":"a","newState":"s","destroyed":["draft"]})),
            _ => panic!("unexpected {method}"),
        }
    }).await;
    let mut cfg: crate::config::Config = toml::from_str("")?;
    cfg.accounts.push(account(port));
    let mut draft = crate::compose::Draft::new(&cfg, "a")?;
    draft.to = crate::compose::parse_addrs("you@example.org");
    let err = submit(&cfg.accounts[0], &ctx.paths, &draft.build()?).await.unwrap_err();
    assert!(!crate::send::not_sent(&err), "{err:#}");
    let methods = std::iter::from_fn(|| calls.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(methods, ["Identity/get", "Mailbox/get", "Upload", "Email/import", "EmailSubmission/set", "Email/set"]);
    Ok(())
}

#[test]
fn jmap_upload_uses_progress_deadlines() -> Result<()> {
    crate::sync::loopback_test(async {
        let port = fake_jmap(|method, _| panic!("unexpected {method}")).await;
        let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
        crate::sync::transfer::tests::check_upload(async |url, bytes| {
            client.mock_transfer("uploadUrl", &url, 1);
            assert_eq!(client.upload(bytes).await?.take_blob_id(), "blob");
            Ok(())
        }).await
    })
}

#[tokio::test]
async fn interrupted_upload_is_retried_only_by_the_caller() -> Result<()> {
    let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
    let mut disconnect = true;
    let port = fake_jmap(move |method, length| {
        assert_eq!(method, "Upload");
        tx.send(length.as_u64().unwrap()).unwrap();
        if std::mem::take(&mut disconnect) { return Err("drop connection"); }
        Ok(json!({"accountId":"a","blobId":"blob","type":"message/rfc822","size":length}))
    }).await;
    let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
    let raw = vec![b'x'; 256 * 1024 + 3];
    assert!(client.upload(raw.clone()).await.is_err());
    assert_eq!(calls.try_recv()?, raw.len() as u64);
    assert!(calls.try_recv().is_err());
    assert_eq!(client.upload(raw.clone()).await?.take_blob_id(), "blob");
    assert_eq!(calls.try_recv()?, raw.len() as u64);
    Ok(())
}

/// Permanent staging refusals require user action. Temporary server errors remain retryable.
#[tokio::test]
async fn permanent_staging_errors_are_refused_with_an_action() {
    use serde_json::json;
    let paths = Paths { config_file: "/nonexistent".into(), data_dir: std::env::temp_dir() };
    let cfg: crate::config::Config = toml::from_str(
        "[[account]]\nname=\"a\"\n[[account.identity]]\naddress=\"me@example.org\"\n[account.imap]\nhost=\"x\"\nuser=\"a\"\n[account.auth]\nmethod=\"password\"\npassword=\"p\"\n",
    )
    .unwrap();
    let mut d = crate::compose::Draft::new(&cfg, "a").unwrap();
    d.to = crate::compose::parse_addrs("you@example.org");
    let built = d.build().unwrap();
    fn list(l: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"accountId": "a", "state": "s", "list": l, "notFound": []})
    }
    type Reply = fn(&str) -> std::result::Result<serde_json::Value, &'static str>;
    let cases: [(Reply, Option<&str>); 4] = [
        (
            |m| match m {
                "Identity/set" => Err("forbidden"),
                "Mailbox/get" => Ok(list(json!([{"id":"d","name":"Drafts","role":"drafts"}]))),
                _ => Ok(list(json!([]))),
            },
            Some("sending identity"),
        ),
        (|_| Err("accountReadOnly"), Some("may send mail")),
        (
            |m| match m {
                "Identity/get" => Ok(list(json!([{"id": "i1", "email": "me@example.org", "name": "me"}]))),
                _ => Ok(list(json!([]))),
            },
            Some("Drafts mailbox"),
        ),
        (|_| Err("serverUnavailable"), None),
    ];
    for (answer, action) in cases {
        let e = submit(&account(fake_jmap(move |method, _| answer(method)).await), &paths, &built).await.unwrap_err();
        assert!(crate::send::not_sent(&e), "{e:#}");
        assert_eq!(crate::send::refused(&e), action.is_some(), "{e:#}");
        if let Some(action) = action {
            assert!(format!("{e:#}").contains(action), "{e:#}");
        }
    }
}
