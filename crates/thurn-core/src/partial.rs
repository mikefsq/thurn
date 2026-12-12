//! Use the server's MIME structure to identify deferred attachments. Replace each
//! omitted part with a message/external-body marker and retrieval instructions:
//!
//! ```text
//! Content-Type: message/external-body; access-type=x-thurn; size=2411724
//! Content-Description: Fetch the omitted attachment with thurn-cli complete <message-id>
//!
//! <the original part's MIME headers>
//! ```
//!
//! `thurn-cli complete` later replaces the file with the full original.

use std::collections::HashSet;

/// Common representation for IMAP BODYSTRUCTURE and JMAP bodyStructure.
#[derive(Clone, Debug)]
pub enum Node {
    Multipart { boundary: String, children: Vec<Node> },
    Leaf { content_type: String, attachment: bool, size: u64 },
}

/// One-based MIME path. For example, [2, 1] identifies IMAP section 2.1.
pub type Path = Vec<u32>;

pub fn section(p: &[u32]) -> String {
    p.iter().map(u32::to_string).collect::<Vec<_>>().join(".")
}

/// Keep readable text and invitations available offline regardless of attachment size.
fn always_keep(content_type: &str, attachment: bool) -> bool {
    match content_type {
        "text/calendar" | "application/ics" => true,
        "text/plain" | "text/html" => !attachment,
        _ => false,
    }
}

/// A zero limit defers all eligible attachments. An empty plan means fetch the whole message.
pub fn plan(root: &Node, limit: u64) -> Option<HashSet<Path>> {
    fn walk(n: &Node, path: &mut Path, limit: u64, out: &mut HashSet<Path>) {
        match n {
            Node::Multipart { children, .. } => {
                for (i, c) in children.iter().enumerate() {
                    path.push(i as u32 + 1);
                    walk(c, path, limit, out);
                    path.pop();
                }
            }
            Node::Leaf { content_type, attachment, size } => {
                if !always_keep(content_type, *attachment) && *size > limit {
                    out.insert(path.clone());
                }
            }
        }
    }
    if !matches!(root, Node::Multipart { .. }) {
        return None;
    }
    let mut out = HashSet::new();
    walk(root, &mut vec![], limit, &mut out);
    (!out.is_empty()).then_some(out)
}

/// Fetch every part’s headers so deferred attachments retain their names and media types.
pub fn sections(root: &Node, omit: &HashSet<Path>) -> Vec<(Path, bool)> {
    fn walk(n: &Node, path: &mut Path, omit: &HashSet<Path>, out: &mut Vec<(Path, bool)>) {
        if let Node::Multipart { children, .. } = n {
            for (i, c) in children.iter().enumerate() {
                path.push(i as u32 + 1);
                out.push((path.clone(), true));
                match c {
                    Node::Multipart { .. } => walk(c, path, omit, out),
                    Node::Leaf { .. } if !omit.contains(path) => out.push((path.clone(), false)),
                    Node::Leaf { .. } => {}
                }
                path.pop();
            }
        }
    }
    let mut out = vec![];
    walk(root, &mut vec![], omit, &mut out);
    out
}

fn ends_blank(mut h: Vec<u8>) -> Vec<u8> {
    while h.ends_with(b"\r\n") || h.ends_with(b"\n") {
        h.pop();
    }
    h.extend_from_slice(b"\r\n\r\n");
    h
}

/// Reconstruct MIME boundaries around fetched parts and placeholders for deferred bodies.
pub fn assemble(
    header: &[u8],
    root: &Node,
    omit: &HashSet<Path>,
    message_id: &str,
    mime: &dyn Fn(&[u32]) -> Option<Vec<u8>>,
    body: &dyn Fn(&[u32]) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    #[allow(clippy::too_many_arguments)]
    fn multipart(
        out: &mut Vec<u8>,
        boundary: &str,
        children: &[Node],
        path: &mut Path,
        omit: &HashSet<Path>,
        message_id: &str,
        mime: &dyn Fn(&[u32]) -> Option<Vec<u8>>,
        body: &dyn Fn(&[u32]) -> Option<Vec<u8>>,
    ) -> Option<()> {
        for (i, c) in children.iter().enumerate() {
            path.push(i as u32 + 1);
            out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            let headers = ends_blank(mime(path)?);
            match c {
                Node::Multipart { boundary: b, children: cs } => {
                    out.extend_from_slice(&headers);
                    multipart(out, b, cs, path, omit, message_id, mime, body)?;
                }
                Node::Leaf { size, .. } if omit.contains(path) => {
                    out.extend_from_slice(
                        format!(
                            "Content-Type: message/external-body; access-type=x-thurn; size={size}\r\n\
                             Content-Description: Fetch the omitted attachment with thurn-cli complete {message_id}\r\n\r\n"
                        )
                        .as_bytes(),
                    );
                    out.extend_from_slice(&headers);  // Preserve the original headers inside the external-body placeholder.
                }
                Node::Leaf { .. } => {
                    out.extend_from_slice(&headers);
                    out.extend_from_slice(&body(path)?);
                    out.extend_from_slice(b"\r\n");
                }
            }
            path.pop();
        }
        out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        Some(())
    }
    let Node::Multipart { boundary, children } = root else { return None };
    let mut out = ends_blank(header.to_vec());
    multipart(&mut out, boundary, children, &mut vec![], omit, message_id, mime, body)?;
    Some(out)
}

/// Metadata recovered from a deferred attachment’s external-body marker.
#[derive(Clone, Debug, PartialEq)]
pub struct Omitted {
    /// Empty when the original part omitted its filename.
    pub name: String,
    pub content_type: String,
    pub size: u64,
}

pub(crate) fn has_placeholder(raw: &[u8]) -> bool {
    use mail_parser::{Message, MessageParser, MimeHeaders, PartType};

    fn contains_marker(message: &Message<'_>) -> bool {
        message.parts.iter().any(|part| {
            if let PartType::Message(nested) = &part.body {
                return contains_marker(nested);
            }
            part.is_content_type("message", "external-body")
                && part.content_type().and_then(|t| t.attribute("access-type"))
                    .is_some_and(|v| v.eq_ignore_ascii_case("x-thurn"))
        })
    }
    raw.windows(7).any(|w| w.eq_ignore_ascii_case(b"x-thurn"))
        && MessageParser::default().parse(raw).as_ref().is_some_and(contains_marker)
}

/// Preserve MIME order so placeholder positions match the attachment list.
pub fn omitted(raw: &[u8]) -> Vec<Omitted> {
    let text = String::from_utf8_lossy(raw);
    let mut out = vec![];
    let mut rest = &text[..];
    while let Some(i) = rest.find("access-type=x-thurn") {
        let after = &rest[i..];
        let size = after
            .split("size=")
            .nth(1)
            .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        // The external-body payload starts with the deferred part’s original headers.
        let phantom = after.split_once("\r\n\r\n").or_else(|| after.split_once("\n\n")).map(|(_, p)| p).unwrap_or("");
        let phantom = phantom.split("\r\n\r\n").next().unwrap_or("").split("\n\n").next().unwrap_or("");
        let lower = phantom.to_ascii_lowercase();
        let param = |key: &str| {
            let at = lower.find(key)? + key.len();
            let v = &phantom[at..];
            Some(match v.strip_prefix('"') {
                Some(q) => q.split('"').next().unwrap_or("").to_string(),
                None => v.split(|c: char| c == ';' || c.is_whitespace()).next().unwrap_or("").to_string(),
            })
            .filter(|v| !v.is_empty())
        };
        let content_type = phantom
            .lines()
            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-type:").map(|v| v.split(';').next().unwrap_or("").trim().to_string()))
            .unwrap_or_else(|| "application/octet-stream".into());
        let name = param("filename=").or_else(|| param("name=")).unwrap_or_default();
        out.push(Omitted { name, content_type, size });
        rest = &after["access-type=x-thurn".len()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Node {
        // Fixture sections cover a text alternative, large PDF, invitation and small image.
        Node::Multipart {
            boundary: "BB".into(),
            children: vec![
                Node::Multipart {
                    boundary: "AA".into(),
                    children: vec![
                        Node::Leaf { content_type: "text/plain".into(), attachment: false, size: 20 },
                        Node::Leaf { content_type: "text/html".into(), attachment: false, size: 40 },
                    ],
                },
                Node::Leaf { content_type: "application/pdf".into(), attachment: true, size: 2_000_000 },
                Node::Leaf { content_type: "text/calendar".into(), attachment: true, size: 900_000 },
                Node::Leaf { content_type: "image/png".into(), attachment: true, size: 5_000 },
            ],
        }
    }

    #[test]
    fn plans_by_size() {
        let t = tree();
        let none = plan(&t, 0).unwrap();
        assert_eq!(none, [vec![2], vec![4]].into_iter().collect());
        let small = plan(&t, 10_000).unwrap();
        assert_eq!(small, [vec![2]].into_iter().collect());
        assert!(plan(&t, u64::MAX).is_none());
        assert!(plan(&Node::Leaf { content_type: "application/pdf".into(), attachment: true, size: 9 }, 0).is_none());
    }

    #[test]
    fn assembles_with_markers() {
        let t = tree();
        let omit = plan(&t, 10_000).unwrap();
        let mime = |p: &[u32]| -> Option<Vec<u8>> {
            Some(match section(p).as_str() {
                "1" => b"Content-Type: multipart/alternative; boundary=AA\r\n\r\n".to_vec(),
                "1.1" => b"Content-Type: text/plain\r\n\r\n".to_vec(),
                "1.2" => b"Content-Type: text/html\r\n\r\n".to_vec(),
                "2" => b"Content-Type: application/pdf; name=\"report.pdf\"\r\nContent-Disposition: attachment; filename=\"report.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\n".to_vec(),
                "3" => b"Content-Type: text/calendar\r\n\r\n".to_vec(),
                "4" => b"Content-Type: image/png\r\nContent-Transfer-Encoding: base64\r\n\r\n".to_vec(),
                _ => return None,
            })
        };
        let body = |p: &[u32]| -> Option<Vec<u8>> {
            Some(match section(p).as_str() {
                "1.1" => b"hello".to_vec(),
                "1.2" => b"<p>hello</p>".to_vec(),
                "3" => b"BEGIN:VCALENDAR\r\nEND:VCALENDAR".to_vec(),
                "4" => b"iVBORw0KGgo=".to_vec(),
                s => panic!("body of omitted part {s} must not be needed"),
            })
        };
        let header = b"From: a@x.org\r\nSubject: s\r\nMessage-ID: <m1@x.org>\r\nContent-Type: multipart/mixed; boundary=BB\r\n\r\n";
        let raw = assemble(header, &t, &omit, "m1@x.org", &mime, &body).unwrap();
        let msg = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert_eq!(msg.body_text(0).unwrap().trim(), "hello");
        let s = String::from_utf8_lossy(&raw);
        assert!(s.contains("Fetch the omitted attachment with thurn-cli complete m1@x.org"));
        assert!(s.contains("BEGIN:VCALENDAR") && s.contains("iVBORw0KGgo="));
        assert_eq!(omitted(&raw), vec![Omitted { name: "report.pdf".into(), content_type: "application/pdf".into(), size: 2_000_000 }]);
        let secs: Vec<String> = sections(&t, &omit).iter().map(|(p, m)| format!("{}{}", section(p), if *m { ".MIME" } else { "" })).collect();
        assert_eq!(secs, ["1.MIME", "1.1.MIME", "1.1", "1.2.MIME", "1.2", "2.MIME", "3.MIME", "3", "4.MIME", "4"]);
    }
}
