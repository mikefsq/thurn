//! Complete a single search term. The query text remains the source of truth.
use crate::App;
use std::ops::Range;

pub(crate) const FIELDS: &[(&str, &str)] = &[
    ("From", "from:"),
    ("To", "to:"),
    ("Subject", "subject:"),
    ("Body", "body:"),
    ("Date…", "on:"),
    ("Has attachment", "has:attachment"),
    ("Attachment name", "filename:"),
    ("Unread", "is:unread"),
    ("VIP senders", "is:vip"),
    ("Flagged", "is:flagged"),
    ("Flag color", "flag:"),
    ("More status filters", "is:"),
    ("Tag", "tag:"),
    ("Folder", "in:"),
    ("Account", "account:"),
    ("On or after…", "after:"),
    ("Before…", "before:"),
    ("Exact sender address", "from-address:"),
    ("Larger than", "larger:"),
    ("Smaller than", "smaller:"),
];

pub const DATES: &[(&str, &str)] = &[
    ("Last 24 hours", "newer:1d"),
    ("Last 7 days", "newer:7d"),
    ("Last 30 days", "newer:30d"),
    ("Older than a year", "older:1y"),
];

pub struct Hint {
    pub label: String,
    pub term: String,
}

pub fn current(q: &str, position: i32) -> Range<usize> {
    // Text entries count characters, the query parser uses UTF-8 byte offsets.
    let at = q
        .char_indices()
        .nth(position as usize)
        .map_or(q.len(), |(i, _)| i);
    crate::search::term_ranges(q)
        .find(|r| r.start <= at && at <= r.end)
        .unwrap_or(at..at)
}

pub fn insert(q: &str, range: Range<usize>, term: &str) -> (String, i32) {
    let mut out = q[..range.start].to_owned();
    out.push_str(term);
    let rest = &q[range.end..];
    if !term.ends_with(':') && rest.is_empty() {
        out.push(' ');
    }
    let caret = out.chars().count() as i32;
    out.push_str(rest);
    (out, caret)
}

pub fn literal(value: &str) -> String {
    if value.contains(char::is_whitespace) {
        format!("\"{value}\"")
    } else {
        value.to_owned()
    }
}

pub fn fields(token: &str) -> Vec<Hint> {
    let lower = token.to_lowercase();
    let mut rows = Vec::new();
    for &(label, term) in FIELDS.iter().chain(DATES) {
        if term.starts_with(&lower) || label.to_lowercase().starts_with(&lower) {
            rows.push(Hint {
                label: label.into(),
                term: term.into(),
            });
        }
    }
    // A word already typed can also become a field value.
    if !token.is_empty() && !token.contains(':') {
        let value = literal(token.trim_matches('"'));
        if !value.is_empty() {
            for &(label, prefix) in &FIELDS[..4] {
                rows.push(Hint {
                    label: label.into(),
                    term: format!("{prefix}{value}"),
                });
            }
        }
    }
    rows
}

/// What can complete the term at the caret.
pub fn hints(g: &App, token: &str) -> Vec<Hint> {
    let Some((key, value)) = token.split_once(':') else {
        return fields(token);
    };
    let key = key.to_ascii_lowercase();
    let value = value.trim_matches('"').to_lowercase();
    let mut rows = Vec::new();
    let mut add = |label: &str, v: &str| {
        if !v.contains('"')
            && (v.to_lowercase().contains(&value) || label.to_lowercase().contains(&value))
        {
            rows.push(Hint {
                label: label.to_owned(),
                term: format!("{key}:{}", literal(v)),
            });
        }
    };
    match key.as_str() {
        "is" => {
            for v in [
                "unread",
                "read",
                "vip",
                "flagged",
                "answered",
                "draft",
                "suspicious",
                "dangerous",
                "new-sender",
                "spam",
                "virus",
            ] {
                add(&v.replace('-', " "), v);
            }
        }
        "flag" => {
            for color in crate::store::FlagColor::ALL {
                add(color.name(), color.name());
            }
        }
        "has" => add("Has attachment", "attachment"),
        "in" => {
            let folders = g.folder_state.list.borrow();
            let mut names: Vec<_> = folders
                .iter()
                .filter(|f| f.selectable)
                .map(|f| &f.name)
                .collect();
            names.sort_unstable();
            names.dedup();
            for name in names {
                add(name, name);
            }
        }
        "account" => {
            let cfg = g.cfg();
            for name in cfg.mailbox_names() {
                let label = cfg.account_label(name);
                add(
                    label,
                    if cfg.account_key(label).ok() == Some(name) && !label.contains('"') {
                        label
                    } else {
                        name
                    },
                );
            }
        }
        "tag" => {
            for tag in g.cfg().tags() {
                add(&tag.name, &tag.name);
            }
        }
        "on" | "after" | "before" => rows.push(Hint {
            label: "Choose date…".into(),
            term: format!("{key}:"),
        }),
        "older" | "newer" => {
            for (label, v) in [
                ("24 hours", "1d"),
                ("7 days", "7d"),
                ("30 days", "30d"),
                ("1 year", "1y"),
            ] {
                add(label, v);
            }
        }
        "larger" | "smaller" => {
            for v in ["100K", "1M", "5M", "10M", "25M"] {
                add(v, v);
            }
        }
        _ => {}
    }
    rows.retain(|h| !h.term.eq_ignore_ascii_case(token) || h.term.ends_with(':'));
    rows
}

#[test]
fn edits_only_the_term_under_the_caret() {
    let q = r#"from:José subject:"team budget" is:unread"#;
    let range = current(q, 25);
    assert_eq!(&q[range.clone()], r#"subject:"team budget""#);
    let (text, pos) = insert(q, range, "subject:旅行");
    assert_eq!(text, "from:José subject:旅行 is:unread");
    assert_eq!(pos as usize, "from:José subject:旅行".chars().count());
    assert_eq!(
        insert("a ", current("a ", 2), "is:read"),
        ("a is:read ".into(), 10)
    );
    assert!(
        fields("\"team budget\"")
            .iter()
            .any(|h| h.term == r#"subject:"team budget""#)
    );
    for h in fields("") {
        crate::search::parse(&h.term).unwrap();
    }
}
