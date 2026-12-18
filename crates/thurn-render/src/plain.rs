//! Display cleanup for mail labeled text/plain. The result is always literal
//! text. A renderer embedding it in HTML must still escape it.
use lol_html::{
    HtmlRewriter, MemorySettings, Settings, doc_comments, doctype, element, html_content::ContentType,
};
use std::borrow::Cow;

// Newsletter generators pad the preview with repeated figure space + combining
// grapheme joiner pairs. Some emit the HTML references verbatim in text/plain.
// Only remove runs, preserving literal examples and ordinary Unicode spacing.
fn without_preview_padding(input: &str) -> Cow<'_, str> {
    let mut text = Cow::Borrowed(input);
    for pair in ["&#8199;&#847;", "&amp;#8199;&amp;#847;", "\u{2007}\u{34f}"] {
        if !text.contains(pair) {
            continue;
        }
        let mut cleaned = String::new();
        let mut rest = text.as_ref();
        while let Some((before, after)) = rest.split_once(pair) {
            cleaned.push_str(before);
            // Plain alternatives can put a space between every pair or
            // wrap the run across lines. Keep whitespace outside the run.
            let mut tail = after;
            let mut count = 1;
            // U+2007 itself is whitespace and starts the decoded pair.
            while let Some(next) = tail.trim_start_matches([' ', '\t', '\n']).strip_prefix(pair) {
                tail = next;
                count += 1;
            }
            if count < 3 {
                cleaned.push_str(pair);
                cleaned.push_str(&after[..after.len() - tail.len()]);
            } else if !before.ends_with(char::is_whitespace)
                && !tail.is_empty()
                && !tail.starts_with(char::is_whitespace)
            {
                cleaned.push(' ');
            }
            rest = tail;
        }
        cleaned.push_str(rest);
        text = Cow::Owned(cleaned);
    }
    text
}

pub(super) fn clean(input: &str) -> String {
    let stripped = if input.contains('<') { strip_markup(input) } else { Cow::Borrowed(input) };
    let text = if stripped.contains('\r') {
        Cow::Owned(stripped.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        stripped
    };
    let text = without_preview_padding(&text);
    let mut out = String::with_capacity(text.len());
    let mut blank = false;
    for line in text.lines() {
        if line.chars().all(|c| c.is_whitespace() || matches!(c, '\u{200b}' | '\u{feff}' | '\u{200c}')) {
            blank = true;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank { "\n\n" } else { "\n" });
        }
        blank = false;
        if line.contains('\t') {
            out.push_str(&line.replace('\t', "    "));
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Some multipart generators flatten the entire plain part into one line.
/// Transfer only structural breaks from matching HTML words. Never replace
/// the sender's text, URLs or spacing with HTML labels or renderer wrapping.
pub(super) fn recover_breaks<'a>(text: &'a str, html: &crate::Rendered) -> Cow<'a, str> {
    if text.contains(['\r', '\n']) || text.len() > 512 * 1024 {
        return Cow::Borrowed(text);
    }
    let words: Vec<_> = text.split_whitespace().collect();
    let mut remaining = words.as_slice();
    let mut matched = 0;
    let mut paragraph = true;
    let mut out = String::new();
    let mut tail = text;
    for spans in &html.lines {
        let line: String =
            spans.iter().filter(|(_, k)| !matches!(k, crate::Kind::Marker(_))).map(|(s, _)| s.as_str()).collect();
        let line = line.trim();
        if line.is_empty() {
            paragraph = true;
            continue;
        }
        let item = line.strip_prefix("* ");
        for (i, word) in item.unwrap_or(line).split_whitespace().enumerate() {
            // Allow short runs unique to either version (preheaders, URL
            // expansions, image labels). Never rescan the whole document.
            let Some(skip) = remaining.iter().take(12).position(|&w| w == word) else { continue };
            if i == 0 && (paragraph || item.is_some()) {
                let offset = remaining[skip].as_ptr().addr() - tail.as_ptr().addr();
                if !tail[..offset].trim().is_empty() {
                    out.push_str(tail[..offset].trim_end());
                    out.push_str(if paragraph { "\n\n" } else { "\n" });
                    tail = &tail[offset..];
                }
            }
            matched += 1;
            remaining = &remaining[skip + 1..];
        }
        paragraph = false;
    }
    if out.is_empty() || matched * 4 < words.len() * 3 {
        return Cow::Borrowed(text);
    }
    out.push_str(tail);
    Cow::Owned(out)
}

fn strip_markup(input: &str) -> Cow<'_, str> {
    let settings = Settings::new()
        .with_memory_settings(MemorySettings::new().with_max_allowed_memory_usage(4 << 20))
        .append_document_content_handler(doctype!(|d| {
            d.remove();
            Ok(())
        }))
        .append_document_content_handler(doc_comments!(|c| {
            c.remove();
            Ok(())
        }))
        .append_element_content_handler(element!("*", |el| {
            // Recognize HTML tags, not arbitrary angle brackets. In particular,
            // keep <address@example.org>, <https://...> and type parameters.
            match el.tag_name().as_str() {
                "script" | "style" | "template" | "title" | "iframe" | "noscript" | "svg" | "object" | "meta"
                | "link" | "base" | "input" | "embed" | "source" | "wbr" | "area" | "track" | "col" => el.remove(),
                "img" => el.replace(&el.get_attribute("alt").unwrap_or_default(), ContentType::Html),
                "br" | "hr" => el.replace("\n", ContentType::Text),
                "p" | "div" | "li" | "tr" | "blockquote" | "section" | "article" | "header" | "footer" | "pre"
                | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "dt" | "dd" | "address" | "aside" | "nav"
                | "figure" | "figcaption" | "details" | "summary" | "fieldset" | "legend" => {
                    el.before("\n", ContentType::Text);
                    el.after("\n", ContentType::Text);
                    el.remove_and_keep_content();
                }
                "td" | "th" => {
                    el.after(" ", ContentType::Text);
                    el.remove_and_keep_content();
                }
                "a" | "b" | "strong" | "i" | "em" | "s" | "u" | "small" | "big" | "mark" | "del" | "ins"
                | "sub" | "sup" | "code" | "font" | "span" | "q" | "cite" | "strike" | "label" | "button"
                | "html" | "head" | "body" | "form" | "main" | "center" | "ul" | "ol" | "dl" | "table"
                | "thead" | "tbody" | "tfoot" | "caption" | "colgroup" | "picture" | "time" | "abbr" | "bdi"
                | "bdo" | "kbd" | "samp" | "var" | "tt" | "nobr" | "video" | "audio" | "canvas" | "select"
                | "option" | "textarea" => el.remove_and_keep_content(),
                _ => {}
            }
            Ok(())
        }));
    let mut bytes = Vec::with_capacity(input.len());
    let mut rewriter = HtmlRewriter::new(settings, |chunk: &[u8]| bytes.extend_from_slice(chunk));
    if rewriter.write(input.as_bytes()).and_then(|()| rewriter.end()).is_err() {
        return Cow::Owned(mail_parser::decoders::html::html_to_text(input));
    }
    if bytes == input.as_bytes() {
        return Cow::Borrowed(input);
    }
    Cow::Owned(html_escape::decode_html_entities(&String::from_utf8_lossy(&bytes)).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_markup_and_script_contents_from_the_plain_part_only() {
        let text = concat!(
            "<!doctype html><html><head><title>Title</title><style>hidden</style></head><body>",
            "<!-- ignore --><ScRiPt type='text/javascript'>\nif (a < b) alert(1);\n</SCRIPT>",
            "<p>First <b>line</b> &amp; more<br>Next</p><p><a href='https://hidden.example'>Visible</a></p>",
            "</body></html>"
        );
        let raw = format!("Content-Type: text/plain\r\n\r\n{text}");
        let raw = raw.as_bytes();
        assert_eq!(crate::bodies(raw).text.as_deref(), Some(text));
        let shown = crate::render_message(raw, 80, crate::Choice::Text);
        assert_eq!(shown.rendered.plain_text(), "First line & more\nNext\n\nVisible");
        assert!(shown.rendered.links.is_empty());
        assert_eq!(crate::quotable_text(raw), shown.rendered.plain_text());
    }

    #[test]
    fn restore_only_matching_structure_in_flat_alternatives() {
        let html = "<p>Dear readers,</p><p>See <a href='https://other.example/'>https://example.org/</a> for details.</p><ul><li>Check today</li><li>Check tomorrow</li></ul>";
        let flat = "Dear readers,  See https://example.org/ for details. Check today Check tomorrow";
        let expected = "Dear readers,\n\nSee https://example.org/ for details.\nCheck today\nCheck tomorrow";
        for width in [20, 76, 300] {
            let layout = crate::html_to_text(html, width);
            assert_eq!(recover_breaks(flat, &layout), expected);
            assert_eq!(recover_breaks(expected, &layout), expected);
            let other = "Dear readers, See something else unrelated to the other version";
            assert_eq!(recover_breaks(other, &layout), other);
        }
        let raw = format!(
            "Content-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n{}\r\n--b\r\nContent-Type: text/html\r\n\r\n{html}\r\n--b--\r\n",
            flat.replace("details", "det=\r\nails")
        );
        let body = crate::quotable_body(&crate::bodies(raw.as_bytes()).for_display());
        assert_eq!(body.plain_text(), expected);
        assert_eq!(body.links.len(), 1);
        assert_eq!(body.links[0].url, "https://example.org/");
        assert_eq!(crate::quotable_text(raw.as_bytes()), expected);
    }

    #[test]
    fn remove_newsletter_preview_spacers_only() {
        for pair in ["&#8199;&#847;", "&amp;#8199;&amp;#847;", "\u{2007}\u{34f}"] {
            let padding = pair.repeat(150);
            let text = format!("Tax season\r\n{padding}\r\n\r\nFind out when\r\nhttps://example.com/");
            let raw = format!("Content-Type: text/plain; charset=utf-8\r\n\r\n{text}");
            assert_eq!(crate::quotable_text(raw.as_bytes()), "Tax season\n\nFind out when\nhttps://example.com/");
            assert_eq!(clean(&format!("Before{padding}after")), "Before after");
            assert_eq!(clean(&format!("A{pair}B")), format!("A{pair}B"));
            assert_eq!(clean(&format!("A{pair} {pair}B")), format!("A{pair} {pair}B"));
            assert_eq!(clean(&format!("A{pair} \r\n{pair}\t{pair}B")), "A B");
        }
    }

    #[test]
    fn quoted_printable_spaced_preview_padding() {
        let padding = ["&#8199;&#847;"; 180].join(" ");
        let raw = format!(
            "Content-Type: text/plain\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n\
             Heading\r\n{}{}\r\n\r\nDetails\r\nhttps://example.com/",
            padding.replace(";&#847;", ";=\r\n&#847;"), "=20".repeat(179)
        );
        assert_eq!(crate::quotable_text(raw.as_bytes()), "Heading\n\nDetails\nhttps://example.com/");
    }

    #[test]
    fn condense_blank_lines_without_flattening_text() {
        assert_eq!(
            clean("\r\n\n  First\r\tSecond\r\n\r\n   \n\u{200b}\u{200c}\n\n> Reply\r\r"),
            "  First\n    Second\n\n> Reply"
        );
        let ordinary = "A <a@example.org>\n<https://example.org/>\n2 < 3 && 4 > 1\nVec<T>\n-- \nName";
        assert_eq!(clean(ordinary), ordinary);
        assert_eq!(clean(&format!("<strong>Hi</strong>\n{ordinary}")), format!("Hi\n{ordinary}"));
        assert_eq!(clean("Read me<script>hide until EOF"), "Read me");
        assert_eq!(clean("<img alt='Read &amp; reply' src='https://image.example/'>"), "Read & reply");
    }
}
