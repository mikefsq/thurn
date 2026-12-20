use super::*;

pub(super) fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

pub(super) fn account(port: u16) -> Account {
    let cfg: crate::config::Config = toml::from_str(&format!(
        r#"
            [[account]]
            name = "a"
            [[account.identity]]
            address = "me@example.org"
            [account.jmap]
            url = "http://127.0.0.1:{port}"
            user = "a"
            [account.auth]
            method = "password"
            password = "p"
            "#
    ))
    .unwrap();
    cfg.accounts[0].clone()
}

/// Serve a loopback JMAP session and dispatch its method calls to the test.
pub(super) async fn fake_jmap(answer: impl FnMut(&str, &Value) -> std::result::Result<Value, &'static str> + Send + 'static) -> u16 {
    mock_server(answer, |_, _| {}).await
}

pub(super) async fn mock_server(
    mut answer: impl FnMut(&str, &Value) -> std::result::Result<Value, &'static str> + Send + 'static,
    mut edit: impl FnMut(&str, &mut Value) + Send + 'static,
) -> u16 {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        'requests: while let Ok((sock, _)) = listener.accept().await {
            let mut sock = BufReader::new(sock);
            let (mut head, mut line) = (String::new(), String::new());
            while sock.read_line(&mut line).await.unwrap_or(0) > 2 {
                head.push_str(&line);
                line.clear();
            }
            let len = head
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                .unwrap_or(0);
            let mut body = vec![0; len];
            sock.read_exact(&mut body).await.unwrap();
            if head.starts_with("GET /d/") {
                let path = head.split_whitespace().nth(1).unwrap();
                let (status, bytes) = match answer("Blob/get", &json!(path.trim_start_matches("/d/"))) {
                    Ok(v) => ("200 OK", v.as_str().unwrap().to_owned()),
                    Err(status) => (status, String::new()),
                };
                let http = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bytes}", bytes.len());
                let _ = sock.get_mut().write_all(http.as_bytes()).await;
                continue;
            }
            if head.starts_with("GET /e ") || head.starts_with("GET /e?") {
                let bytes = match answer("EventSource", &json!(head.split_whitespace().nth(1))) {
                    Ok(bytes) => bytes,
                    Err(status) => {
                        let reply = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        let _ = sock.get_mut().write_all(reply.as_bytes()).await;
                        continue;
                    }
                };
                if let Some(count) = bytes.as_u64() {
                    tokio::spawn(async move {
                        let s = sock.get_mut();
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await;
                        for _ in 0..count {
                            tokio::time::sleep(Duration::from_secs(PING)).await;
                            if s.write_all(b": ping\n\n").await.is_err() { return; }
                        }
                        std::future::pending::<()>().await;
                    });
                    continue;
                }
                // Intentionally terminate the stream before the declared length.
                let http = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 9999\r\nConnection: close\r\n\r\n{}", bytes.as_str().unwrap());
                let _ = sock.get_mut().write_all(http.as_bytes()).await;
                continue;
            }
            // Exercise Fastmail-style discovery, including authentication
            // on the same-origin session request.
            if head.starts_with("GET /.well-known/jmap ") {
                let _ = sock.get_mut().write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /jmap/session\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ).await;
                continue;
            }
            let mut reply = if head.starts_with("POST /u ") {
                assert!(head.to_ascii_lowercase().contains("content-type: application/octet-stream"));
                match answer("Upload", &json!(body.len())) {
                    Ok(value) => value,
                    Err("drop connection") => continue,
                    Err(error) => panic!("{error}"),
                }
            } else if head.starts_with("GET /jmap/session ") {
                assert!(head.lines().any(|line| line.to_ascii_lowercase().starts_with("authorization: ")));
                let core = serde_json::json!({"maxSizeUpload": 50_000_000, "maxConcurrentUpload": 4, "maxSizeRequest": 10_000_000,
                    "maxConcurrentRequests": 4, "maxCallsInRequest": 16, "maxObjectsInGet": 500, "maxObjectsInSet": 500, "collationAlgorithms": []});
                let url = format!("http://127.0.0.1:{port}");
                serde_json::json!({
                    "capabilities": {"urn:ietf:params:jmap:core": core, "urn:ietf:params:jmap:mail": {}, "urn:ietf:params:jmap:submission": {}},
                    "accounts": {"a": {"name": "a", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {"urn:ietf:params:jmap:mail": {}, "urn:ietf:params:jmap:submission": {}}}},
                    "primaryAccounts": {"urn:ietf:params:jmap:mail": "a", "urn:ietf:params:jmap:submission": "a"},
                    "username": "a", "apiUrl": format!("{url}/api"), "downloadUrl": format!("{url}/d/{{blobId}}"),
                    "uploadUrl": format!("{url}/u"), "eventSourceUrl": format!("{url}/e"), "state": "s"
                })
            } else {
                let call: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let mut responses = vec![];
                for invocation in call["methodCalls"].as_array().unwrap() {
                    let method = invocation[0].as_str().unwrap();
                    let id = &invocation[2];
                    responses.push(match answer(method, &invocation[1]) {
                        Ok(args) => json!([method, args, id]),
                        Err("drop connection") => continue 'requests,
                        Err(status @ ("401 Unauthorized" | "503 Service Unavailable")) => {
                            let http = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            let _ = sock.get_mut().write_all(http.as_bytes()).await;
                            continue 'requests;
                        }
                        Err(kind) => json!(["error", {"type": kind}, id]),
                    });
                }
                json!({"methodResponses": responses, "sessionState": "s"})
            };
            edit(head.split_whitespace().nth(1).unwrap(), &mut reply);
            let reply = reply.to_string();
            let http = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
            let _ = sock.get_mut().write_all(http.as_bytes()).await;
        }
    });
    port
}
