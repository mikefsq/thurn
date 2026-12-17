//! One local clamd session per scan or burst of incoming messages.
//! Only one stream is outstanding, so we drain each reply before writing more.
use anyhow::{Context, Result, ensure};
use socket2::{SockAddr, Socket, Type};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

const PROBE: Duration = Duration::from_millis(500);
const SCAN: Duration = Duration::from_secs(120);

fn endpoints(config: &str) -> Vec<SockAddr> {
    let mut addresses = vec![];
    let mut port = None;
    let mut hosts = vec![];
    for line in config.lines() {
        let Some((key, value)) = line.trim().split_once(char::is_whitespace) else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        match key {
            #[cfg(unix)]
            "LocalSocket" if value.starts_with('/') => {
                if let Ok(addr) = SockAddr::unix(value) {
                    addresses.push(addr);
                }
            }
            "TCPSocket" => port = value.parse::<u16>().ok(),
            "TCPAddr" => hosts.push(value),
            _ => {}
        }
    }
    // The clamd TCP protocol has no transport security. Never send mail off-host.
    if let Some(port) = port.filter(|p| *p != 0) {
        if hosts.is_empty() {
            hosts.push("localhost");
        }
        for host in hosts {
            let v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
            let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
            let mut add = |ip| addresses.push(SockAddr::from(SocketAddr::new(ip, port)));
            match host {
                "localhost" => {
                    add(v4);
                    add(v6);
                }
                "0.0.0.0" => add(v4),
                "::" => add(v6),
                _ => {
                    if let Ok(ip) = host.parse::<IpAddr>()
                        && ip.is_loopback()
                    {
                        add(ip);
                    }
                }
            }
        }
    }
    addresses
}

fn config_paths() -> Vec<PathBuf> {
    #[cfg(unix)]
    return [
        "/etc/clamav/clamd.conf",
        "/etc/clamd.conf",
        "/etc/clamd.d/scan.conf",
        "/opt/homebrew/etc/clamav/clamd.conf",
        "/usr/local/etc/clamav/clamd.conf",
        "/usr/local/etc/clamd.conf",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect();
    #[cfg(windows)]
    {
        let mut paths: Vec<_> = ["ProgramFiles", "ProgramData"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(|dir| PathBuf::from(dir).join("ClamAV/clamd.conf"))
            .collect();
        if let Some(exe) = crate::platform::launch::which("clamd") {
            paths.push(exe.with_file_name("clamd.conf"));
        }
        paths
    }
}

pub(super) struct Session {
    socket: BufReader<Socket>,
    id: u64,
    ready: bool,
}

impl Session {
    pub(super) fn detect() -> Option<Self> {
        let probe = |config: &str| {
            endpoints(config)
                .iter()
                .find_map(|addr| Self::connect(addr).ok())
        };
        if let Some(path) = crate::env("CLAMD_CONFIG") {
            return probe(&std::fs::read_to_string(path).ok()?);
        }
        let mut configured = false;
        for path in config_paths() {
            if let Ok(config) = std::fs::read_to_string(path) {
                configured = true;
                if let Some(session) = probe(&config) {
                    return Some(session);
                }
            }
        }
        if configured {
            return None;
        }
        // Distribution defaults for systems where clamd.conf is private.
        probe(
            "LocalSocket /run/clamav/clamd.ctl\nLocalSocket /run/clamav/clamd.sock\nLocalSocket /run/clamd.scan/clamd.sock",
        )
    }

    fn connect(addr: &SockAddr) -> Result<Self> {
        let mut socket = Socket::new(addr.domain(), Type::STREAM, None)?;
        socket.connect_timeout(addr, PROBE)?;
        if addr.as_socket().is_some() {
            socket.set_tcp_nodelay(true)?;
        }
        socket.set_read_timeout(Some(PROBE))?;
        socket.set_write_timeout(Some(PROBE))?;
        socket.write_all(b"zIDSESSION\0zPING\0")?;
        let mut session = Self {
            socket: BufReader::new(socket),
            id: 0,
            ready: false,
        };
        ensure!(session.reply()? == "PONG", "Invalid clamd handshake");
        session.socket.get_ref().set_read_timeout(Some(SCAN))?;
        session.socket.get_ref().set_write_timeout(Some(SCAN))?;
        session.ready = true;
        Ok(session)
    }

    fn reply(&mut self) -> Result<String> {
        let mut buf = vec![];
        (&mut self.socket).take(4096).read_until(0, &mut buf)?;
        ensure!(buf.pop() == Some(0), "Incomplete clamd reply");
        let line = std::str::from_utf8(&buf)?;
        ensure!(!line.chars().any(char::is_control), "Invalid clamd reply");
        ensure!(
            !line.contains("INSTREAM size limit exceeded"),
            "Attachment exceeds the clamd stream size limit"
        );
        self.id += 1;
        let reply = line
            .strip_prefix(&format!("{}: ", self.id))
            .context("Mismatched clamd reply")?;
        Ok(reply.to_owned())
    }

    /// A rejected stream may have left unread bytes or closed the socket.
    /// Start a fresh IDSESSION before submitting the next file.
    pub(super) fn ensure_ready(&mut self) -> Result<()> {
        if !self.ready {
            let _ = self.socket.get_ref().shutdown(std::net::Shutdown::Both);
            *self = Self::detect().context("Could not reconnect to clamd")?;
        }
        Ok(())
    }

    pub(super) fn scan(&mut self, mut data: impl Read) -> Result<Option<String>> {
        ensure!(self.ready, "ClamAV session interrupted");
        // Any I/O failure or unexpected reply invalidates the entire session.
        self.ready = false;
        let socket = self.socket.get_mut();
        socket.write_all(b"zINSTREAM\0")?;
        let mut chunk = [0u8; 32 * 1024 + 4];
        loop {
            let n = data.read(&mut chunk[4..])?;
            chunk[..4].copy_from_slice(&(n as u32).to_be_bytes());
            socket.write_all(&chunk[..4 + n])?;
            if n == 0 {
                break;
            }
        }
        let reply = self.reply()?;
        let result = reply
            .strip_prefix("stream: ")
            .context("ClamAV did not return a stream verdict")?;
        let detection = if result == "OK" {
            None
        } else {
            Some(
                result
                    .strip_suffix(" FOUND")
                    .filter(|name| !name.trim().is_empty())
                    .context("ClamAV could not scan this attachment")?
                    .to_owned(),
            )
        };
        self.ready = true;
        Ok(detection)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.ready {
            let _ = self.socket.get_mut().write_all(b"zEND\0");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn discovery_keeps_streams_local() {
        assert!(endpoints("TCPSocket 3310\nTCPAddr 192.0.2.10").is_empty());
        assert!(endpoints("TCPAddr localhost").is_empty());
        let local = endpoints("# comment\nTCPSocket 3310\nTCPAddr 127.0.0.1\nTCPAddr ::1");
        assert_eq!(local.len(), 2);
        for addr in local {
            let addr = addr.as_socket().unwrap();
            assert!(addr.ip().is_loopback());
            assert_eq!(addr.port(), 3310);
        }
        #[cfg(unix)]
        assert!(endpoints("LocalSocket \"/run/clamav/clamd.ctl\"")[0].is_unix());
    }

    fn daemon(replies: &[&'static [u8]]) -> (SockAddr, std::thread::JoinHandle<Vec<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().into();
        let replies = replies.to_vec();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut hello = [0; 17];
            socket.read_exact(&mut hello).unwrap();
            assert_eq!(&hello, b"zIDSESSION\0zPING\0");
            socket.write_all(b"1: PONG\0").unwrap();
            let mut files = vec![];
            for reply in replies {
                let mut cmd = [0; 10];
                socket.read_exact(&mut cmd).unwrap();
                assert_eq!(&cmd, b"zINSTREAM\0");
                let mut file = vec![];
                loop {
                    let mut length = [0; 4];
                    socket.read_exact(&mut length).unwrap();
                    let n = u32::from_be_bytes(length) as usize;
                    if n == 0 {
                        break;
                    }
                    assert!(n <= 32 * 1024);
                    let start = file.len();
                    file.resize(start + n, 0);
                    socket.read_exact(&mut file[start..]).unwrap();
                }
                files.push(file);
                socket.write_all(reply).unwrap();
            }
            files
        });
        (addr, server)
    }

    #[test]
    fn one_session_matches_each_attachment_to_its_reply() -> Result<()> {
        let (addr, server) = daemon(&[
            b"2: stream: OK\0",
            b"3: stream: Test FOUND\0",
            b"4: stream: OK\0",
        ]);
        let mut session = Session::connect(&addr)?;
        let data = vec![42; 90_000];
        assert_eq!(session.scan(&data[..])?, None);
        assert_eq!(session.scan(&b"sample"[..])?.as_deref(), Some("Test"));
        assert_eq!(session.scan(std::io::empty())?, None);
        assert_eq!(server.join().unwrap(), [data, b"sample".to_vec(), vec![]]);
        Ok(())
    }

    #[test]
    fn errors_never_clear_a_file_or_reuse_the_session() -> Result<()> {
        for replies in [
            &[b"3: stream: OK\0".as_slice()],
            &[b"2: stream: OK"],
            &[b"2: stream: read error ERROR\0"],
            &[b"2: INSTREAM size limit exceeded. ERROR\0"],
            &[b"2: OK\0"],
            &[b""],
        ] {
            let (addr, server) = daemon(replies);
            let mut session = Session::connect(&addr)?;
            assert!(session.scan(&b"sample"[..]).is_err());
            assert!(session.scan(std::io::empty()).is_err());
            server.join().unwrap();
        }
        Ok(())
    }
}
