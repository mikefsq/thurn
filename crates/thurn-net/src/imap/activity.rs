//! Watch the socket below TLS and compression, including commands issued
//! directly on a Session. A timeout permanently disables both directions.
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::{Sleep, sleep},
};

const COMMAND_IDLE: Duration = Duration::from_secs(120);
tokio::task_local! { pub static QUIET_IDLE: (); }

pub(super) async fn connect_socket(host: &str, port: u16) -> io::Result<TcpStream> {
    let tcp = TcpStream::connect((host, port)).await?;
    let ka = socket2::TcpKeepalive::new().with_time(Duration::from_secs(60)).with_interval(Duration::from_secs(15));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let ka = ka.with_retries(4);
    socket2::SockRef::from(&tcp).set_tcp_keepalive(&ka)?;
    Ok(tcp)
}

#[derive(Debug)]
pub struct Watched<S> {
    stream: S,
    timer: Option<Pin<Box<Sleep>>>,
    failed: bool,
}

impl<S: Unpin> Watched<S> {
    pub fn new(stream: S) -> Self {
        Self { stream, timer: None, failed: false }
    }

    fn poll<T>(
        &mut self,
        cx: &mut Context<'_>,
        io: impl FnOnce(Pin<&mut S>, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if !self.failed {
            let result = io(Pin::new(&mut self.stream), cx);
            if result.is_ready() || QUIET_IDLE.try_with(|_| ()).is_ok() {
                self.timer = None;
                return result;
            }
            let timer = self.timer.get_or_insert_with(|| Box::pin(sleep(COMMAND_IDLE)));
            if timer.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.failed = true;
        }
        Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "IMAP operation timed out")))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        self.poll(cx, |s, cx| s.poll_read(cx, buf))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.poll(cx, |s, cx| s.poll_write(cx, buf))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(cx, |s, cx| s.poll_flush(cx))
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(cx, |s, cx| s.poll_shutdown(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::TryStreamExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
    use tokio::time::Instant;

    async fn session() -> (async_imap::Session<Watched<DuplexStream>>, BufReader<DuplexStream>) {
        let (client, server) = tokio::io::duplex(2048);
        let mut server = BufReader::new(server);
        let (client, _) = tokio::join!(async_imap::Client::new(Watched::new(client)).login("u", "p"), async {
            let tag = expect(&mut server, "LOGIN").await;
            server.get_mut().write_all(format!("{tag} OK authenticated\r\n").as_bytes()).await.unwrap();
        });
        (client.unwrap(), server)
    }

    async fn expect(server: &mut BufReader<DuplexStream>, cmd: &str) -> String {
        let mut line = String::new();
        server.read_line(&mut line).await.unwrap();
        assert!(line.contains(cmd), "{line}");
        line.split_whitespace().next().unwrap().to_string()
    }

    #[tokio::test(start_paused = true)]
    async fn silent_commands_poison_both_directions_and_new_session_works() {
        let (mut session1, mut peer) = session().await;
        let start = Instant::now();
        let (result, _) = tokio::join!(
            session1.run_command_and_check_ok("UID STORE 1 +FLAGS (\\Seen)"),
            expect(&mut peer, "UID STORE")
        );
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(start.elapsed() >= COMMAND_IDLE);
        let now = Instant::now();
        assert!(session1.noop().await.is_err());
        assert!(now.elapsed().is_zero());
        let (mut fresh, mut peer) = session().await;
        let (result, _) = tokio::join!(fresh.noop(), async {
            let tag = expect(&mut peer, "NOOP").await;
            peer.get_mut().write_all(format!("{tag} OK done\r\n").as_bytes()).await.unwrap();
        });
        result.unwrap();
        let (socket, _peer) = tokio::io::duplex(1);
        let e = Watched::new(socket).write_all(b"blocked").await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_deadline_is_inactivity_only() {
        for slow in [true, false] {
            let (mut client, mut peer) = session().await;
            let (result, _) = tokio::join!(
                async { client.uid_fetch("1", "BODY.PEEK[]").await.unwrap().try_collect::<Vec<_>>().await },
                async {
                    let tag = expect(&mut peer, "UID FETCH").await;
                    if slow {
                        peer.get_mut().write_all(b"* 1 FETCH (UID 1 BODY[] {5}\r\n").await.unwrap();
                        for _ in 0..5 {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            peer.get_mut().write_all(b"x").await.unwrap();
                        }
                        peer.get_mut().write_all(format!(")\r\n{tag} OK done\r\n").as_bytes()).await.unwrap();
                    }
                }
            );
            if slow {
                assert_eq!(result.unwrap()[0].body(), Some(b"xxxxx".as_slice()));
            } else {
                assert!(result.unwrap_err().to_string().contains("timed out"));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_idle_is_exempt_but_done_is_bounded() {
        for reply in [false, true] {
            let (client, mut peer) = session().await;
            let start = Instant::now();
            let (result, _) = tokio::join!(
                async {
                    let mut h = client.idle();
                    h.init().await.unwrap();
                    {
                        let (fut, _stop) = h.wait_with_timeout(Duration::from_secs(1500));
                        QUIET_IDLE.scope((), fut).await.unwrap();
                    }
                    h.done().await
                },
                async {
                    let tag = expect(&mut peer, "IDLE").await;
                    peer.get_mut().write_all(b"+ accepted\r\n").await.unwrap();
                    expect(&mut peer, "DONE").await;
                    assert!(start.elapsed() >= Duration::from_secs(1500));
                    if reply {
                        peer.get_mut().write_all(format!("{tag} OK done\r\n").as_bytes()).await.unwrap();
                    }
                }
            );
            assert_eq!(result.is_ok(), reply);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silent_greeting_is_bounded_and_keepalive_is_enabled() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let paths = crate::Paths { config_file: home.path().join("config.toml"), data_dir: home.path().join("data") };
        let cfg: crate::config::Config = toml::from_str(
            "[[account]]\nname='a'\nidentity=[{address='a@example.org'}]\nimap={host='unused',user='a'}\nauth={method='password',password='p'}")?;
        let mut acct = cfg.accounts[0].clone();
        let listener = std::sync::Arc::new(std::net::TcpListener::bind("127.0.0.1:0")?);
        let im = acct.imap.as_mut().unwrap();
        im.host = "127.0.0.1".into();
        im.port = Some(listener.local_addr()?.port());
        im.security = crate::config::Security::Plain;
        // Blocking accept holds paused time until the connection exists.
        let accept = || {
            let listener = listener.clone();
            tokio::task::spawn_blocking(move || listener.accept())
        };
        let (tcp, peer) = tokio::join!(connect_socket(&im.host, im.port()), accept());
        let tcp = tcp?;
        assert!(socket2::SockRef::from(&tcp).keepalive()?);
        drop((peer??, tcp));

        let start = Instant::now();
        let (result, peer) = tokio::join!(super::super::connect(&acct, &paths), accept());
        let _peer = peer??;
        assert!(result.err().unwrap().to_string().contains("connection timed out"));
        assert_eq!(start.elapsed().as_secs(), 30);
        Ok(())
    }
}
