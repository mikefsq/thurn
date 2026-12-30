//! mail-parser decodes every transfer-encoded body it sees. Keep the headers
//! and part order, but omit payloads the caller doesn't need. Never use this
//! projection for cryptography, scanning, export or file access.
use super::{Attachment, list_parsed};
use mail_parser::{Message, MessageParser};
use thurn_render::mime;
use std::{borrow::Cow, collections::HashMap, ops::Range};

pub struct PreviewMime<'a> {
    raw: Cow<'a, [u8]>,
    sizes: HashMap<usize, usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    Display,
    Index,
    Headers,
}

impl<'a> PreviewMime<'a> {
    pub fn new(raw: &'a [u8]) -> Self {
        Self::project(raw, Purpose::Display)
    }

    /// Preserve searchable body text and calendar invitations, but not inline images.
    pub fn for_index(raw: &'a [u8]) -> Self {
        Self::project(raw, Purpose::Index)
    }

    /// Sender checks only use the outer headers and attachment filenames.
    pub fn for_checks(raw: &'a [u8]) -> Self {
        Self::project(raw, Purpose::Headers)
    }

    fn project(raw: &'a [u8], purpose: Purpose) -> Self {
        let mut files = Vec::new();
        collect(raw, 0, 0, purpose, &mut files);
        if files.is_empty() {
            return Self {
                raw: Cow::Borrowed(raw),
                sizes: HashMap::new(),
            };
        }
        let mut compact = Vec::new();
        let mut sizes = HashMap::new();
        let mut start = 0;
        for (range, size, stub) in files {
            compact.extend_from_slice(&raw[start..range.start]);
            if purpose != Purpose::Headers {
                sizes.insert(compact.len(), size);
            }
            compact.extend_from_slice(stub);
            start = range.end;
        }
        compact.extend_from_slice(&raw[start..]);
        Self {
            raw: Cow::Owned(compact),
            sizes,
        }
    }

    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    pub fn attachments(&self, msg: &Message) -> Vec<Attachment> {
        let mut items = list_parsed(msg, &self.raw);
        for (part, item) in mime::attachments(msg)
            .filter(|p| !p.is_content_type("message", "external-body"))
            .zip(&mut items)
        {
            if let Some(size) = self.sizes.get(&(part.offset_body() as usize)) {
                item.size = *size;
            }
        }
        items
    }
}

type OmittedPart = (Range<usize>, usize, &'static [u8]);

// Walk complete MIME boundary lines only. On malformed or unusual encodings
// leave that part untouched and let the regular parser handle it.
fn collect(raw: &[u8], offset: usize, depth: u8, purpose: Purpose, out: &mut Vec<OmittedPart>) {
    if depth > 24 {
        return;
    }
    let mut end = 0;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        end += line.len();
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    if end >= raw.len() {
        return;
    }
    let Some(headers) = MessageParser::default().parse_headers(&raw[..end]) else {
        return;
    };
    let body = &raw[end..];
    if let Some(ct) = headers.content_type().filter(|ct| ct.ctype().eq_ignore_ascii_case("multipart")) {
        let Some(boundary) = ct.attribute("boundary").filter(|s| !s.is_empty()) else {
            return;
        };
        let marker = format!("--{boundary}");
        let mut start = None;
        let mut at = 0;
        for line in body.split_inclusive(|&c| c == b'\n') {
            if let Some(suffix) = line.strip_prefix(marker.as_bytes()) {
                let suffix = suffix.trim_ascii_end();
                if suffix.is_empty() || suffix == b"--" {
                    if let Some(from) = start {
                        collect(&body[from..at], offset + end + from, depth + 1, purpose, out);
                    }
                    if suffix == b"--" {
                        break;
                    }
                    start = Some(at + line.len());
                }
            }
            at += line.len();
        }
        return;
    }
    // The line break before a MIME delimiter belongs to the boundary.
    let data = if depth == 0 {
        body
    } else {
        body.strip_suffix(b"\r\n").or_else(|| body.strip_suffix(b"\n")).unwrap_or(body)
    };
    let range = offset + end..offset + end + data.len();
    let encoding = headers.root_part().content_transfer_encoding().unwrap_or("");
    let base64 = encoding.eq_ignore_ascii_case("base64");
    let embedded = headers.is_content_type("message", "rfc822") || headers.is_content_type("message", "global");
    // The parser needs a syntactically valid inner header for a nested message.
    let stub: &[u8] = if embedded && !base64 { b"X: 1\r\n\r\nx" } else { b"QUJD" };
    if purpose == Purpose::Headers {
        out.push((range, 0, stub));
        return;
    }
    let attachment = headers.content_disposition().is_some_and(|v| v.is_attachment());
    if headers.is_content_type("text", "calendar")
        || headers.is_content_type("application", "ics")
        || headers.attachment_name().is_some_and(|n| n.to_ascii_lowercase().ends_with(".ics"))
        || headers.is_content_type("message", "external-body")
        || (!attachment && (headers.content_type().is_none()
            || headers.is_content_type("text", "html") || headers.is_content_type("text", "plain")))
        || (purpose == Purpose::Display && headers.content_type().is_some_and(|ct|
            ct.ctype().eq_ignore_ascii_case("image") && (headers.root_part().content_id().is_some() || !attachment)))
    {
        return;
    }
    if base64 {
        if let Some(size) = base64_size(data) {
            out.push((range, size, b"AA=="));
        }
    } else if encoding.eq_ignore_ascii_case("quoted-printable") {
        if let Some(size) = quoted_size(data) {
            out.push((range, size, stub));
        }
    } else if embedded || attachment || headers.content_type().is_some_and(|ct| !ct.ctype().eq_ignore_ascii_case("text")) {
        out.push((range, data.len(), stub));
    }
}

fn base64_size(data: &[u8]) -> Option<usize> {
    let mut n = 0;
    let mut padding = 0;
    for &byte in data {
        match byte {
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            b'=' if padding < 2 => padding += 1,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' if padding == 0 => (),
            _ => return None,
        }
        n += 1;
    }
    (n > 0 && n % 4 == 0).then(|| n / 4 * 3 - padding)
}

// Count bytes in canonical quoted-printable without materializing the file.
// Let mail-parser handle malformed escapes and noncanonical line endings.
fn quoted_size(mut data: &[u8]) -> Option<usize> {
    let mut size = 0;
    while !data.is_empty() {
        match data {
            [b'=', b'\r', b'\n', rest @ ..] => data = rest,
            [b'=', a, b, rest @ ..] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() => {
                size += 1;
                data = rest;
            }
            [b'\r', b'\n', rest @ ..] => {
                size += 2;
                data = rest;
            }
            [b' ' | b'\t', b'\r', ..] | [b'=' | b'\r' | b'\n', ..] => return None,
            _ => {
                size += 1;
                data = &data[1..];
            }
        }
    }
    Some(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn index_preserves_metadata_and_checks_keep_only_headers() {
        let raw = concat!("From: Test <sender@example.org>\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n",
            "--b\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n",
            "--b\r\nContent-Type: image/png; name=logo.png\r\nContent-ID: <logo>\r\nContent-Transfer-Encoding: base64\r\n\r\nYWJjZA==\r\n",
            "--b\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=note.txt\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nA=3DB=\r\nC\r\nD\r\n",
            "--b\r\nContent-Type: message/rfc822; name=forward.eml\r\n\r\nSubject: Private\r\n\r\nText\r\n",
            "--b\r\nContent-Type: application/octet-stream; name=invoice.pdf.exe\r\n\r\nprivate\r\n",
            "--b\r\nContent-Type: text/calendar\r\nContent-Transfer-Encoding: base64\r\n\r\nVEVTVA==\r\n--b--\r\n").as_bytes();
        let parser = MessageParser::default();
        let index = PreviewMime::for_index(raw);
        let msg = parser.parse(index.raw()).unwrap();
        let items = index.attachments(&msg);
        assert_eq!(msg.body_text(0).unwrap(), "hello");
        assert_eq!(items.len(), 5);
        assert_eq!(index.sizes.len(), 4);
        assert!(msg.parts().any(|p| *p.decoded() == *b"TEST"));
        for a in &items {
            assert_eq!(a.size, super::super::bytes(raw, a.index).unwrap().len(), "{}", a.name);
        }
        let headers = PreviewMime::for_checks(raw);
        let compact = std::str::from_utf8(headers.raw()).unwrap();
        for data in ["aGVsbG8=", "YWJjZA==", "A=3DB", "Private", "private", "VEVTVA=="] {
            assert!(!compact.contains(data));
        }
        let checks = parser.parse(headers.raw()).unwrap();
        assert!(checks.attachments().any(|p| p.attachment_name() == Some("invoice.pdf.exe")));
    }

    #[test]
    fn large_attachment_is_excluded_from_preview() {
        let mut raw = b"Content-Type: multipart/mixed; boundary=doc\n\n--doc\nContent-Type: text/plain\n\nbody\n--doc\nContent-Type: application/pdf; name=report.pdf\nContent-Transfer-Encoding: base64\n\n".to_vec();
        let line = format!("{}\n", "A".repeat(76));
        raw.extend_from_slice(line.repeat(20000).as_bytes());
        raw.extend_from_slice(b"--doc--\n");
        let mime = PreviewMime::new(&raw);
        assert!(mime.raw().len() < 256);
        assert!(PreviewMime::for_index(&raw).raw().len() < 256);
        assert!(PreviewMime::for_checks(&raw).raw().len() < 256);
        let msg = MessageParser::default().parse(mime.raw()).unwrap();
        let items = mime.attachments(&msg);
        assert_eq!(items[0].name, "report.pdf");
        assert_eq!(items[0].size, 57 * 20000);
        assert_eq!(msg.body_text(0).unwrap(), "body");
    }

    #[test]
    fn deferred_files_keep_original_indices_and_sizes() {
        let raw = concat!("Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n",
            "Content-Type: text/plain\r\n\r\nhello\r\n--b\r\n",
            "Content-Type: application/pdf\r\nContent-Disposition: attachment; filename=one.pdf\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\nYWJj\r\nZGU=\r\n--b\r\n",
            "Content-Type: multipart/related; boundary=bb\r\n\r\n--bb\r\n",
            "Content-Type: application/octet-stream; name=two.bin\r\nContent-Transfer-Encoding: base64\r\n\r\nYWJjZA==\r\n--bb\r\n",
            "Content-Type: text/calendar\r\nContent-Transfer-Encoding: base64\r\n\r\nQUJD\r\n--bb--\r\n--b--\r\n").as_bytes();
        let mime = PreviewMime::new(raw);
        let msg = MessageParser::default().parse(mime.raw()).unwrap();
        assert_eq!(mime.sizes.len(), 2);
        assert_eq!(msg.body_text(0).unwrap(), "hello");
        let items = mime.attachments(&msg);
        assert_eq!(items.len(), super::super::list(raw).len());
        assert_eq!(*msg.attachments().next().unwrap().decoded(), [0]);
        for item in &items {
            let bytes = super::super::bytes(raw, item.index).unwrap();
            assert_eq!(bytes.len(), item.size);
        }
        assert_eq!(items[0].size, 5);
        assert_eq!(items[1].size, 4);
        assert!(msg.parts().any(|p| *p.decoded() == *b"ABC"));
    }
}
