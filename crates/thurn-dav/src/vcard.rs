//! Read and write vCard 3 and 4 (RFC 2426 and RFC 6350). Preserve unedited properties
//! when saving a card.

/// Parsed content line with its value still escaped.
#[derive(Debug, Clone, PartialEq)]
pub struct Prop {
    pub group: String,
    pub name: String,
    pub params: Vec<(String, String)>,
    pub value: String,
}

impl Prop {
    pub fn set_display_name(&mut self, name: &str) {
        self.params.retain(|(key, _)| !key.eq_ignore_ascii_case("CN"));
        self.params.push(("CN".into(), format!("\"{}\"", name.replace(['"', '\r', '\n'], ""))));
    }

    pub fn param(&self, key: &str) -> Option<&str> {
        self.params.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.trim_matches('"'))
    }

    pub(crate) fn write(&self, out: &mut String) {
        let mut line = String::new();
        if !self.group.is_empty() {
            line.push_str(&self.group);
            line.push('.');
        }
        line.push_str(&self.name);
        for (k, v) in &self.params {
            line.push(';');
            line.push_str(k);
            line.push('=');
            line.push_str(v);
        }
        line.push(':');
        line.push_str(&self.value);
        fold(&line, out);
    }

    pub fn new(name: &str, value: &str) -> Prop {
        Prop { group: String::new(), name: name.to_ascii_uppercase(), params: vec![], value: value.to_string() }
    }
    /// Normalized TYPE values for case-insensitive matching.
    pub fn types(&self) -> Vec<String> {
        self.params
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("TYPE"))
            .flat_map(|(_, v)| v.split(',').map(|t| t.trim_matches('"').to_ascii_lowercase()).collect::<Vec<_>>())
            .collect()
    }
    pub fn text(&self) -> String {
        unescape(&self.value)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Card {
    pub props: Vec<Prop>,
}

/// A single .vcf file can contain multiple cards.
pub fn parse_all(s: &str) -> Vec<Card> {
    let mut out = vec![];
    let mut cur: Option<Card> = None;
    for line in unfold(s) {
        let Some(p) = parse_line(&line) else { continue };
        match (p.name.as_str(), p.value.to_ascii_uppercase().as_str()) {
            ("BEGIN", "VCARD") => cur = Some(Card::default()),
            ("END", "VCARD") => out.extend(cur.take()),
            _ => {
                if let Some(c) = cur.as_mut() {
                    c.props.push(p);
                }
            }
        }
    }
    out
}

pub fn parse(s: &str) -> Option<Card> {
    parse_all(s).into_iter().next()
}

pub(crate) fn unfold(s: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for raw in s.split('\n') {
        let l = raw.strip_suffix('\r').unwrap_or(raw);
        if (l.starts_with(' ') || l.starts_with('\t')) && !out.is_empty() {
            out.last_mut().unwrap().push_str(&l[1..]);
        } else if !l.is_empty() {
            out.push(l.to_string());
        }
    }
    out
}

pub(crate) fn parse_line(l: &str) -> Option<Prop> {
    // A colon inside a quoted parameter belongs to that parameter.
    let mut quoted = false;
    let mut colon = None;
    for (i, c) in l.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let (head, value) = (&l[..colon], &l[colon + 1..]);
    let mut parts = split_unquoted(head, ';').into_iter();
    let full = parts.next()?;
    let (group, name) = match full.rsplit_once('.') {
        Some((g, n)) => (g.to_string(), n.to_ascii_uppercase()),
        None => (String::new(), full.to_ascii_uppercase()),
    };
    let params = parts
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (k.to_ascii_uppercase(), v.to_string()),
            // vCard 2.1 permits TEL;CELL without TYPE=.
            None => ("TYPE".to_string(), p.to_string()),
        })
        .collect();
    Some(Prop { group, name, params, value: value.to_string() })
}

fn split_unquoted(s: &str, sep: char) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut quoted = false;
    for c in s.chars() {
        if c == '"' {
            quoted = !quoted;
        }
        if c == sep && !quoted {
            out.push(String::new());
        } else {
            out.last_mut().unwrap().push(c);
        }
    }
    out
}

pub fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace("\r\n", "\n").replace(['\r', '\n'], "\\n").replace(',', "\\,").replace(';', r"\;")
}

pub fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Split N or ADR fields while preserving escaped semicolons.
pub fn components(value: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut esc = false;
    for c in value.chars() {
        if esc {
            out.last_mut().unwrap().push('\\');
            out.last_mut().unwrap().push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == ';' {
            out.push(String::new());
        } else {
            out.last_mut().unwrap().push(c);
        }
    }
    out.into_iter().map(|p| unescape(&p)).collect()
}

impl Card {
    /// Assign a fresh UID so the new card can be synced independently.
    pub fn new(uid: &str, name: &str) -> Card {
        let mut c = Card::default();
        c.props.push(Prop::new("VERSION", "3.0"));
        c.props.push(Prop::new("UID", uid));
        c.set_text("FN", name);
        c.set_name(name);
        c
    }

    pub fn get(&self, name: &str) -> Option<&Prop> {
        self.props.iter().find(|p| p.name.eq_ignore_ascii_case(name))
    }
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Prop> + 'a {
        self.props.iter().filter(move |p| p.name.eq_ignore_ascii_case(name))
    }
    pub fn text(&self, name: &str) -> String {
        self.get(name).map(Prop::text).unwrap_or_default()
    }
    /// Update the first matching property. Empty values remove it.
    pub fn set_text(&mut self, name: &str, value: &str) {
        let at = self.props.iter().position(|p| p.name.eq_ignore_ascii_case(name));
        match (at, value.is_empty()) {
            (Some(i), true) => {
                self.props.remove(i);
            }
            (Some(i), false) => self.props[i].value = escape(value),
            (None, false) => self.props.push(Prop::new(name, &escape(value))),
            (None, true) => {}
        }
    }
    /// Replace matching values and retain parameters for entries whose values survive the edit.
    pub fn set_list(&mut self, name: &str, entries: &[(Vec<String>, String)]) {
        let old: Vec<Prop> = self.all(name).cloned().collect();
        let first = self.props.iter().position(|p| p.name.eq_ignore_ascii_case(name)).unwrap_or(self.props.len());
        self.props.retain(|p| !p.name.eq_ignore_ascii_case(name));
        let new: Vec<Prop> = entries
            .iter()
            .filter(|(_, v)| !v.trim().is_empty())
            .map(|(types, v)| {
                let value = escape_list_value(name, v.trim());
                let mut p = old.iter().find(|o| o.value == value).cloned().unwrap_or_else(|| Prop::new(name, &value));
                p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("TYPE"));
                if !types.is_empty() {
                    p.params.push(("TYPE".into(), types.join(",")));
                }
                p
            })
            .collect();
        let at = first.min(self.props.len());
        self.props.splice(at..at, new);
    }

    pub fn uid(&self) -> String {
        self.text("UID")
    }
    /// Prefer FN for display, falling back to N, ORG, then email.
    pub fn name(&self) -> String {
        let fn_ = self.text("FN");
        if !fn_.trim().is_empty() {
            return fn_.trim().to_string();
        }
        if let Some(n) = self.get("N") {
            let c = components(&n.value);
            let s = [c.get(3), c.get(1), c.get(2), c.first(), c.get(4)]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if !s.is_empty() {
                return s;
            }
        }
        let org = self.org();
        if !org.is_empty() {
            return org;
        }
        self.emails().first().map(|e| e.1.clone()).unwrap_or_default()
    }
    /// Interpret the display name in given-name-first order.
    pub fn set_name(&mut self, name: &str) {
        let words: Vec<&str> = name.split_whitespace().collect();
        let (given, family) = match words.len() {
            0 => (String::new(), String::new()),
            1 => (words[0].to_string(), String::new()),
            n => (words[..n - 1].join(" "), words[n - 1].to_string()),
        };
        let v = format!("{};{};;;", escape(&family), escape(&given));
        match self.props.iter_mut().find(|p| p.name == "N") {
            Some(p) => p.value = v,
            None => self.props.push(Prop::new("N", &v)),
        }
    }
    pub fn org(&self) -> String {
        self.get("ORG").map(|p| components(&p.value).into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ")).unwrap_or_default()
    }
    /// Each address is paired with its TYPE labels.
    pub fn emails(&self) -> Vec<(Vec<String>, String)> {
        self.all("EMAIL").map(|p| (p.types(), p.text().trim().to_string())).filter(|e| !e.1.is_empty()).collect()
    }
    /// The caller folds the query once for the whole collection.
    pub fn matches(&self, query: &str) -> bool {
        query.is_empty() || self.name().to_lowercase().contains(query) || self.org().to_lowercase().contains(query)
            || self.emails().iter().any(|(_, e)| e.to_lowercase().contains(query))
            || self.phones().iter().any(|(_, p)| p.contains(query))
    }

    pub fn phones(&self) -> Vec<(Vec<String>, String)> {
        self.all("TEL").map(|p| (p.types(), p.text().trim().trim_start_matches("tel:").to_string())).filter(|e| !e.1.is_empty()).collect()
    }
    /// Return address labels and multiline postal text.
    pub fn addresses(&self) -> Vec<(Vec<String>, String)> {
        self.all("ADR")
            .map(|p| {
                let c = components(&p.value);
                // ADR field order is PO box, extension, street, locality, region, postcode, country.
                let g = |i: usize| c.get(i).cloned().unwrap_or_default();
                let city = [g(3), g(4), g(5)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
                let lines = [g(0), g(1), g(2), city, g(6)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
                (p.types(), lines)
            })
            .filter(|a| !a.1.is_empty())
            .collect()
    }

    /// Recognize both vCard 4 group cards and Apple’s address-book extension.
    pub fn is_group(&self) -> bool {
        ["KIND", "X-ADDRESSBOOKSERVER-KIND"].iter().any(|k| self.text(k).eq_ignore_ascii_case("group"))
    }
    pub fn members(&self) -> Vec<String> {
        self.props
            .iter()
            .filter(|p| p.name == "MEMBER" || p.name == "X-ADDRESSBOOKSERVER-MEMBER")
            .map(|p| p.text().trim().trim_start_matches("urn:uuid:").to_string())
            .collect()
    }
    pub fn set_members(&mut self, uids: &[String]) {
        let apple = self.get("X-ADDRESSBOOKSERVER-KIND").is_some() || !self.get("VERSION").is_some_and(|v| v.value.starts_with('4'));
        let name = if apple { "X-ADDRESSBOOKSERVER-MEMBER" } else { "MEMBER" };
        self.props.retain(|p| p.name != "MEMBER" && p.name != "X-ADDRESSBOOKSERVER-MEMBER");
        for u in uids {
            self.props.push(Prop::new(name, &format!("urn:uuid:{u}")));
        }
    }
    pub fn new_group(uid: &str, name: &str) -> Card {
        let mut c = Card::default();
        c.props.push(Prop::new("VERSION", "3.0"));
        c.props.push(Prop::new("UID", uid));
        c.props.push(Prop::new("X-ADDRESSBOOKSERVER-KIND", "group"));
        c.set_text("FN", name);
        c.props.push(Prop::new("N", &format!("{};;;;", escape(name))));
        c
    }

    fn render(&self) -> String {
        let mut out = String::from("BEGIN:VCARD\r\n");
        // Readers expect VERSION immediately after BEGIN:VCARD.
        let mut props: Vec<&Prop> = self.props.iter().filter(|p| p.name == "VERSION").collect();
        if props.is_empty() {
            out.push_str("VERSION:3.0\r\n");
        }
        props.extend(self.props.iter().filter(|p| p.name != "VERSION"));
        for p in props {
            p.write(&mut out);
        }
        out.push_str("END:VCARD\r\n");
        out
    }
}

fn escape_list_value(name: &str, v: &str) -> String {
    if name.eq_ignore_ascii_case("ADR") {
        // Preserve editor line breaks within the street field.
        let lines: Vec<&str> = v.lines().collect();
        let street = lines.first().copied().unwrap_or("");
        let rest = lines[1..].join(", ");
        format!(";;{};{};;;", escape(street), escape(&rest))
    } else {
        escape(v)
    }
}

/// The 75-byte folding limit applies to UTF-8 bytes. Keep characters intact.
fn fold(line: &str, out: &mut String) {
    let mut n = 0;
    for c in line.chars() {
        if n + c.len_utf8() > 75 {
            out.push_str("\r\n ");
            n = 1;
        }
        out.push(c);
        n += c.len_utf8();
    }
    out.push_str("\r\n");
}

/// Serialize with vCard line folding and CRLF terminators.
impl std::fmt::Display for Card {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:abc\r\nFN:Ann Lee\r\nN:Lee;Ann;;;\r\nitem1.EMAIL;TYPE=INTERNET,WORK:ann@work.example\r\nEMAIL;TYPE=HOME:ann@home.example\r\nTEL;TYPE=CELL:+1 555 0100\r\nORG:Acme\\, Inc.;Sales\r\nNOTE:line one\\nline two that is long enough to need folding when it is writ\r\n ten back out\r\nX-CUSTOM;X-P=\"a:b\":kept\r\nEND:VCARD\r\n";

    #[test]
    fn escape_normalizes_line_breaks() {
        let text = "a\r\nb\rc\nd";
        assert_eq!(escape(text), r"a\nb\nc\nd");
        let mut card = Card::new("uid", "Example");
        card.set_text("NOTE", text);
        let mut event = crate::ical::Component::new("VEVENT");
        event.set_text("DESCRIPTION", text);
        for output in [card.to_string(), event.to_string()] {
            assert!(!output.replace("\r\n", "").contains('\r'));
        }
        assert_eq!(parse(&card.to_string()).unwrap().text("NOTE"), "a\nb\nc\nd");
        assert_eq!(crate::ical::parse(&event.to_string()).unwrap().text("DESCRIPTION"), "a\nb\nc\nd");
    }

    #[test]
    fn parse_and_round_trip() {
        let c = parse(CARD).unwrap();
        assert_eq!(c.name(), "Ann Lee");
        assert_eq!(c.emails()[0], (vec!["internet".to_string(), "work".to_string()], "ann@work.example".to_string()));
        assert_eq!(c.org(), "Acme, Inc., Sales");
        assert!(c.text("NOTE").contains("written back"));
        assert_eq!(c.get("X-CUSTOM").unwrap().params[0], ("X-P".to_string(), "\"a:b\"".to_string()));
        let again = parse(&c.to_string()).unwrap();
        assert_eq!(again, c);
        assert!(c.to_string().lines().all(|l| l.len() <= 76));
    }

    #[test]
    fn edits() {
        let mut c = parse(CARD).unwrap();
        c.set_list("EMAIL", &[(vec!["home".into()], "ann@home.example".into()), (vec![], "new@x.example".into())]);
        let e = c.emails();
        assert_eq!(e.len(), 2);
        assert_eq!(e[1].1, "new@x.example");
        // Editing one value must preserve sibling order and parameters.
        assert!(c.to_string().contains("EMAIL;TYPE=home:ann@home.example"));
        c.set_text("NOTE", "");
        assert!(c.get("NOTE").is_none());
        c.set_text("FN", "Ann B. Lee");
        c.set_name("Ann B. Lee");
        assert_eq!(c.get("N").unwrap().value, "Lee;Ann B.;;;");
    }

    #[test]
    fn groups() {
        let mut g = Card::new_group("g1", "Team");
        assert!(g.is_group());
        g.set_members(&["abc".into(), "def".into()]);
        let g = parse(&g.to_string()).unwrap();
        assert_eq!(g.members(), vec!["abc", "def"]);
        let v4 = parse("BEGIN:VCARD\nVERSION:4.0\nKIND:group\nFN:X\nMEMBER:urn:uuid:z\nEND:VCARD\n").unwrap();
        assert!(v4.is_group());
        assert_eq!(v4.members(), vec!["z"]);
    }
}

#[test]
fn contact_filter_includes_phones_and_secondary_addresses() {
    let mut c = Card::new("id", "Änne");
    c.set_list("EMAIL", &[(vec![], "first@example.org".into()), (vec![], "Other@example.org".into())]);
    c.set_list("TEL", &[(vec![], "+1 (222) 555-0100".into())]);
    for q in ["", "änn", "other@", "(222)", "555-01"] { assert!(c.matches(q), "{q}"); }
    assert!(!c.matches("unknown"));
    let mut org = Card::new("org", "");
    org.set_text("ORG", "Example Company");
    assert!(org.matches("company"));
}

#[test]
fn quoted_params_are_unquoted() {
    let card = parse("BEGIN:VCARD\r\nBDAY;X-APPLE-OMIT-YEAR=\"1604\":1604-03-15\r\nEND:VCARD\r\n").unwrap();
    assert_eq!(card.birthday(), "--03-15");
}
