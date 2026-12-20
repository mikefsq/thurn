//! Render message HTML as text, list link destinations, and generate sanitized HTML for
//! offline browser viewing.

#[cfg(feature = "blitz")]
pub mod blitz;
pub mod browser;
mod css;
pub mod links;
mod plain;

/// A bounded, single-line version of the first body text for mailbox rows.
pub fn preview_excerpt(text: &str) -> String {
    let prefix = &text[..text.floor_char_boundary(text.len().min(8192))];
    let clean = plain::clean(prefix);
    let mut words = clean.lines().map(str::trim).take_while(|s| *s != "--")
        .filter(|s| !s.starts_with('>')).flat_map(str::split_whitespace);
    let Some(first) = words.next() else { return String::new() };
    first.chars().chain(words.flat_map(|word| std::iter::once(' ').chain(word.chars())))
        .filter(|c| !c.is_control()).take(400).collect()
}

#[test]
fn excerpt_preserves_unicode_and_skips_quoted_text() {
    assert_eq!(preview_excerpt("Hi  there!\r\n> old reply\n\tNew\n-- \nSignature"), "Hi there! New");
    assert_eq!(preview_excerpt(&"界".repeat(4000)), "界".repeat(400));
}

pub use links::Link;
use html2text::render::RichAnnotation;
use mail_parser::{MessageParser, MimeHeaders, PartType};

/// Style or link annotation for a rendered text span.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Plain,
    Strong,
    Emphasis,
    Code,
    /// One-based index into `Rendered::links`.
    Link(usize),
    /// Generated reference number, omitted when quoting a message.
    Marker(usize),
    /// Alternative text for an image.
    Image,
}

/// Each line contains styled spans. Link spans reference the shared list by number.
#[derive(Clone, Debug, Default)]
pub struct Rendered {
    pub lines: Vec<Vec<(String, Kind)>>,
    pub links: Vec<Link>,
}

impl Rendered {
    pub fn plain_text(&self) -> String {
        self.lines.iter().map(|l| l.iter().map(|(s, _)| s.as_str()).collect::<String>()).collect::<Vec<_>>().join("\n")
    }
}

/// Wrap HTML to 20–400 columns and number links in reading order.
pub fn html_to_text(html: &str, width: usize) -> Rendered {
    let width = width.clamp(20, 400);
    // Email templates often use tables for spacing.
    let lines = match html2text::config::rich().no_table_borders().lines_from_read(html.as_bytes(), width) {
        Ok(l) => l,
        Err(_) => return text_to_rendered(&strip_tags(html)),
    };
    let mut out = Rendered::default();
    // Accumulate the label across styled spans and line breaks.
    let mut open: Option<(String, String, usize)> = None;
    for line in lines {
        let mut spans: Vec<(String, Kind)> = vec![];
        for ts in line.tagged_strings() {
            let link = ts.tag.iter().find_map(|a| if let RichAnnotation::Link(u) = a { Some(u.clone()) } else { None });
            if open.as_ref().is_some_and(|(u, _, _)| Some(u) != link.as_ref()) {
                let (u, words, n) = open.take().unwrap();
                out.links.push(links::inspect(n, &words, &u));
                let marker = (format!(" [{n}]"), Kind::Marker(n));
                // Keep the marker on the same line as the last word of the link.
                match out.lines.last_mut() {
                    Some(prev) if spans.is_empty() => prev.push(marker),
                    _ => spans.push(marker),
                }
            }
            let kind = if let Some(u) = &link {
                let n = match &mut open {
                    Some((_, words, n)) => {
                        words.push_str(&ts.s);
                        *n
                    }
                    None => {
                        let n = out.links.len() + 1;
                        open = Some((u.clone(), ts.s.clone(), n));
                        n
                    }
                };
                Kind::Link(n)
            } else if ts.tag.iter().any(|a| matches!(a, RichAnnotation::Image(_))) {
                Kind::Image
            } else if ts.tag.iter().any(|a| matches!(a, RichAnnotation::Strong)) {
                Kind::Strong
            } else if ts.tag.iter().any(|a| matches!(a, RichAnnotation::Emphasis)) {
                Kind::Emphasis
            } else if ts.tag.iter().any(|a| matches!(a, RichAnnotation::Code | RichAnnotation::Preformat(_))) {
                Kind::Code
            } else {
                Kind::Plain
            };
            spans.push((ts.s.clone(), kind));
        }
        // html2text pads each line to the requested width.
        while spans.last().is_some_and(|(s, _)| s.trim().is_empty()) {
            spans.pop();
        }
        if let Some((s, _)) = spans.last_mut() {
            let t = s.trim_end().len();
            s.truncate(t);
        }
        out.lines.push(spans);
    }
    if let Some((u, words, n)) = open.take() {
        out.links.push(links::inspect(n, &words, &u));
        if let Some(last) = out.lines.last_mut() {
            last.push((format!(" [{n}]"), Kind::Marker(n)));
        }
    }
    out.links.sort_by_key(|l| l.n);
    while out.lines.last().is_some_and(|l| l.iter().all(|(s, _)| s.trim().is_empty())) {
        out.lines.pop();
    }
    out
}

/// Recover readable text if html2text rejects the input.
fn strip_tags(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Number URLs in plain text using the same markers as HTML links.
pub fn text_to_rendered(text: &str) -> Rendered {
    let mut out = Rendered::default();
    for line in text.lines() {
        let line = line.replace('\t', "    ").replace('\r', "");
        let mut spans = vec![];
        let mut at = 0;
        for (a, b) in links::find_in_text(&line) {
            if a > at {
                spans.push((line[at..a].to_string(), Kind::Plain));
            }
            let n = out.links.len() + 1;
            let url = &line[a..b];
            let full = if url.to_ascii_lowercase().starts_with("www.") { format!("http://{url}") } else { url.to_string() };
            out.links.push(links::inspect(n, "", &full));
            spans.push((url.to_string(), Kind::Link(n)));
            spans.push((format!(" [{n}]"), Kind::Marker(n)));
            at = b;
        }
        if at < line.len() || spans.is_empty() {
            spans.push((line[at..].to_string(), Kind::Plain));
        }
        out.lines.push(spans);
    }
    out
}

/// Body alternatives found in the original MIME message.
pub struct Bodies {
    pub text: Option<String>,
    pub html: Option<String>,
}

impl Bodies {
    /// Clean the copy used for reading and replying. Keep the source intact for draft editing.
    pub fn for_display(mut self) -> Self {
        self.text = self.text.map(|text| plain::clean(&text));
        self
    }
}

pub fn bodies(raw: &[u8]) -> Bodies {
    let Some(msg) = MessageParser::default().parse(raw) else { return Bodies { text: None, html: None } };
    parsed_bodies(&msg)
}

pub fn parsed_bodies(msg: &mail_parser::Message) -> Bodies {
    let real = |ids: &[u32], sub: &str| {
        ids.iter().find_map(|&i| {
            let p = msg.parts.get(i as usize)?;
            let is = p.content_type().map(|c| c.ctype().eq_ignore_ascii_case("text") && c.subtype().is_some_and(|s| s.eq_ignore_ascii_case(sub)));
            // MIME defaults a missing Content-Type to text/plain.
            let is = is.unwrap_or(sub == "plain");
            match (&p.body, is) {
                (PartType::Text(t), true) | (PartType::Html(t), true) => Some(t.to_string()),
                _ => None,
            }
        })
    };
    Bodies { text: real(&msg.text_body, "plain"), html: real(&msg.html_body, "html") }
}

/// Preferred body when both MIME alternatives exist.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Choice {
    /// Prefer plain text unless it appears to be a placeholder.
    #[default]
    Auto,
    Text,
    Html,
}

/// Rendered body and metadata for the body selector.
#[derive(Clone, Debug, Default)]
pub struct Shown {
    pub rendered: Rendered,
    /// True when the displayed text came from HTML.
    pub html: bool,
    /// Both MIME alternatives are available.
    pub both: bool,
    /// User-facing explanation for an automatic switch to HTML.
    pub auto_reason: Option<&'static str>,
}

fn words(s: &str) -> usize {
    s.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count()
}

/// Explain why the plain-text alternative appears to lack the message content.
fn placeholder(text: &str, html_text: &str) -> Option<&'static str> {
    let (tw, hw) = (words(text), words(html_text));
    let low = text.to_lowercase();
    const STAND_INS: [&str; 8] = [
        "in your browser",
        "as a web page",
        "does not support html",
        "doesn't support html",
        "cannot display html",
        "can't display html",
        "html version",
        "this is an html",
    ];
    if tw == 0 {
        Some("the text version is empty")
    } else if tw < 60 && STAND_INS.iter().any(|p| low.contains(p)) {
        Some("the text version only points to the HTML")
    } else if hw >= 20 && tw * 5 < hw {
        Some("the text version is only a placeholder")
    } else {
        None
    }
}

/// Choose a MIME body and wrap HTML to the requested column count.
pub fn render_message(raw: &[u8], width: usize, choice: Choice) -> Shown {
    render_bodies(&bodies(raw).for_display(), width, choice)
}

pub fn render_bodies(b: &Bodies, width: usize, choice: Choice) -> Shown {
    let both = b.text.is_some() && b.html.is_some();
    match (&b.text, &b.html, choice) {
        (Some(t), Some(h), Choice::Auto) => {
            let html = html_to_text(h, width);
            match placeholder(t, &html.plain_text()) {
                Some(why) => Shown { rendered: html, html: true, both, auto_reason: Some(why) },
                None => Shown { rendered: text_to_rendered(&plain::recover_breaks(t, &html)), html: false, both, auto_reason: None },
            }
        }
        (_, Some(h), Choice::Html) | (None, Some(h), _) => Shown { rendered: html_to_text(h, width), html: true, both, auto_reason: None },
        (Some(t), _, _) => Shown { rendered: text_to_rendered(t), html: false, both, auto_reason: None },
        (None, None, _) => Shown::default(),
    }
}

/// The Text view and Reply share the same unprefixed text. Keep the link
/// report for inspection, but leave numbering and rich styling out of the text.
pub fn quotable_body(bodies: &Bodies) -> Rendered {
    let mut body = render_bodies(bodies, 76, Choice::Auto).rendered;
    for line in &mut body.lines {
        let mut text = String::new();
        for (s, kind) in line.iter() {
            if !matches!(kind, Kind::Marker(_)) { text.push_str(s); }
        }
        text.truncate(text.trim_end().len());
        *line = vec![(text, Kind::Plain)];
    }
    while body.lines.last().is_some_and(|l| l[0].0.is_empty()) {
        body.lines.pop();
    }
    body
}

pub fn quotable_text(raw: &[u8]) -> String {
    quotable_body(&bodies(raw).for_display()).plain_text()
}

/// Return the Content-ID, media type, and bytes of each part with a Content-ID.
pub fn inline_parts(raw: &[u8]) -> Vec<(String, String, Vec<u8>)> {
    let Some(msg) = MessageParser::default().parse(raw) else { return vec![] };
    parsed_inline_parts(&msg)
}

pub fn parsed_inline_parts(msg: &mail_parser::Message) -> Vec<(String, String, Vec<u8>)> {
    msg.parts
        .iter()
        .filter_map(|p| {
            let id = p.content_id()?.trim_matches(['<', '>']).to_string();
            let ct = p
                .content_type()
                .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")).to_ascii_lowercase())
                .unwrap_or_else(|| "application/octet-stream".into());
            Some((id, ct, p.contents().to_vec()))
        })
        .collect()
}

/// Display names and addresses as a comma-separated header.
pub fn address_list(a: Option<&mail_parser::Address>) -> String {
        a.map(|a| {
            a.iter()
                .map(|x| match (x.name(), x.address()) {
                    (Some(n), Some(e)) => format!("{n} <{e}>"),
                    (n, e) => n.or(e).unwrap_or("").to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
    }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_links_are_numbered_and_inspected() {
        let r = html_to_text(
            "<p>Hello <b>you</b>. Please <a href=\"https://evil.example/login\">www.mybank.com</a> now, \
             or read <a href='https://docs.example/'>the docs</a>.</p><img src='https://track.example/p.gif' alt='logo'>",
            80,
        );
        let text = r.plain_text();
        assert!(text.contains("www.mybank.com [1]") && text.contains("the docs [2]"), "{text}");
        assert_eq!(r.links.len(), 2);
        assert!(r.links[0].warnings[0].contains("the text says mybank.com"), "{:?}", r.links[0]);
        assert!(r.links[1].warnings.is_empty());
        assert!(r.lines.iter().flatten().any(|(s, k)| *k == Kind::Strong && s == "you"));
        assert!(!text.contains("track.example"), "image URLs aren't shown as text: {text}");
    }

    #[test]
    fn marker_stays_with_a_link_at_line_end() {
        let r = html_to_text("<p><a href='https://a.example/'>first link</a><br>next line</p>", 80);
        assert_eq!(r.plain_text(), "first link [1]\nnext line");
    }

    fn alt(text: &str, html: &str) -> Vec<u8> {
        format!(
            "Content-Type: multipart/alternative; boundary=B\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\n{text}\r\n--B\r\nContent-Type: text/html\r\n\r\n{html}\r\n--B--\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn picks_text_or_html() {
        let both = alt("plain version of the note", "<p>html <i>version</i> of the note</p>");
        let s = render_message(&both, 80, Choice::Auto);
        assert!(!s.html && s.both && s.rendered.plain_text().contains("plain version"));
        let s = render_message(&both, 80, Choice::Html);
        assert!(s.html && s.rendered.plain_text().contains("html version"));
        let only_html = b"Content-Type: text/html\r\n\r\n<p>only <a href='https://x.example/'>here</a></p>";
        let s = render_message(only_html, 80, Choice::Text);
        assert!(s.html && !s.both && s.rendered.plain_text().contains("here [1]") && s.rendered.links[0].host == "x.example");
    }

    #[test]
    fn placeholder_text_versions_show_the_html() {
        let long = "<p>".to_string() + &"The below wire transfer has been processed today. ".repeat(5) + "</p>";
        let s = render_message(&alt("FTN", &long), 80, Choice::Auto);
        assert!(s.html && s.auto_reason == Some("the text version is only a placeholder"));
        let s = render_message(&alt("View this email in your browser.", "<p>The real newsletter.</p>"), 80, Choice::Auto);
        assert!(s.html && s.auto_reason == Some("the text version only points to the HTML"));
        assert!(!render_message(&alt("FTN", &long), 80, Choice::Text).html);
    }
}

#[test]
fn address_list_formats_names_and_bare_addresses() {
    let msg = mail_parser::MessageParser::default().parse_headers(&b"From: \"A B\" <a@x>, c@y, Group: d@z;\r\n\r\n"[..]).unwrap();
    assert_eq!(address_list(msg.from()), "A B <a@x>, c@y, d@z");
    assert_eq!(address_list(None), "");
}
