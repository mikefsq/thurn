//! Styled text of the message editor, with its HTML and plain-text forms.
use std::{collections::HashMap, ops::Range, rc::Rc};
use crate::compose::Carried;

pub const BOLD: u8 = 1;
pub const ITALIC: u8 = 2;
pub const UNDERLINE: u8 = 4;
pub const STRIKE: u8 = 8;
pub const BIG: u8 = 16;
pub const SMALL: u8 = 32;
pub const QUOTE: u8 = 64;
/// Draft line of a shared file. The user cannot type into it.
pub const SHARED: u8 = 128;
/// Styles the toolbar sets and typing continues.
pub const TYPED: u8 = BOLD | ITALIC | UNDERLINE | STRIKE | BIG | SMALL;

/// Stands for one picture in the text.
const OBJECT: char = '\u{fffc}';

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Style {
    pub bits: u8,
    pub link: Option<Rc<str>>,
    /// Index into Document::pictures.
    pub picture: Option<usize>,
}

impl Style {
    pub fn of(bits: u8) -> Self { Self { bits, ..Self::default() } }
    pub fn has(&self, bit: u8) -> bool { self.bits & bit != 0 }
}

/// Decoded picture beside the bytes that get sent.
pub struct Embedded<I> {
    pub mime: String,
    pub bytes: Vec<u8>,
    pub image: I,
}

/// Each client chooses its native image representation.
pub trait Decode: Sized {
    fn decode(bytes: &[u8]) -> Option<Self>;
}

impl<I: Decode> Embedded<I> {
    /// None when the bytes do not decode.
    pub fn decode(mime: &str, bytes: Vec<u8>) -> Option<Rc<Self>> {
        let image=I::decode(&bytes)?;
        Some(Rc::new(Self { mime: mime.into(), bytes, image }))
    }
}

#[derive(Clone, Debug, Default)]
pub struct Para {
    pub text: String,
    /// Byte length and style. Covers the whole text.
    pub spans: Vec<(usize, Style)>,
    /// Style of the newline after this paragraph.
    pub end: Style,
    /// Misspelled byte ranges.
    pub bad: Vec<Range<usize>>,
    pub checked: bool,
}

impl Para {
    fn new(text: &str, style: &Style) -> Self {
        let mut p = Self::default();
        p.push(text, style);
        p
    }

    fn push(&mut self, text: &str, style: &Style) {
        if text.is_empty() { return; }
        self.text.push_str(text);
        match self.spans.last_mut() {
            Some((n, last)) if last == style => *n += text.len(),
            _ => self.spans.push((text.len(), style.clone())),
        }
    }

    /// Byte range and style of each run.
    pub fn runs(&self) -> impl Iterator<Item = (Range<usize>, &Style)> {
        self.spans.iter().scan(0, |at, (n, style)| { let from = *at; *at += n; Some((from..*at, style)) })
    }

    fn style_at(&self, byte: usize) -> &Style {
        self.runs().find(|(r, _)| r.contains(&byte)).map_or(&self.end, |(_, s)| s)
    }

    fn cut(&self, range: Range<usize>) -> Self {
        let mut p = Self::default();
        for (r, style) in self.runs() {
            let (a, b) = (r.start.max(range.start), r.end.min(range.end));
            if a < b { p.push(&self.text[a..b], style); }
        }
        p.bad = self.bad.iter().filter(|r| r.start >= range.start && r.end <= range.end)
            .map(|r| r.start - range.start..r.end - range.start).collect();
        p
    }

    fn join(&mut self, next: Self) {
        let shift = self.text.len();
        let mut at = 0;
        for (n, style) in next.spans {
            self.push(&next.text[at..at + n], &style);
            at += n;
        }
        self.bad.extend(next.bad.into_iter().map(|r| r.start + shift..r.end + shift));
        self.end = next.end;
    }

    fn restyle(&mut self, range: Range<usize>, change: &dyn Fn(&mut Style)) {
        let old = std::mem::take(&mut self.spans);
        let text = std::mem::take(&mut self.text);
        let mut at = 0;
        for (n, style) in old {
            let cuts = [at, range.start.clamp(at, at + n), range.end.clamp(at, at + n), at + n];
            for (i, w) in cuts.windows(2).enumerate() {
                let mut s = style.clone();
                // A protected line keeps only its protection.
                if i == 1 && !s.has(SHARED) { change(&mut s); }
                self.push(&text[w[0]..w[1]], &s);
            }
            at += n;
        }
    }
}

/// Paragraphs joined by newlines. Never empty.
pub type Fragment = Vec<Para>;

pub fn fragment(text: &str, style: &Style) -> Fragment {
    text.split('\n').map(|line| Para { end: style.clone(), ..Para::new(line, style) }).collect()
}

pub fn fragment_text(f: &Fragment) -> String {
    f.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos { pub line: usize, pub byte: usize }

pub struct Document<I> {
    pub paras: Vec<Para>,
    pub pictures: Vec<Rc<Embedded<I>>>,
    pub rich: bool,
}

impl<I> Default for Document<I> {
    fn default() -> Self { Self { paras: vec![Para::default()], pictures: vec![], rich: false } }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// HTML list type and marker length in bytes.
pub fn list_marker(line: &str) -> Option<(&'static str, usize)> {
    if line.starts_with("• ") { return Some(("ul", "• ".len())); }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    (line[digits..].starts_with(". ") && line[..digits].parse::<i32>().is_ok()).then_some(("ol", digits + 2))
}

fn html_line(block: Option<&str>, plain: &str, inner: &str) -> String {
    match block {
        Some("ul") => format!("<li>{inner}</li>"),
        Some("ol") => {
            let number = plain.split_once('.').expect("ordered list marker").0;
            format!("<li value=\"{number}\">{inner}</li>")
        }
        _ if inner.is_empty() => "<div><br></div>".into(),
        _ => format!("<div>{inner}</div>"),
    }
}

impl<I: Decode> Document<I> {
    pub fn end(&self) -> Pos { self.line_end(self.paras.len() - 1) }

    pub fn line_end(&self, line: usize) -> Pos { Pos { line, byte: self.paras[line].text.len() } }

    /// Newest valid position at or before `at`.
    pub fn clamp(&self, at: Pos) -> Pos {
        let line = at.line.min(self.paras.len() - 1);
        let text = &self.paras[line].text;
        let byte = if at.line > line { text.len() } else { text.floor_char_boundary(at.byte.min(text.len())) };
        Pos { line, byte }
    }

    /// Text without pictures.
    pub fn text(&self) -> String { fragment_text(&self.paras).replace(OBJECT, "") }

    pub fn slice(&self, a: Pos, b: Pos) -> Fragment {
        if a.line == b.line { return vec![self.paras[a.line].cut(a.byte..b.byte)]; }
        let first = &self.paras[a.line];
        let mut out = vec![Para { end: first.end.clone(), ..first.cut(a.byte..first.text.len()) }];
        out.extend_from_slice(&self.paras[a.line + 1..b.line]);
        out.push(self.paras[b.line].cut(0..b.byte));
        out
    }

    /// Replace a..b. Returns the old content and the end of the new.
    pub fn splice(&mut self, a: Pos, b: Pos, new: Fragment) -> (Fragment, Pos) {
        let old = self.slice(a, b);
        let last = &self.paras[b.line];
        let tail = Para { end: last.end.clone(), ..last.cut(b.byte..last.text.len()) };
        let mut head = self.paras[a.line].cut(0..a.byte);
        let count = new.len();
        let mut rows = Vec::with_capacity(count);
        for (i, p) in new.into_iter().enumerate() {
            if i == 0 { head.join(p); } else { rows.push(std::mem::replace(&mut head, p)); }
        }
        let end = Pos { line: a.line + count - 1, byte: head.text.len() };
        head.join(tail);
        head.checked = false;
        rows.push(head);
        rows[0].checked = false;
        self.paras.splice(a.line..=b.line, rows);
        (old, end)
    }

    fn style_after(&self, at: Pos) -> &Style { self.paras[at.line].style_at(at.byte) }

    pub fn style_before(&self, at: Pos) -> Style {
        if at.byte > 0 { return self.paras[at.line].style_at(at.byte - 1).clone(); }
        if at.line > 0 { self.paras[at.line - 1].end.clone() } else { Style::default() }
    }

    /// Style for text put at `at`: links and quotes on both sides continue through it.
    /// A quoted newline before a line start quotes the new text too.
    pub fn inherit(&self, at: Pos, bits: u8) -> Style {
        let mut style = Style::of(bits);
        if !self.rich { return Style::default(); }
        let (before, after) = (self.style_before(at), self.style_after(at));
        if before.link == after.link { style.link = before.link.clone(); }
        if before.has(QUOTE) && (at.byte == 0 || after.has(QUOTE)) { style.bits |= QUOTE; }
        style
    }

    /// False inside a protected line.
    pub fn editable(&self, at: Pos) -> bool { !(self.style_before(at).has(SHARED) && self.style_after(at).has(SHARED)) }

    /// Styles of a..b, newlines included.
    pub fn restyle(&mut self, a: Pos, b: Pos, change: &dyn Fn(&mut Style)) {
        for (line, p) in (a.line..).zip(&mut self.paras[a.line..=b.line]) {
            let from = if line == a.line { a.byte } else { 0 };
            let to = if line == b.line { b.byte } else { p.text.len() };
            p.restyle(from..to, change);
            if line < b.line { change(&mut p.end); }
        }
    }

    /// First place where the text occurs, over line ends too.
    pub fn find(&self, needle: &str) -> Option<(Pos, Pos)> {
        let all = fragment_text(&self.paras);
        let at = all.find(needle)?;
        let pos = |offset: usize| {
            let before = &all[..offset];
            Pos { line: before.matches('\n').count(), byte: offset - before.rfind('\n').map_or(0, |i| i + 1) }
        };
        Some((pos(at), pos(at + needle.len())))
    }

    pub fn line_is_quote(&self, line: usize) -> bool {
        let p = &self.paras[line];
        match p.spans.first() {
            Some((_, s)) => s.has(QUOTE) && !s.has(SHARED),
            None => (line + 1 < self.paras.len() && p.end.has(QUOTE)) || (line > 0 && self.paras[line - 1].end.has(QUOTE)),
        }
    }

    pub fn loses_formatting(&self, intact: Option<Range<usize>>) -> bool {
        self.paras.iter().enumerate().any(|(i, p)| !intact.as_ref().is_some_and(|r| r.contains(&i))
            && p.spans.iter().any(|(_, s)| !s.has(SHARED) && (s.has(TYPED) || s.link.is_some() || s.picture.is_some())))
    }

    pub fn load_plain(&mut self, text: &str) {
        self.paras = vec![Para::default()];
        for (i, line) in text.split('\n').enumerate() {
            let at = self.end();
            if i > 0 { self.put(at, "\n", Style::default()); }
            let at = self.end();
            match line.strip_prefix('>').filter(|_| self.rich) {
                Some(rest) => self.put(at, rest.strip_prefix(' ').unwrap_or(rest), Style::of(QUOTE)),
                None => self.put(at, line, Style::default()),
            };
        }
    }

    /// Insert with the quote rule of `inherit`.
    fn put(&mut self, at: Pos, text: &str, mut style: Style) -> Pos {
        if text.is_empty() { return at; }
        style.bits |= self.inherit(at, 0).bits;
        self.splice(at, at, fragment(text, &style)).1
    }

    /// Insert the HTML this editor writes, with pictures found by Content-ID. `clean` is HTML from the
    /// Clean view: its nested wrappers must not add empty lines each time a conversation is quoted.
    pub fn insert_html(&mut self, mut at: Pos, html: &str, images: &[Carried], clean: bool) -> Pos {
        let html = thurn_render::browser::for_editor(html);
        let mut rest = html.as_str();
        let mut tags: Vec<String> = vec![];
        let mut list: Vec<(bool, usize)> = vec![];
        let mut first_line = true;
        let mut pre = false;
        let mut pictures: HashMap<String, Option<usize>> = HashMap::new();
        let unesc = |s: &str| s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&nbsp;", " ").replace("&amp;", "&");
        let style = |tags: &[String]| {
            let mut s = Style::default();
            for t in tags {
                s.bits |= match t.as_str() {
                    "b" => BOLD, "i" => ITALIC, "u" => UNDERLINE, "s" => STRIKE, "big" => BIG, "small" => SMALL, "quote" => QUOTE,
                    _ => { if let Some(url) = t.strip_prefix("link:") { s.link = Some(url.into()); } 0 }
                };
            }
            s
        };
        fn newline<I: Decode>(doc: &mut Document<I>, at: &mut Pos, first: &mut bool, clean: bool, tags: &[String]) {
            if !*first && (!clean || at.byte > 0) {
                let quote = tags.iter().any(|t| t == "quote");
                *at = doc.put(*at, "\n", Style::of(if quote { QUOTE } else { 0 }));
            }
            *first = false;
        }
        while !rest.is_empty() {
            if !rest.starts_with('<') {
                let n = rest.find('<').unwrap_or(rest.len());
                let mut text = unesc(&rest[..n]);
                rest = &rest[n..];
                if clean && !pre {
                    // HTML whitespace rules, else source indentation gets quoted.
                    let mut space = at.byte == 0 || self.paras[at.line].text[..at.byte].ends_with(' ');
                    text = text.replace(['\n', '\r', '\t', '\x0c'], " ");
                    text.retain(|c| {
                        let double = space && c == ' ';
                        space = c == ' ';
                        !double
                    });
                    if text.is_empty() { continue; }
                } else if !pre && text.trim().is_empty() && text.contains('\n') {
                    continue;  // Indentation between tags.
                }
                at = self.put(at, &text, style(&tags));
                first_line = false;
                continue;
            }
            let Some(end) = rest.find('>') else { break };
            let tag = &rest[1..end];
            rest = &rest[end + 1..];
            let closing = tag.starts_with('/');
            let name = tag.trim_start_matches('/').split([' ', '/']).next().unwrap_or("").to_ascii_lowercase();
            let mut pop = |n: &str| {
                if let Some(i) = tags.iter().rposition(|t| t == n || (n == "a" && t.starts_with("link:"))) { tags.remove(i); }
            };
            match (name.as_str(), closing) {
                ("b" | "strong", false) => tags.push("b".into()),
                ("i" | "em", false) => tags.push("i".into()),
                ("u", false) => tags.push("u".into()),
                ("s" | "strike", false) => tags.push("s".into()),
                ("b" | "strong", true) => pop("b"),
                ("i" | "em", true) => pop("i"),
                ("u", true) => pop("u"),
                ("s" | "strike", true) => pop("s"),
                ("span", false) => tags.push(if tag.contains("1.4em") { "big" } else if tag.contains(".85em") { "small" } else { "span" }.into()),
                ("span", true) => if let Some(i) = tags.iter().rposition(|t| t == "big" || t == "small" || t == "span") { tags.remove(i); },
                ("a", false) => {
                    let href = tag.split("href=\"").nth(1).and_then(|h| h.split('"').next()).unwrap_or("");
                    if !href.is_empty() { tags.push(format!("link:{}", unesc(href))); }
                }
                ("a", true) => pop("a"),
                ("blockquote", false) => {
                    if clean { newline(self, &mut at, &mut first_line, clean, &tags); }
                    tags.push("quote".into());
                }
                ("blockquote", true) => pop("quote"),
                ("pre", _) if clean => {
                    newline(self, &mut at, &mut first_line, clean, &tags);
                    pre = !closing;
                }
                ("ul", false) => list.push((false, 0)),
                ("ol", false) => list.push((true, 0)),
                ("ul" | "ol", true) => { list.pop(); }
                ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", false) => {
                    newline(self, &mut at, &mut first_line, clean, &tags);
                    tags.extend(["b".into(), "big".into()]);
                }
                ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => { pop("big"); pop("b"); }
                ("div" | "p" | "tr", false) => newline(self, &mut at, &mut first_line, clean, &tags),
                ("th" | "td", false) => {
                    if at.byte > 0 { at = self.put(at, "    ", Style::default()); }
                    if name == "th" { tags.push("b".into()); }
                }
                ("th", true) => pop("b"),
                ("img", _) => {
                    let Some(cid) = tag.split("src=\"cid:").nth(1).and_then(|c| c.split('"').next()) else { continue };
                    let cid = unesc(cid);
                    // One decode and one copy for a picture used twice.
                    let known = pictures.get(&cid).copied().unwrap_or_else(|| {
                        let p = images.iter().find(|p| p.name == cid)?;
                        self.pictures.push(Embedded::<I>::decode(&p.content_type, p.data.clone())?);
                        Some(self.pictures.len() - 1)
                    });
                    pictures.insert(cid, known);
                    if let Some(i) = known {
                        at = self.put_picture(at, i);
                        first_line = false;
                    }
                }
                ("br", _) if clean && at.byte == 0 && !first_line => at = self.put(at, "\n", Style::default()),
                ("br", _) if !rest.starts_with("</div>") => newline(self, &mut at, &mut first_line, clean, &tags),
                ("li", false) => {
                    newline(self, &mut at, &mut first_line, clean, &tags);
                    if let Some(l) = list.last_mut() {
                        let value = tag.split_once(" value=\"").and_then(|(_, s)| s.split_once('"')).and_then(|(n, _)| n.parse().ok());
                        l.1 = value.unwrap_or_else(|| l.1.saturating_add(1));
                        let marker = if l.0 { format!("{}. ", l.1) } else { "• ".into() };
                        at = self.put(at, &marker, Style::default());
                    }
                }
                _ => {}
            }
        }
        at
    }

    fn put_picture(&mut self, at: Pos, picture: usize) -> Pos {
        let f = self.picture_fragment(at, picture);
        self.splice(at, at, f).1
    }

    pub fn picture_fragment(&self, at: Pos, picture: usize) -> Fragment {
        let style = Style { picture: Some(picture), ..self.inherit(at, 0) };
        fragment(OBJECT.encode_utf8(&mut [0; 4]), &style)
    }

    /// Quotes get a > prefix, links their destination after the label.
    pub fn to_plain(&self) -> String {
        if !self.rich { return self.text(); }
        let lines = self.paras.iter().enumerate().map(|(i, p)| {
            let mut line = String::from(if self.line_is_quote(i) { "> " } else { "" });
            for (r, style) in p.runs() {
                if style.picture.is_some() { line.push_str("[image]"); continue; }
                let text = &p.text[r];
                line.push_str(text);
                if let Some(url) = &style.link && **url != *text { line.push_str(&format!(" <{url}>")); }
            }
            line
        });
        lines.collect::<Vec<_>>().join("\n")
    }

    /// One div per line keeps paragraph breaks in HTML mail.
    pub fn to_html(&self, lines: Range<usize>) -> String {
        let mut body = String::new();
        let mut open: Option<&'static str> = None;
        for l in lines {
            let p = &self.paras[l];
            let quote = self.line_is_quote(l);
            let list = list_marker(&p.text);
            let block = if quote { Some("blockquote") } else { list.map(|(k, _)| k) };
            if open != block {
                if let Some(t) = open { body.push_str(&format!("</{t}>")); }
                match block {
                    Some("blockquote") => body.push_str("<blockquote style=\"margin:0 0 0 .8ex;border-left:2px solid #ccc;padding-left:1ex;color:#555\">"),
                    Some(b) => body.push_str(&format!("<{b}>")),
                    None => {}
                }
                open = block;
            }
            // List elements bring their own marker.
            let skip = list.filter(|_| !quote).map_or(0, |(_, n)| n);
            let mut inner = String::new();
            for (r, style) in p.runs() {
                let text = &p.text[r.start.max(skip).min(r.end)..r.end];
                if text.is_empty() { continue; }
                if let Some(n) = style.picture {
                    inner.push_str(&format!("<img src=\"cid:thurn-img-{n}@local\" alt=\"\" style=\"max-width:100%\">"));
                    continue;
                }
                let mut s = esc(text);
                for (bit, tag) in [(BOLD, "b"), (ITALIC, "i"), (UNDERLINE, "u"), (STRIKE, "s")] {
                    if style.has(bit) { s = format!("<{tag}>{s}</{tag}>"); }
                }
                if style.has(BIG) { s = format!("<span style=\"font-size:1.4em\">{s}</span>"); }
                if style.has(SMALL) { s = format!("<span style=\"font-size:.85em\">{s}</span>"); }
                if let Some(url) = &style.link { s = format!("<a href=\"{}\">{s}</a>", esc(url)); }
                inner.push_str(&s);
            }
            body.push_str(&html_line(block, &p.text, &inner));
        }
        if let Some(t) = open { body.push_str(&format!("</{t}>")); }
        format!("<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body style=\"font-family:sans-serif;font-size:14px\">{body}</body></html>")
    }

    /// Only pictures still in the text.
    pub fn inline_parts(&self) -> Vec<Carried> {
        let mut out: Vec<Carried> = vec![];
        for i in self.paras.iter().flat_map(|p| &p.spans).filter_map(|(_, s)| s.picture) {
            let name = format!("thurn-img-{i}@local");
            if !out.iter().any(|c| c.name == name) {
                let p = &self.pictures[i];
                out.push(Carried { name, content_type: p.mime.clone(), data: p.bytes.clone() });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestImage;
    impl Decode for TestImage {
        fn decode(_: &[u8]) -> Option<Self> { None }
    }
    type Doc = Document<TestImage>;

    fn rich(html: &str) -> Doc {
        let mut d = Doc { rich: true, ..Doc::default() };
        d.insert_html(Pos::default(), html, &[], false);
        d
    }

    fn body(d: &Doc) -> String {
        let html = d.to_html(0..d.paras.len());
        html.split_once("14px\">").unwrap().1.strip_suffix("</body></html>").unwrap().to_owned()
    }

    #[test]
    fn html_round_trips() {
        let quote = "<blockquote style=\"margin:0 0 0 .8ex;border-left:2px solid #ccc;padding-left:1ex;color:#555\">";
        for html in [
            "<div>One</div><div><br></div><div><b>Two</b> &amp; <u><i>three</i></u></div>".to_owned(),
            "<ul><li>a</li><li><s>b</s></li></ul><ol><li value=\"3\">December</li></ol>".into(),
            format!("<div>Hi</div>{quote}<div>old <a href=\"https://example.org/?a=1&amp;b=2\">link</a></div><div>more</div></blockquote><div>end</div>"),
            "<div><span style=\"font-size:1.4em\"><b>Big</b></span> <span style=\"font-size:.85em\">small</span></div>".into(),
        ] {
            assert_eq!(body(&rich(&html)), html);
        }
        let d = rich("<div>see <a href=\"https://a.example\">here</a> <a href=\"https://b.example\">https://b.example</a></div>");
        assert_eq!(d.to_plain(), "see here <https://a.example> https://b.example");
        assert_eq!(rich("<ol><li>x<li>y</ol><table><tr><th>D</th><td>T</td></tr></table>").to_plain(), "1. x\n2. y\nD    T");
    }

    #[test]
    fn clean_quotes_do_not_grow() {
        let mut d = Doc { rich: true, ..Doc::default() };
        d.insert_html(Pos::default(), "<div><div>First\r\n  line</div></div>\n<div><div>next<br></div></div><pre>a\n  b</pre>", &[], true);
        assert_eq!(d.text(), "First line \nnext\na\n  b\n");
    }

    #[test]
    fn plain_quotes_become_paragraph_styles() {
        let mut d = Doc { rich: true, ..Doc::default() };
        d.load_plain("Hi\n> a\n> b\nend");
        assert_eq!((d.text().as_str(), d.to_plain().as_str()), ("Hi\na\nb\nend", "Hi\n> a\n> b\nend"));
        // A quote continues inside itself, not after its end.
        assert!(d.inherit(Pos { line: 1, byte: 0 }, 0).bits == 0 && d.inherit(Pos { line: 2, byte: 1 }, 0).bits == 0);
        d.rich = false;
        d.load_plain("> a");
        assert_eq!(d.to_plain(), "> a");
    }

    #[test]
    fn splices_restore_styles_and_marks() {
        let mut d = rich("<div>ab<b>cd</b></div><div>ef</div>");
        d.paras[1].bad.push(0..2);
        let (a, b) = (Pos { line: 0, byte: 1 }, Pos { line: 1, byte: 0 });
        let before = body(&d);
        let (old, end) = d.splice(a, b, fragment("X\nY", &Style::default()));
        assert_eq!((d.text().as_str(), end), ("aX\nYef", Pos { line: 1, byte: 1 }));
        assert_eq!(d.paras[1].bad, vec![1..3]);
        d.splice(a, end, old);
        assert_eq!(body(&d), before);
        assert_eq!(d.find("d\ne"), Some((Pos { line: 0, byte: 3 }, Pos { line: 1, byte: 1 })));
    }
}
