//! Refuse server responses nested deeper than any real message structure.
//!
//! imap-proto parses parenthesized lists (BODYSTRUCTURE, ENVELOPE) recursively without a
//! depth limit, so a server reply with thousands of nested parentheses overflows the stack
//! and aborts the process. This reader sits on the plaintext stream, below the IMAP parser and
//! above TLS and COMPRESS, and fails the connection before such a reply reaches the parser.
//! It also refuses a single literal larger than any real message, which the parser would
//! otherwise hold in memory whole.
use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Deepest list nesting accepted in one response. A BODYSTRUCTURE adds about three levels per
/// nested message; real mail stays far below this.
pub(crate) const MAX_DEPTH: u32 = 48;

/// Largest single item (a message, part or header block) accepted in one response.
/// Providers refuse mail far smaller than this.
pub(crate) const MAX_LITERAL: u64 = 256 << 20;

/// Track list depth across reads, skipping quoted strings and literals.
#[derive(Debug, Default)]
struct Depth {
    depth: u32,
    quoted: bool,
    escaped: bool,
    /// Digits of a `{n}` literal announcement being read.
    count: Option<u64>,
    /// A complete `{n}` awaiting its line break.
    pending: Option<u64>,
    /// Literal bytes still to skip.
    literal: u64,
}

impl Depth {
    fn feed(&mut self, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            if self.literal > 0 {
                let n = buf.len().min(usize::try_from(self.literal).unwrap_or(usize::MAX));
                self.literal -= n as u64;
                buf = &buf[n..];
                continue;
            }
            let b = buf[0];
            buf = &buf[1..];
            if self.quoted {
                match (self.escaped, b) {
                    (true, _) => self.escaped = false,
                    (false, b'\\') => self.escaped = true,
                    (false, b'"') => self.quoted = false,
                    (false, b'\n') => *self = Self::default(),
                    _ => {}
                }
                continue;
            }
            if let Some(n) = self.count {
                match b {
                    b'0'..=b'9' => {
                        self.count = Some(n.saturating_mul(10).saturating_add(u64::from(b - b'0')));
                        continue;
                    }
                    b'+' => continue,
                    b'}' => {
                        self.count = None;
                        if n > MAX_LITERAL {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("IMAP server sent an item larger than {} MiB", MAX_LITERAL >> 20),
                            ));
                        }
                        self.pending = Some(n);
                        continue;
                    }
                    _ => self.count = None,
                }
            }
            if let Some(n) = self.pending {
                match b {
                    b'\r' => continue,
                    b'\n' => {
                        // The response continues after the literal.
                        self.pending = None;
                        self.literal = n;
                        continue;
                    }
                    _ => self.pending = None,
                }
            }
            match b {
                b'"' => self.quoted = true,
                b'{' => self.count = Some(0),
                b'(' => {
                    self.depth += 1;
                    if self.depth > MAX_DEPTH {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("IMAP server response nested more than {MAX_DEPTH} levels deep"),
                        ));
                    }
                }
                b')' => self.depth = self.depth.saturating_sub(1),
                b'\n' => *self = Self::default(),
                _ => {}
            }
        }
        Ok(())
    }
}

/// Switch a guard off when the stream below it starts carrying compressed bytes.
#[derive(Debug, Clone)]
pub(crate) struct Handle(Arc<AtomicBool>);

impl Handle {
    pub fn release(&self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug)]
pub(crate) struct Nesting<S> {
    stream: S,
    active: Arc<AtomicBool>,
    depth: Depth,
    failed: bool,
}

impl<S> Nesting<S> {
    pub fn new(stream: S) -> (Self, Handle) {
        let active = Arc::new(AtomicBool::new(true));
        (Self { stream, active: active.clone(), depth: Depth::default(), failed: false }, Handle(active))
    }

    pub fn into_inner(self) -> S {
        self.stream
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Nesting<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.failed {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, "IMAP response refused")));
        }
        let before = buf.filled().len();
        let result = Pin::new(&mut this.stream).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = result
            && this.active.load(Ordering::Acquire)
            && let Err(e) = this.depth.feed(&buf.filled()[before..])
        {
            this.failed = true;
            buf.set_filled(before);
            return Poll::Ready(Err(e));
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Nesting<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn check(input: &[u8]) -> io::Result<()> {
        let mut d = Depth::default();
        // Feeding in small pieces exercises state carried across reads.
        input.chunks(3).try_for_each(|c| d.feed(c))
    }

    #[test]
    fn real_structures_pass() {
        let nested = format!("* 1 FETCH (BODYSTRUCTURE {}\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 1 1{} \"MIXED\"))\r\n",
            "(".repeat(30), ")".repeat(30));
        check(nested.as_bytes()).unwrap();
        // Parentheses inside quoted strings and literals are text.
        let deep = "(".repeat(500);
        check(format!("* 1 FETCH (ENVELOPE (NIL \"{deep} \\\" {deep}\" NIL))\r\n").as_bytes()).unwrap();
        check(format!("* 1 FETCH (BODY[HEADER] {{{}}}\r\n{deep}\r\n)\r\n", deep.len() + 2).as_bytes()).unwrap();
        check(format!("* 1 FETCH (BINARY[1] ~{{{}+}}\r\n{deep})\r\n", deep.len()).as_bytes()).unwrap();
        // Depth starts again on every response line.
        check(format!("* OK {}\r\n", "(".repeat(40)).repeat(10).as_bytes()).unwrap();
    }

    #[test]
    fn deep_nesting_is_refused() {
        let bomb = format!("* 1 FETCH (BODYSTRUCTURE {}", "(".repeat(5000));
        assert_eq!(check(bomb.as_bytes()).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let at_limit = format!("* 1 FETCH {}", "(".repeat(MAX_DEPTH as usize));
        check(at_limit.as_bytes()).unwrap();
        check(format!("{at_limit}(").as_bytes()).unwrap_err();
        // A literal ends; the parentheses after it count again.
        check(format!("* 1 FETCH (BODY[] {{2}}\r\nab {})\r\n", "(".repeat(60)).as_bytes()).unwrap_err();
    }

    #[test]
    fn oversized_items_are_refused_before_they_arrive() {
        check(format!("* 1 FETCH (BODY[] {{{MAX_LITERAL}}}\r\n").as_bytes()).unwrap();
        let err = check(format!("* 1 FETCH (BODY[] {{{}}}\r\n", MAX_LITERAL + 1).as_bytes()).unwrap_err();
        assert!(err.to_string().contains("larger than 256 MiB"), "{err}");
        check(format!("* 1 FETCH (BINARY[1] ~{{{}+}}\r\n", u64::MAX).as_bytes()).unwrap_err();
        // A quoted string that looks like a literal is text.
        check(format!("* 1 FETCH (ENVELOPE (NIL \"{{{}}}\" NIL))\r\n", u64::MAX).as_bytes()).unwrap();
    }

    #[tokio::test]
    async fn reader_fails_and_stays_failed() {
        let bomb = format!("* OK ready\r\n* 1 FETCH {}", "(".repeat(100));
        let (mut guard, _handle) = Nesting::new(bomb.as_bytes());
        let mut out = vec![];
        assert!(guard.read_to_end(&mut out).await.is_err());
        assert!(guard.read_to_end(&mut out).await.is_err());

        let (mut released, handle) = Nesting::new(bomb.as_bytes());
        handle.release();
        out.clear();
        released.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, bomb.as_bytes());
    }
}
