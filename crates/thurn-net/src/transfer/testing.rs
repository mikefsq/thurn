//! Upload deadlines checked against any provider request.
use super::*;

// macOS loopback keeps moving buffered bytes after the peer stops reading,
// so a blocked upload can progress after paused time has moved on.
tokio::task_local! {
    pub(super) static LAST_PROGRESS: std::cell::Cell<Instant>;
}

/// Drive the provider's actual upload request, including its choice of deadline.
/// Caller runs on an unpaused current_thread runtime; time is paused here.
pub async fn check_upload(send: impl AsyncFn(String, Vec<u8>) -> Result<()>) -> Result<()> {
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
