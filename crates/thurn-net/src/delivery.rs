//! Whether a failed submission can have reached the server.

/// Marks an error that rules out server acceptance, permitting a later send attempt.
#[derive(Debug)]
pub struct NotSent;

impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not sent")
    }
}

/// A permanent refusal puts scheduled mail on hold for user review.
#[derive(Debug)]
pub struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("refused by the server")
    }
}

/// Whether a not-sent error is a permanent refusal rather than no
/// connection, a failed sign-in, or a temporary refusal.
pub fn refused(e: &anyhow::Error) -> bool {
    let permanent_status = |s: &reqwest::StatusCode| s.is_client_error() && ![401, 403, 408, 429].contains(&s.as_u16());
    e.downcast_ref::<Refused>().is_some() || e.downcast_ref::<reqwest::StatusCode>().is_some_and(permanent_status)
}

/// Whether a `transmit` error certainly left the message unsent. Anything
/// else (a connection lost after the message data) may have been accepted.
pub fn not_sent(e: &anyhow::Error) -> bool {
    // Connection failure precedes submission. Graph also confirms rejection with a 4xx response.
    e.downcast_ref::<NotSent>().is_some()
        || e.downcast_ref::<reqwest::StatusCode>().is_some_and(|s| s.is_client_error())
        || e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_connect))
}
