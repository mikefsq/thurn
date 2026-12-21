//! Only a matching, state-bound response can finish a loopback sign-in.
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub(super) const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(600);
pub(super) const MAX_REQUEST: usize = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

// Descriptions may contain credentials, addresses or control characters.
// Keep known OAuth errors and Microsoft's actionable numeric diagnostic.
pub(super) fn provider_error(error: &str, description: &str) -> anyhow::Error {
    let name = match error {
        "access_denied"
        | "invalid_request"
        | "invalid_client"
        | "invalid_grant"
        | "unauthorized_client"
        | "unsupported_response_type"
        | "unsupported_grant_type"
        | "invalid_scope"
        | "server_error"
        | "temporarily_unavailable"
        | "interaction_required"
        | "login_required"
        | "consent_required"
        | "account_selection_required"
        | "invalid_token"
        | "invalid_resource" => error,
        _ => "OAuth request rejected",
    };
    let code = description
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|s| {
            s.strip_prefix("AADSTS").is_some_and(|digits| {
                (4..=10).contains(&digits.len()) && digits.bytes().all(|c| c.is_ascii_digit())
            })
        });
    let message = code.map_or_else(|| name.to_owned(), |code| format!("{name}: {code}"));
    if matches!(name, "invalid_grant" | "invalid_token" | "interaction_required" | "login_required" | "consent_required" | "account_selection_required")
        || matches!(code, Some("AADSTS65001" | "AADSTS70000"))
    {
        anyhow::Error::msg(crate::sync::retry::SignInRequired(message))
    } else {
        anyhow::Error::msg(message)
    }
}

#[test]
fn rejected_grants_need_sign_in_but_outages_do_not() {
    use crate::sync::retry::needs_sign_in;
    for error in ["invalid_grant", "invalid_token", "interaction_required", "login_required", "consent_required"] {
        assert!(needs_sign_in(&provider_error(error, "").context("renewing token")));
    }
    assert!(!needs_sign_in(&provider_error("temporarily_unavailable", "sign in again")));
    assert!(!needs_sign_in(&anyhow!("token renewal failed: timed out")));
}

enum Answer {
    Code(String),
    Denied(anyhow::Error),
}

impl Answer {
    fn result(self) -> Result<String> {
        match self {
            Self::Code(code) => Ok(code),
            Self::Denied(e) => Err(e),
        }
    }
}

// None means unrelated or malformed. In particular, an error without matching
// state must not cancel a sign-in that's still in progress in another tab.
fn answer(query: &str, state: &str) -> Option<Answer> {
    if query.contains('#') || query.bytes().any(|c| !c.is_ascii_graphic()) {
        return None;
    }
    for (index, _) in query.match_indices('%') {
        if !query
            .as_bytes()
            .get(index + 1..index + 3)?
            .iter()
            .all(u8::is_ascii_hexdigit)
        {
            return None;
        }
    }
    let mut params = HashMap::new();
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if key.is_empty() || params.insert(key, value).is_some() {
            return None;
        }
    }
    if state.is_empty() || params.get("state")? != state {
        return None;
    }
    match (params.get("code"), params.get("error")) {
        (Some(code), None) if !code.is_empty() && code.bytes().all(|c| c.is_ascii_graphic()) => {
            Some(Answer::Code(code.to_string()))
        }
        (None, Some(error)) if !error.is_empty() => Some(Answer::Denied(provider_error(
            error,
            params.get("error_description").map_or("", |s| s.as_ref()),
        ))),
        _ => None,
    }
}

pub(super) fn pasted(input: &str, state: &str) -> Result<String> {
    ensure!(input.len() <= MAX_REQUEST, "Sign-in response too large");
    let input = input.trim();
    let query = match input.split_once('?') {
        Some(("https://localhost" | "https://localhost/" | "", query)) => query,
        None => input,
        _ => return Err(anyhow!("Unexpected sign-in redirect address")),
    };
    answer(query, state)
        .ok_or_else(|| anyhow!("Invalid or mismatched sign-in response"))?
        .result()
}

pub(super) fn check_active(deadline: Instant, cancelled: &AtomicBool) -> Result<()> {
    ensure!(!cancelled.load(Ordering::Acquire), "Sign-in cancelled");
    ensure!(
        Instant::now() < deadline,
        "Sign-in timed out. Start sign-in again."
    );
    Ok(())
}

fn request(bytes: &[u8], host: &str, path: &str, state: &str) -> Option<Answer> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    if req.parse(bytes).ok()? != httparse::Status::Complete(bytes.len())
        || req.method != Some("GET")
        || req.version != Some(1)
    {
        return None;
    }
    let (target, query) = req.path?.split_once('?')?;
    if target != path {
        return None;
    }
    let mut has_host = false;
    for h in req.headers.iter() {
        if h.name.eq_ignore_ascii_case("Host") {
            if has_host || !h.value.eq_ignore_ascii_case(host.as_bytes()) {
                return None;
            }
            has_host = true;
        }
        if h.name.eq_ignore_ascii_case("Transfer-Encoding")
            || (h.name.eq_ignore_ascii_case("Content-Length") && h.value != b"0")
        {
            return None;
        }
    }
    if !has_host {
        return None;
    }
    answer(query, state)
}

fn read_request(
    sock: &mut TcpStream,
    deadline: Instant,
    cancelled: &AtomicBool,
    buf: &mut [u8],
) -> Option<usize> {
    let limit = deadline.min(Instant::now() + REQUEST_TIMEOUT);
    let mut len = 0;
    while len < buf.len() && !cancelled.load(Ordering::Acquire) {
        let remaining = limit.checked_duration_since(Instant::now())?;
        sock.set_read_timeout(Some(remaining)).ok()?;
        let n = sock.read(&mut buf[len..]).ok()?;
        if n == 0 {
            break;
        }
        let start = len.saturating_sub(3);
        len += n;
        if buf[start..len].windows(4).any(|s| s == b"\r\n\r\n") {
            return Some(len);
        }
    }
    None
}

pub(super) fn receive(
    listener: TcpListener,
    redirect: &str,
    state: &str,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<String> {
    let uri = reqwest::Url::parse(redirect)?;
    let host = format!(
        "{}:{}",
        uri.host_str().unwrap(),
        listener.local_addr()?.port()
    );
    listener.set_nonblocking(true)?;
    let mut buf = [0; MAX_REQUEST];
    loop {
        check_active(deadline, cancelled)?;
        let (mut sock, peer) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::Interrupted
                    || e.kind() == std::io::ErrorKind::ConnectionAborted =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if !peer.ip().is_loopback() || sock.set_nonblocking(false).is_err() {
            continue;
        }
        let result = read_request(&mut sock, deadline, cancelled, &mut buf)
            .and_then(|n| request(&buf[..n], &host, uri.path(), state));
        check_active(deadline, cancelled)?;
        let (status, body) = match &result {
            Some(Answer::Code(_)) => (
                "200 OK",
                "Return to Thurn to finish signing in. You can close this tab.",
            ),
            Some(Answer::Denied(_)) => ("200 OK", "Sign-in failed. Return to Thurn."),
            None => ("400 Bad Request", "Invalid sign-in response."),
        };
        if sock.set_write_timeout(Some(Duration::from_secs(1))).is_ok() {
            let _ = write!(
                sock,
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
        if let Some(response) = result {
            return response.result();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ambiguous_responses_and_untrusted_errors() {
        for query in [
            "state=s&code=",
            "code=c",
            "state=s&state=s&code=c",
            "state=s&code=c&%63ode=d",
            "state=s&code=c&error=access_denied",
            "state=s&code=a%0Ab",
            "state=s&code=a%ZZ",
            "state=s&code=a%FF",
            "error=access_denied",
            "error=access_denied&state=wrong",
            "state=s&code=x#extra",
            "state=s&code=x&error=&error=invalid_grant",
        ] {
            assert!(answer(query, "s").is_none(), "{query}");
        }
        for addr in [
            "https://localhost.evil.test/",
            "https://localhost:9999/",
            "https://localhost/unexpected",
            "http://localhost/",
        ] {
            assert!(pasted(&format!("{addr}?state=s&code=x"), "s").is_err());
        }
        let denied = pasted(
            "state=s&error=access_denied&error_description=AADSTS65004%3A%20private%0Atext",
            "s",
        );
        assert_eq!(
            denied.unwrap_err().to_string(),
            "access_denied: AADSTS65004"
        );
        assert_eq!(
            provider_error("private", "secret").to_string(),
            "OAuth request rejected"
        );
    }

    #[test]
    fn only_the_expected_browser_request_is_accepted() {
        let valid = "GET /?state=s&code=c HTTP/1.1\r\nHost: localhost:8123\r\n\r\n";
        let parse = |s: &str| request(s.as_bytes(), "localhost:8123", "/", "s");
        assert!(parse(valid).is_some());
        for (old, new) in [
            ("GET", "POST"),
            ("GET", "HEAD"),
            ("/?", "/other?"),
            ("/?", "http://localhost:8123/?"),
            ("localhost", "example.org"),
            ("8123", "8124"),
            ("Host:", "X-Host:"),
            ("Host:", "Host: localhost:8123\r\nHost:"),
            ("Host:", "Content-Length: 4\r\nHost:"),
            ("Host:", "Transfer-Encoding: chunked\r\nHost:"),
        ] {
            assert!(parse(&valid.replace(old, new)).is_none(), "{new}");
        }
    }

    #[test]
    fn unrelated_requests_leave_the_real_callback_pending() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let redirect = format!("http://{addr}/oauth/fastmail");
        let server = std::thread::spawn(move || {
            receive(
                listener,
                &redirect,
                "s",
                Instant::now() + Duration::from_secs(6),
                &AtomicBool::new(false),
            )
        });
        let send = |path: &str| {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            write!(stream, "GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).unwrap();
            assert!(
                reply.contains("Cache-Control: no-store")
                    && reply.contains("Referrer-Policy: no-referrer")
            );
            assert!(!reply.contains("private"));
            reply
        };
        drop(TcpStream::connect(addr).unwrap());
        for path in [
            "/favicon.ico",
            "/?code=private&state=s",
            "/oauth/fastmail?state=bad&error=access_denied",
        ] {
            assert!(send(path).starts_with("HTTP/1.1 400"));
        }
        assert!(send("/oauth/fastmail?code=private%2Bcode&state=s").starts_with("HTTP/1.1 200"));
        assert_eq!(server.join().unwrap().unwrap(), "private+code");
    }

    #[test]
    fn limits_wait_time_and_read_size() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(&vec![b'a'; MAX_REQUEST]).unwrap();
        let (mut sock, _) = listener.accept().unwrap();
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            read_request(
                &mut sock,
                Instant::now() + REQUEST_TIMEOUT,
                &cancelled,
                &mut [0; MAX_REQUEST]
            ),
            None
        );
        let uri = format!("http://{addr}/");
        let deadline = Instant::now() + Duration::from_millis(100);
        let error = receive(listener.try_clone().unwrap(), &uri, "s", deadline, &cancelled).unwrap_err();
        assert!(error.to_string().contains("timed out") && Instant::now() >= deadline);
        let _stalled = TcpStream::connect(addr).unwrap();
        let deadline = Instant::now() + Duration::from_millis(100);
        let error = receive(
            listener.try_clone().unwrap(),
            &uri,
            "s",
            deadline,
            &cancelled,
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        cancelled.store(true, Ordering::Release);
        let error = receive(
            listener,
            &uri,
            "s",
            Instant::now() + SIGN_IN_TIMEOUT,
            &cancelled,
        )
        .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
    }
}
