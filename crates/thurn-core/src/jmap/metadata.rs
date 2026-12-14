//! Retry read-only JMAP metadata calls without restarting the account or its downloads.
use anyhow::Result;
use jmap_client::Error;
use std::io::ErrorKind;
use std::time::Duration;

/// Identify a rejected read without also retrying a failed server write.
#[derive(Debug)]
pub(super) struct RejectedRead(&'static str);

impl std::fmt::Display for RejectedRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JMAP {} unauthorized", self.0)
    }
}

fn status(error: &Error) -> Option<u32> {
    match error {
        Error::Server(s) => s.split_whitespace().next()?.parse().ok(),
        Error::Problem(p) => p.status(),
        Error::Transport(e) => e.status().map(|s| u32::from(s.as_u16())),
        _ => None,
    }
}

// jmap-client's Display omits the transport cause and its Error has no source().
// Only emit known categories. Nested error strings can contain URLs and mail data.
fn transport(e: &reqwest::Error) -> (&'static str, bool) {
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

/// Only pass reads here. A lost response to a write leaves its outcome unknown.
pub(super) async fn read<T, F: Future<Output = jmap_client::Result<T>>>(
    method: &'static str,
    mut request: impl FnMut() -> F,
) -> Result<T> {
    let mut attempt = 1;
    loop {
        let error = match request().await {
            Ok(value) => return Ok(value),
            Err(e) => e,
        };
        let (error, retry) = match (status(&error), error) {
            (Some(401), e) => return Err(anyhow::Error::new(e).context(RejectedRead(method))),
            // Preserve the existing longer exponential wait for rate limits.
            (Some(429), _) => (anyhow::anyhow!("HTTP 429"), attempt <= 8),
            (Some(code @ (408 | 500 | 502 | 503 | 504)), _) => {
                (anyhow::anyhow!("HTTP {code}"), attempt < 3)
            }
            (None, Error::Transport(e)) => {
                let (reason, transient) = transport(&e);
                let reference = e.url().map(|url| crate::logging::request_ref(url.as_str()));
                let context = match reference {
                    Some(id) => format!("{reason} [request {id}]"),
                    None => reason.to_owned(),
                };
                let error = anyhow::Error::new(Error::Transport(e.without_url())).context(context);
                (error, transient && attempt < 3)
            }
            (_, e) => return Err(e.into()),
        };
        if !retry {
            return Err(error.context(format!("JMAP {method} failed on attempt {attempt}")));
        }
        let delay = (1u64 << (attempt - 1)).min(60);
        log::debug!("JMAP {method} attempt {attempt} failed ({error}), retrying in {delay}s");
        tokio::time::sleep(Duration::from_secs(delay)).await;
        attempt += 1;
    }
}
