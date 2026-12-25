//! A scripted Graph server for tests here and in the crates above.
use super::*;

// First consume the entire request. A replay gets a success response so
// the assertion distinguishes lost acknowledgements from safe retries.
pub async fn after_accept(op: Operation, first: u16) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let origin = format!("http://{}/v1.0", listener.local_addr()?);
    let graph = Graph { http: client(&origin)?, origin: origin.clone(), token: String::from("test").into(), budget: Default::default(), background: false, mail_account: None };
    let body = !matches!(op, Operation::Get | Operation::Delete);
    let server = tokio::spawn(async move {
        for status in [first, 200] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            if body {
                let mut data = [0; 4];
                socket.read_exact(&mut data).await.unwrap();
                assert_eq!(&data, b"data");
            }
            if status != 0 {
                let reply = format!("HTTP/1.1 {status} test\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        }
    });
    let result = graph.request(op, &format!("{origin}/me/sendMail"),
        body.then(|| ("text/plain", b"data".to_vec())), None).await;
    server.abort();
    result.map(|_| ())
}
