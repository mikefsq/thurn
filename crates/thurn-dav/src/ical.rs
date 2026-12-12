//! Represent iCalendar data (RFC 5545) as nested components with ordered content lines.
//! Preserve unedited properties when writing changes.

use crate::vcard::{Prop, escape, fold, parse_line, unescape, unfold};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Component {
    pub name: String,
    pub props: Vec<Prop>,
    pub children: Vec<Component>,
}

/// The first top-level component (normally VCALENDAR).
pub fn parse(s: &str) -> Option<Component> {
    let mut stack: Vec<Component> = vec![];
    for line in unfold(s) {
        let Some(p) = parse_line(&line) else { continue };
        match p.name.as_str() {
            "BEGIN" => stack.push(Component { name: p.value.trim().to_ascii_uppercase(), ..Default::default() }),
            "END" => {
                let done = stack.pop()?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(done),
                    None => return Some(done),
                }
            }
            _ => {
                if let Some(c) = stack.last_mut() {
                    c.props.push(p);
                }
            }
        }
    }
    None
}

impl Component {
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
        p.params.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.trim_matches('"'))
    }

    /// Children of a kind (VEVENT, VTIMEZONE…).
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Component> + 'a {
        self.children.iter().filter(move |c| c.name.eq_ignore_ascii_case(name))
    }

    fn write(&self, out: &mut String) {
        out.push_str(&format!("BEGIN:{}\r\n", self.name));
        for p in &self.props {
            let mut line = String::new();
            if !p.group.is_empty() {
                line.push_str(&p.group);
                line.push('.');
            }
            line.push_str(&p.name);
            for (k, v) in &p.params {
                line.push(';');
                line.push_str(k);
                line.push('=');
                line.push_str(v);
            }
            line.push(':');
            line.push_str(&p.value);
            fold(&line, out);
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
