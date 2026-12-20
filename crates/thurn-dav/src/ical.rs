//! Represent iCalendar data (RFC 5545) as nested components with ordered content lines.
//! This tree owns stored data and preserves unedited properties. Conversion
//! adapters handle JMAP JSON, time zones and recurrence expansion separately.
mod rrule;
pub use rrule::RRule;

use crate::vcard::{Prop, escape, parse_line, unescape, unfold};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Component {
    pub name: String,
    pub props: Vec<Prop>,
    pub children: Vec<Component>,
}

/// Deepest nesting accepted. RFC 5545 data needs three levels (VCALENDAR, VEVENT, VALARM);
/// the margin covers extensions. Deeper input is refused because the tree is dropped,
/// cloned, compared and written recursively.
pub const MAX_DEPTH: usize = 8;

/// The first top-level component (normally VCALENDAR).
pub fn parse(s: &str) -> Option<Component> {
    parse_root(s, false)
}

/// Unlike display parsing, a rewrite must not silently discard a content
/// line, a mismatched closing component, or a second calendar.
pub fn parse_for_edit(s: &str) -> Option<Component> {
    parse_root(s, true)
}

fn parse_root(s: &str, strict: bool) -> Option<Component> {
    let mut stack: Vec<Component> = vec![];
    let mut lines = unfold(s).into_iter();
    while let Some(line) = lines.next() {
        let Some(p) = parse_line(&line) else {
            if strict { return None }
            continue;
        };
        if strict && (line.contains('\r') || (matches!(p.name.as_str(), "BEGIN" | "END")
            && (!p.group.is_empty() || !p.params.is_empty() || p.value.trim().is_empty()))) {
            return None;
        }
        match p.name.as_str() {
            "BEGIN" if stack.len() >= MAX_DEPTH => return None,
            "BEGIN" => stack.push(Component { name: p.value.trim().to_ascii_uppercase(), ..Default::default() }),
            "END" => {
                let done = stack.pop()?;
                if strict && !done.name.eq_ignore_ascii_case(p.value.trim()) { return None }
                match stack.last_mut() {
                    Some(parent) => parent.children.push(done),
                    None if strict && (done.name != "VCALENDAR" || lines.next().is_some()) => return None,
                    None => return Some(done),
                }
            }
            _ => {
                if let Some(c) = stack.last_mut() {
                    c.props.push(p);
                } else if strict {
                    return None;
                }
            }
        }
    }
    None
}

impl Component {
    pub fn calendar() -> Self {
        Self::calendar_with_product("-//thurn//calendar//EN")
    }

    pub fn calendar_with_product(product: &str) -> Self {
        let mut root = Self::new("VCALENDAR");
        root.set_raw("VERSION", &[], "2.0");
        root.set_raw("PRODID", &[], product);
        root
    }

    pub fn master(&self, uid: Option<&str>) -> Option<&Self> {
        self.children.iter().find(|e| e.is_master(uid))
    }

    fn is_master(&self, uid: Option<&str>) -> bool {
        self.name == "VEVENT" && self.get("RECURRENCE-ID").is_none() && uid.is_none_or(|u| self.text("UID") == u)
    }

    pub fn master_mut(&mut self, uid: Option<&str>) -> Option<&mut Self> {
        self.children.iter_mut().find(|e| e.is_master(uid))
    }

    pub fn master_or_first(&self) -> Option<&Self> {
        self.master(None).or_else(|| self.children_named("VEVENT").next())
    }

    pub fn new(name: &str) -> Component {
        Component { name: name.to_ascii_uppercase(), ..Default::default() }
    }

    pub fn get(&self, name: &str) -> Option<&Prop> {
        self.props.iter().find(|p| p.name.eq_ignore_ascii_case(name))
    }
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Prop> + 'a {
        self.props.iter().filter(move |p| p.name.eq_ignore_ascii_case(name))
    }
    pub fn text(&self, name: &str) -> String {
        self.get(name).map(|p| unescape(&p.value)).unwrap_or_default()
    }
    /// Escape the new text value. An empty value removes the first matching property.
    pub fn set_text(&mut self, name: &str, value: &str) {
        self.set_raw(name, &[], &escape(value));
        if value.is_empty() {
            self.remove(name);
        }
    }
    /// Collapse matching properties into one using the supplied parameters and escaped value. An
    /// empty value deletes all matches.
    pub fn set_raw(&mut self, name: &str, params: &[(&str, &str)], value: &str) {
        let at = self.props.iter().position(|p| p.name.eq_ignore_ascii_case(name)).unwrap_or(self.props.len());
        self.remove(name);
        if value.is_empty() {
            return;
        }
        let mut p = Prop::new(name, value);
        p.params = params.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        self.props.insert(at.min(self.props.len()), p);
    }
    pub fn remove(&mut self, name: &str) {
        self.props.retain(|p| !p.name.eq_ignore_ascii_case(name));
    }
    pub fn param<'a>(p: &'a Prop, key: &str) -> Option<&'a str> {
        p.param(key)
    }

    /// Children of a kind (VEVENT, VTIMEZONE…).
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Component> + 'a {
        self.children.iter().filter(move |c| c.name.eq_ignore_ascii_case(name))
    }

    fn write(&self, out: &mut String) {
        out.push_str(&format!("BEGIN:{}\r\n", self.name));
        for p in &self.props {
            p.write(out);
        }
        for c in &self.children {
            c.write(out);
        }
        out.push_str(&format!("END:{}\r\n", self.name));
    }
}

/// The iCalendar text (CRLF lines, folded).
impl std::fmt::Display for Component {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = String::new();
        self.write(&mut out);
        f.write_str(&out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//y//EN\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Berlin\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:e1\r\nDTSTART;TZID=Europe/Berlin:20261203T090000\r\nDTEND;TZID=Europe/Berlin:20261203T100000\r\nSUMMARY:Stand-up\\, daily\r\nRRULE:FREQ=DAILY;COUNT=5\r\nDESCRIPTION:a long description that needs folding because it is longer than seventy-f\r\n ive octets\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT10M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn nesting_is_limited() {
        let nested = |n: usize| format!("{}{}", "BEGIN:X\r\n".repeat(n), "END:X\r\n".repeat(n));
        assert!(parse(&nested(MAX_DEPTH)).is_some());
        assert!(parse(&nested(MAX_DEPTH + 1)).is_none());
        // Deep enough to overflow the stack if the tree were built and dropped.
        assert!(parse(&nested(200_000)).is_none());
    }

    #[test]
    fn tree_round_trip() {
        let c = parse(ICS).unwrap();
        assert_eq!(c.name, "VCALENDAR");
        let ev = c.children_named("VEVENT").next().unwrap();
        assert_eq!(ev.text("SUMMARY"), "Stand-up, daily");
        assert_eq!(Component::param(ev.get("DTSTART").unwrap(), "TZID"), Some("Europe/Berlin"));
        assert!(ev.text("DESCRIPTION").contains("seventy-five"));
        assert_eq!(ev.children[0].name, "VALARM");
        assert_eq!(parse(&c.to_string()).unwrap(), c);
    }

    #[test]
    fn edits() {
        let mut c = parse(ICS).unwrap();
        let ev = c.children.iter_mut().find(|x| x.name == "VEVENT").unwrap();
        ev.set_text("SUMMARY", "Lunch; with Ann, Bob");
        ev.set_raw("DTSTART", &[("VALUE", "DATE")], "20261204");
        ev.set_text("LOCATION", "");
        let again = parse(&c.to_string()).unwrap();
        let ev = again.children_named("VEVENT").next().unwrap();
        assert_eq!(ev.text("SUMMARY"), "Lunch; with Ann, Bob");
        assert_eq!(ev.get("DTSTART").unwrap().value, "20261204");
        assert!(ev.get("LOCATION").is_none());
    }
}

#[test]
fn series_lookup_keeps_exception_fallback_explicit() {
    let mut root = Component::calendar();
    let mut ev = Component::new("VEVENT");
    ev.set_text("UID", "series");
    ev.set_raw("RECURRENCE-ID", &[("VALUE", "DATE")], "20261216");
    root.children.push(ev.clone());
    assert!(root.master(None).is_none());
    assert_eq!(root.master_or_first(), Some(&ev));
    ev.remove("RECURRENCE-ID");
    root.children.push(ev.clone());
    assert_eq!(root.master(Some("series")), Some(&ev));
    assert!(root.master(Some("other")).is_none());
    assert_eq!(root.master_or_first(), Some(&ev));
}

#[test]
fn shared_property_writer_preserves_quoted_parameters_and_groups() {
    let raw = format!("item1.X-EXTRA;X-KEY=\"a:b\":{}", "日本語".repeat(18));
    let mut c = Component::calendar();
    let p = parse_line(&raw).unwrap();
    assert_eq!(p.param("x-key"), Some("a:b"));
    c.props.push(p.clone());
    let text = c.to_string();
    assert!(text.contains("\r\n "));
    assert!(text.lines().all(|s| s.len() <= 75));
    assert_eq!(parse(&text).unwrap().get("X-EXTRA"), Some(&p));
}

#[test]
fn wrapper_and_master_characterization() {
    let mut cal = Component::calendar();
    assert_eq!(cal.to_string(), "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//thurn//calendar//EN\r\nEND:VCALENDAR\r\n");
    for (uid, exception) in [("a",true),("b",false),("a",false)] {
        let mut ev = Component::new("VEVENT");
        ev.set_text("UID", uid);
        if exception { ev.set_raw("RECURRENCE-ID", &[], "20261201T000000Z"); }
        cal.children.push(ev);
    }
    assert_eq!(cal.master(None).unwrap().text("UID"), "b");
    cal.master_mut(Some("a")).unwrap().set_text("SUMMARY", "master");
    assert_eq!(cal.master(Some("a")).unwrap().text("SUMMARY"), "master");
    assert!(cal.children[0].get("SUMMARY").is_none());
    assert!(cal.master(Some("c")).is_none());
}
