//! Separate upload backpressure, response latency and download inactivity.
//! A consumed chunk indicates local progress only, never confirmed delivery.
use anyhow::Result;
use bytes::Bytes;
use reqwest::{RequestBuilder, Response};
use std::{io, time::Duration};
use tokio::time::{Instant, timeout};

pub(crate) const UPLOAD_STALL: Duration = Duration::from_secs(60);
pub(crate) const RESPONSE_WAIT: Duration = Duration::from_secs(120);

fn stalled(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, reason)
}

pub(crate) async fn send_upload(
    req: RequestBuilder,
    mut body: Bytes,
    stall: Duration,
    wait: Duration,
) -> Result<Response> {
    let size = body.len();
    let stream = futures::stream::poll_fn(move |_| {
        if body.is_empty() {
            return std::task::Poll::Ready(None);
        }
        let chunk = body.split_to(body.len().min(64 * 1024));
        std::task::Poll::Ready(Some(Ok::<_, io::Error>(chunk)))
    });
    send_stream(req, stream, size as u64, stall, wait).await
}

pub(crate) async fn send_stream(
    req: RequestBuilder,
    stream: impl futures::Stream<Item = io::Result<Bytes>> + Send + 'static,
    size: u64,
    stall: Duration,
    wait: Duration,
) -> Result<Response> {
    use futures::TryStreamExt;
    let (tx, mut progress) = tokio::sync::watch::channel((Instant::now(), size == 0));
    let mut remaining = size;
    let stream = stream.inspect_ok(move |chunk| {
        remaining = remaining.saturating_sub(chunk.len() as u64);
        tx.send_replace((Instant::now(), remaining == 0));
    });
    let send = req.header("Content-Length", size).body(reqwest::Body::wrap_stream(stream)).send();
    tokio::pin!(send);
    loop {
        let (at, done) = *progress.borrow_and_update();
        #[cfg(test)]
        let _ = tests::LAST_PROGRESS.try_with(|last| last.set(at));
        let deadline = at + if done { wait } else { stall };
        tokio::select! {
            biased;
            result = &mut send => return Ok(result?),
            changed = progress.changed(), if !done => {
                if changed.is_err() { return Err(io::Error::new(io::ErrorKind::BrokenPipe, "Upload interrupted").into()); }
            }
            _ = tokio::time::sleep_until(deadline) => return Err(stalled(if done {
                "Upload response timed out"
            } else { "Upload stalled" }).into()),
        }
    }
}

pub(crate) async fn chunk(resp: &mut Response, idle: Duration) -> Result<Option<Bytes>> {
    Ok(timeout(idle, resp.chunk()).await.map_err(|_| stalled("Response body stalled"))??)
}

pub(crate) async fn read_body(mut resp: Response, idle: Duration, limit: u64) -> Result<Option<Vec<u8>>> {
    if resp.content_length().is_some_and(|n| n > limit) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    while let Some(data) = chunk(&mut resp, idle).await? {
        if bytes.len() as u64 + data.len() as u64 > limit {
            return Ok(None);
        }
        bytes.extend_from_slice(&data);
    }
    Ok(Some(bytes))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::sleep,
    };

    // macOS loopback keeps moving buffered bytes after the peer stops reading,
    // so a blocked upload can progress after paused time has moved on.
    tokio::task_local! {
        pub(super) static LAST_PROGRESS: std::cell::Cell<Instant>;
    }

    /// Drive the provider's actual upload request, including its choice of deadline.
    /// Caller runs on an unpaused current_thread runtime; time is paused here.
    pub(crate) async fn check_upload(send: impl AsyncFn(String, Vec<u8>) -> Result<()>) -> Result<()> {
        use std::io::{BufRead, Read, Write};
        tokio::time::pause();
        for mode in ["blocked", "silent", "slow"] {
            let socket = tokio::net::TcpSocket::new_v4()?;
            // Small window so kernel buffers cannot absorb the whole blocked body.
            socket.set_recv_buffer_size(64 * 1024)?;
            socket.bind("127.0.0.1:0".parse()?)?;
            let listener = socket.listen(1)?.into_std()?;
            listener.set_nonblocking(false)?;
            let url = format!("http://{}/v1.0/me/mailFolders/sent/messages", listener.local_addr()?);
            let size = if mode == "silent" { 65536 } else { 32 << 20 };
            let start = Instant::now();
            let handle = tokio::runtime::Handle::current();
            // A running blocking task stops auto-advance, so paused time moves
            // only by explicit advance or once the peer goes deliberately silent.
            let server = tokio::task::spawn_blocking(move || {
                let mut input = std::io::BufReader::new(listener.accept()?.0);
                let mut line = String::new();
                while input.read_line(&mut line)? > 2 { line.clear(); }
                let mut buf = vec![0; 65536];
                for i in 1..=size / buf.len() {
                    input.read_exact(&mut buf)?;
                    if mode == "blocked" { break; }
                    if mode == "slow" && i % 16 == 0 {
                        handle.block_on(tokio::time::advance(Duration::from_secs(6)));
                    }
                }
                if mode == "slow" {
                    let body = format!(r#"{{"accountId":"a","blobId":"blob","type":"message/rfc822","size":{size}}}"#);
                    let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    input.get_mut().write_all(reply.as_bytes())?;
                    // Hold time still until the client has read the reply and closed.
                    std::io::copy(&mut input, &mut std::io::sink())?;
                }
                // Keep the silent peer open until the client gives up.
                anyhow::Ok(input)
            });
            let client = LAST_PROGRESS.scope(std::cell::Cell::new(start), async {
                let result = send(url, vec![b'a'; size]).await;
                (result, start.elapsed(), LAST_PROGRESS.with(|last| last.get().elapsed()))
            });
            let ((sent, elapsed, idle), served) = tokio::join!(client, server);
            served?.map_err(|err| anyhow::anyhow!("{mode} upload server: {err:#}, client: {sent:?} after {elapsed:?}"))?;
            if mode == "slow" {
                sent?;
                assert!(elapsed > RESPONSE_WAIT);
            } else {
                let (reason, limit) = if mode == "blocked" {
                    ("Upload stalled", UPLOAD_STALL)
                } else {
                    ("Upload response timed out", RESPONSE_WAIT)
                };
                assert_eq!(sent.unwrap_err().root_cause().to_string(), reason, "{mode}");
                assert_eq!(idle.as_secs(), limit.as_secs(), "{mode}: {idle:?} idle");
                // The silent peer read the whole body before time could move.
                if mode == "silent" {
                    assert_eq!(elapsed.as_secs(), limit.as_secs(), "{mode}: {elapsed:?}");
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn upload_backpressure_response_wait_and_read_idle_are_separate() -> Result<()> {
        let mut listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/upload", listener.local_addr()?);
        let client = reqwest::Client::builder().no_proxy().build()?;
        let window = Duration::from_millis(600);
        for mode in ["blocked", "silent", "stalled", "slow"] {
            let size = if mode == "blocked" || mode == "slow" { 32 * 1024 * 1024 } else { 64 * 1024 };
            let server = tokio::spawn(async move {
                let mut input = BufReader::new(listener.accept().await?.0);
                let mut line = String::new();
                while input.read_line(&mut line).await? > 2 {
                    line.clear();
                }
                let mut buf = vec![0; 65536];
                for _ in 0..size / buf.len() {
                    input.read_exact(&mut buf).await?;
                    if mode == "blocked" {
                        break;
                    }
                    if mode == "slow" {
                        sleep(Duration::from_millis(2)).await;
                    }
                }
                if matches!(mode, "stalled" | "slow") {
                    input.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\na").await?;
                    if mode == "slow" {
                        for b in b"bcd" {
                            sleep(window / 2).await;
                            input.get_mut().write_all(&[*b]).await?;
                        }
                    }
                }
                if mode != "slow" {
                    sleep(window * 2).await;
                }
                Ok::<_, io::Error>(listener)
            });
            let sent = send_upload(client.post(&url), Bytes::from(vec![1; size]), window, window).await;
            match mode {
                "blocked" => assert_eq!(sent.unwrap_err().to_string(), "Upload stalled"),
                "silent" => assert_eq!(sent.unwrap_err().to_string(), "Upload response timed out"),
                "stalled" => {
                    assert_eq!(read_body(sent?, window, 10).await.unwrap_err().to_string(), "Response body stalled")
                }
                _ => assert_eq!(read_body(sent?, window, 10).await?.unwrap(), b"abcd"),
            }
            listener = server.await??;
        }
        Ok(())
    }
}
