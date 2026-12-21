//! Delay calculation is shared. Only the caller knows whether replay is safe.
use std::time::Duration;

fn delay(base_ms: u64, attempt: u32, limit: u64) -> Duration {
    Duration::from_millis((base_ms << attempt.min(16)).min(limit * 1000))
}

pub(crate) fn backoff(attempt: u32) -> Duration { delay(15000, attempt, 480) }
pub(crate) fn push_delay(attempt: u32) -> Duration { delay(2000, attempt, 300) }
pub(crate) fn connect_delay(attempt: u32) -> Duration { delay(250, attempt, 60) }
pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap, attempt: u32) -> Duration {
    let seconds = headers.get("retry-after").and_then(|h| h.to_str().ok()).and_then(|s| {
        s.trim().parse::<u64>().ok().or_else(|| {
            let date = jiff::Timestamp::strptime("%a, %d %b %Y %H:%M:%S GMT %z", format!("{s} +0000")).ok()?;
            Some((date.as_second() - jiff::Timestamp::now().as_second()).max(0) as u64)
        })
    });
    seconds.map(|n| Duration::from_secs(n.min(60))).unwrap_or_else(|| delay(2000, attempt, 60))
}

use std::io::ErrorKind;
use jmap_client::Error;

pub(crate) fn jmap_status(error: &Error) -> Option<u32> {
    match error {
        Error::Server(s) => s.split_whitespace().next()?.parse().ok(),
        Error::Problem(p) => p.status(),
        Error::Transport(e) => e.status().map(|s| u32::from(s.as_u16())),
        _ => None,
    }
}

pub(crate) fn http_status(e: &anyhow::Error) -> Option<u32> {
    e.downcast_ref::<Error>().and_then(jmap_status)
        .or_else(|| e.downcast_ref::<reqwest::Error>()?.status().map(|s| u32::from(s.as_u16())))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Class { Interrupted, Unauthorized, RateLimited, Unavailable, Permanent }

pub(crate) fn classify(e: &anyhow::Error) -> Class {
    match http_status(e) {
        Some(401) => Class::Unauthorized,
        Some(429) => Class::RateLimited,
        Some(408 | 500 | 502 | 503 | 504) => Class::Unavailable,
        _ if interrupted(e) => Class::Interrupted,
        _ => Class::Permanent,
    }
}

pub(crate) fn unauthorized(e: &anyhow::Error) -> bool { http_status(e) == Some(401) }

/// Mark rejected credentials at the protocol boundary. A timeout during login or
/// a server response containing words like "sign in" must not trigger a prompt.
#[derive(Debug)]
pub(crate) struct SignInRequired(pub String);

impl std::fmt::Display for SignInRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

pub(crate) fn needs_sign_in(error: &anyhow::Error) -> bool {
    error.is::<SignInRequired>() || unauthorized(error)
        || error.downcast_ref::<reqwest::StatusCode>() == Some(&reqwest::StatusCode::UNAUTHORIZED)
}

// jmap-client's Display omits the transport cause and its Error has no source().
// Only emit known categories. Nested error strings can contain URLs and mail data.
pub(crate) fn transport(e: &reqwest::Error) -> (&'static str, bool) {
    use std::error::Error as _;
    if e.is_timeout() {
        return ("request timed out", true);
    }
    if e.is_dns() {
        return ("DNS lookup failed", true);
    }
    let mut cause = e.source();
    while let Some(err) = cause {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            match io.kind() {
                ErrorKind::ConnectionReset => return ("connection reset by peer", true),
                ErrorKind::ConnectionRefused => return ("connection refused", true),
                ErrorKind::ConnectionAborted => return ("connection aborted", true),
                ErrorKind::NetworkDown | ErrorKind::NetworkUnreachable => {
                    return ("network unreachable", true);
                }
                ErrorKind::HostUnreachable => return ("host unreachable", true),
                ErrorKind::BrokenPipe => return ("broken pipe", true),
                ErrorKind::UnexpectedEof => return ("unexpected end of response", true),
                ErrorKind::InvalidData if e.is_connect() => return ("TLS handshake failed", false),
                _ => {}
            }
        }
        let detail = err.to_string().to_ascii_lowercase();
        if detail.contains("certificate") || detail.contains("tls handshake") {
            return ("TLS verification or handshake failed", false);
        }
        if detail.contains("connection closed before message completed") {
            return ("connection closed before response completed", true);
        }
        cause = err.source();
    }
    if e.is_connect() {
        ("connection failed", true)
    } else if e.is_body() || e.is_decode() {
        ("response body interrupted", true)
    } else if e.is_request() {
        ("request failed before response headers", true)
    } else {
        ("HTTP client error", false)
    }
}

fn interrupted(error: &anyhow::Error) -> bool {
    if error.is::<super::network::NetworkChanged>() {
        return true;
    }
    if matches!(error.downcast_ref::<jmap_client::Error>(),
        Some(jmap_client::Error::Transport(req)) if req.is_body() || req.is_timeout())
    {
        return true;
    }
    error.chain().any(|cause| {
        if matches!(
            cause.downcast_ref::<std::io::Error>().map(std::io::Error::kind),
            Some(
                ErrorKind::TimedOut
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::HostUnreachable
                    | ErrorKind::NetworkDown
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NotConnected
                    | ErrorKind::BrokenPipe
            )
        ) || cause.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_timeout) {
            return true;
        }
        let message = cause.to_string().to_ascii_lowercase();
        [
            "temporary failure in name resolution",
            "network is unreachable",
            "network is down",
            "no route to host",
            "operation timed out",
            "connection timed out",
            "connection reset by peer",
        ]
        .iter()
        .any(|reason| message.contains(reason))
    })
}

#[test]
fn retry_after_parses_seconds_and_dates() {
    let mut h = reqwest::header::HeaderMap::new();
    for (value, expected) in [("3",3), ("Sun, 06 Nov 1994 08:49:37 GMT",0), ("Thu, 01 Jan 2099 00:00:00 GMT",60), ("invalid",4)] {
        h.insert("retry-after", value.parse().unwrap());
        assert_eq!(retry_after(&h, 1).as_secs(), expected);
    }
}

#[test]
fn classify_matches_previous_behaviour() {
    for (code, class) in [("401 Unauthorized",Class::Unauthorized),("429",Class::RateLimited),("503",Class::Unavailable),("403",Class::Permanent)] {
        let error = anyhow::Error::new(Error::Server(code.into())).context("request");
        assert_eq!(classify(&error), class);
        assert_eq!(needs_sign_in(&error), class == Class::Unauthorized);
    }
    assert_eq!(classify(&anyhow::anyhow!("Temporary failure in name resolution")), Class::Interrupted);
    assert_eq!(classify(&std::io::Error::from(ErrorKind::TimedOut).into()), Class::Interrupted);
    assert_eq!(classify(&anyhow::anyhow!("bad credentials")), Class::Permanent);
}

#[test]
fn delays_preserve_their_own_limits() {
    let mut h = reqwest::header::HeaderMap::new();
    assert_eq!(push_delay(u32::MAX).as_secs(), 300);
    assert_eq!(connect_delay(0).as_millis(), 250);
    assert_eq!(retry_after(&h, 2).as_secs(), 8);
    h.insert("retry-after", "125".parse().unwrap());
    assert_eq!(retry_after(&h, 0).as_secs(), 60);
}
