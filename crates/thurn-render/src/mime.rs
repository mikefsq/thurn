//! Shared reads of a parsed message.
use mail_parser::{DecodeProblems, Message, MessagePart, PartFlags, PartKind};
use std::borrow::Cow;

/// Every leaf part not shown as text, in message order. Unlike
/// `Message::attachments`, includes media the sender placed between texts.
/// Such a photo must stay saveable and scannable.
pub fn attachments<'m>(msg: &'m Message<'_>) -> impl Iterator<Item = MessagePart<'m>> {
    msg.root().parts().filter(|p| match p.kind() {
        PartKind::Multipart => false,
        PartKind::Text | PartKind::Html => !p.in_text_body() && !p.in_html_body() && !named_alternative(p),
        _ => true,
    })
}

/// Parts of the HTML body, in message order. Unlike `Message::html_body`,
/// includes an HTML alternative that carries a file name.
pub fn html_parts<'m>(msg: &'m Message<'_>) -> impl Iterator<Item = MessagePart<'m>> {
    msg.root().parts().filter(|p| p.in_html_body() || named_alternative(p))
}

/// The parser takes an HTML alternative with a file name for an attachment.
/// It is still the message body, unless the sender marked it as attachment.
fn named_alternative(part: &MessagePart) -> bool {
    matches!(part.kind(), PartKind::Html)
        && part.parent().is_some_and(|p| p.is_content_type("multipart", "alternative"))
        && !part.content_disposition().is_some_and(|d| d.is_attachment())
}

/// Decoded content. Text is converted to UTF-8. Empty for a multipart.
pub fn contents<'m>(part: &MessagePart<'m>) -> Cow<'m, [u8]> {
    match part.text() {
        Some(Cow::Borrowed(text)) => Cow::Borrowed(text.as_bytes()),
        Some(Cow::Owned(text)) => Cow::Owned(text.into_bytes()),
        None if part.is_multipart() => Cow::Borrowed(b""),
        None => part.decoded(),
    }
}

/// True when the decoded content may differ from what other mail programs show.
pub fn damaged(part: &MessagePart) -> bool {
    part.has_problems() || part.decoded_checked().1 != DecodeProblems::default()
}

/// True when the parser hit a limit and left content unread.
pub fn incomplete(msg: &Message) -> bool {
    msg.parts().any(|p| p.flags().intersects(PartFlags::LIMIT_REACHED | PartFlags::NESTING_LIMIT))
}

/// True when the message has more header data than the parser reads.
pub fn headers_cut(msg: &Message) -> bool {
    msg.root_part().flags().contains(PartFlags::HEADER_LIMIT)
}

/// Text after the colon of the last field with this name.
pub fn header_raw<'m>(msg: &'m Message<'_>, name: &str) -> Option<&'m str> {
    std::str::from_utf8(msg.headers().get(name)?.raw_value()).ok()
}

/// Items of a References or In-Reply-To field.
pub fn text_items(list: Option<mail_parser::TextList>) -> Vec<String> {
    list.map(|l| l.iter().map(str::to_owned).collect()).unwrap_or_default()
}

#[test]
fn named_html_alternative_is_the_body() {
    let raw = |disposition: &str| format!("Content-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nplain\r\n\
        --b\r\nContent-Type: text/html; name=\"mail.html\"\r\n{disposition}\r\n<p>rich</p>\r\n--b--\r\n");
    for (disposition, html, files) in [("", Some("<p>rich</p>"), 0), ("Content-Disposition: inline\r\n", Some("<p>rich</p>"), 0),
        ("Content-Disposition: attachment\r\n", None, 1)] {
        let raw = raw(disposition);
        let msg = mail_parser::MessageParser::default().parse(raw.as_bytes()).unwrap();
        let bodies = crate::parsed_bodies(&msg);
        assert_eq!((bodies.text.as_deref(), bodies.html.as_deref()), (Some("plain"), html), "{disposition}");
        assert_eq!(attachments(&msg).count(), files, "{disposition}");
    }
}

#[test]
fn media_between_texts_is_an_attachment() {
    let raw = concat!("Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\none\r\n",
        "--b\r\nContent-Type: image/jpeg; name=a.jpg\r\nContent-Disposition: inline; filename=a.jpg\r\nContent-Transfer-Encoding: base64\r\n\r\nQUJD\r\n",
        "--b\r\nContent-Type: text/plain\r\n\r\ntwo\r\n",
        "--b\r\nContent-Type: text/csv; charset=iso-8859-1\r\nContent-Disposition: attachment; filename=a.csv\r\n\r\n\u{e9}\r\n--b--\r\n");
    let raw: Vec<u8> = raw.chars().map(|c| c as u8).collect();
    let msg = mail_parser::MessageParser::default().parse(&raw).unwrap();
    let parts: Vec<_> = attachments(&msg).map(|p| (p.attachment_name().unwrap(), contents(&p).into_owned())).collect();
    assert_eq!(parts, [("a.jpg", b"ABC".to_vec()), ("a.csv", "é".as_bytes().to_vec())]);
    assert!(!attachments(&msg).any(|p| damaged(&p)));
}
