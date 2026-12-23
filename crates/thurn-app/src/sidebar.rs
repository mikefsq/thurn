//! Local data for the mail sidebar: agenda, people, tasks and attachments.
use crate::calendar::{self as cal, Tz};
use crate::{addressbook as ab, config::Config, store::{Row, Store}, tasks};
use jiff::{ToSpan, civil::Date};

#[derive(Default)]
pub struct Data {
    pub calendars: Vec<(i64, String)>,
    pub items: Vec<Entry>,
    pub empty: &'static str,
}

pub enum Entry {
    Event(Box<cal::Occurrence>),
    Person(String, String, Option<i64>),
    Task(tasks::SidebarTask),
    Message(Box<Row>, Vec<String>),
}

pub fn agenda(
    db: &Store,
    cfg: &Config,
    date: Date,
    filter: Option<i64>,
    query: &str,
) -> anyhow::Result<Data> {
    let mut calendars = cal::visible_calendars(db, cfg)?;
    let mut data = Data {
        calendars: calendars.iter().map(|c| (c.id, c.name.clone())).collect(),
        empty: "No matching events in the next 30 days.",
        ..Default::default()
    };
    if calendars.iter().any(|c| Some(c.id) == filter) {
        calendars.retain(|c| Some(c.id) == filter);
    }
    let from = cal::midnight(Tz::LOCAL, date);
    let until = cal::midnight(Tz::LOCAL, date.checked_add(30.days())?);
    let objects = cal::lookup(db, &calendars, cal::Lookup::Range(from, until))?;
    data.items = cal::agenda(&objects, &calendars, cfg, from, until)
        .into_iter()
        .filter(|e| {
            query.is_empty()
                || e.summary.to_lowercase().contains(query)
                || e.location.to_lowercase().contains(query)
        })
        .map(|e| Entry::Event(Box::new(e)))
        .collect();
    Ok(data)
}

pub fn people(db: &Store, cfg: &Config, rows: &[Row], query: &str) -> anyhow::Result<Data> {
    let mut data = Data {
        empty: "No matching contacts.",
        ..Default::default()
    };
    if query.is_empty() {
        data.empty = "Select a conversation or search your contacts.";
        let mut seen = std::collections::HashSet::new();
        for row in rows.iter().rev() {
            let mut add = |name: String, email: String| {
                if !email.is_empty() && seen.insert(email.to_lowercase()) {
                    data.items.push(Entry::Person(name, email, None));
                }
            };
            if let Some(email) = db.sender_addr(row.id)? {
                add(row.sender.clone(), email);
            }
            for a in crate::compose::parse_addrs(&row.recipients) {
                add(a.name.unwrap_or_default(), a.email);
            }
        }
    } else {
        for e in ab::entries(db, &ab::books(db, cfg)?)? {
            let name = e.card.name();
            let emails = e.card.emails();
            let matching = emails
                .iter()
                .find(|(_, a)| a.to_lowercase().contains(query));
            if e.card.matches(query) {
                let email = matching
                    .or_else(|| emails.first())
                    .map(|(_, a)| a.clone())
                    .unwrap_or_default();
                data.items.push(Entry::Person(name, email, Some(e.id)));
            }
        }
        data.items.sort_by_cached_key(|item| match item {
            Entry::Person(n, _, _) => n.to_lowercase(),
            _ => String::new(),
        });
    }
    Ok(data)
}

pub fn files(db: &Store, rows: Vec<Row>, scanning: bool) -> anyhow::Result<Data> {
    let mut data = Data {
        empty: if rows.is_empty() {
            "Select a conversation to see attachments."
        } else {
            "No known attachments in this conversation."
        },
        ..Default::default()
    };
    for row in rows.into_iter().rev().filter(|r| r.attachment) {
        let mut labels = vec![];
        for file in db.attachment_summaries(row.id)? {
            let state = match file.scan {
                Some(Some(_)) => "Threat detected",
                _ if !scanning => "Scanning off",
                Some(None) => "Scanned",
                None => "No scan recorded",
            };
            let location = if file.on_server {
                "On server"
            } else {
                "Downloaded"
            };
            labels.push(format!(
                "{} · {}\n{location} · {state}",
                file.name,
                size_text(file.size)
            ));
        }
        if !labels.is_empty() {
            data.items.push(Entry::Message(Box::new(row), labels));
        }
    }
    Ok(data)
}

pub fn size_text(bytes: usize) -> String {
    let kb = bytes.div_ceil(1024);
    if kb >= 1024 { format!("{:.1} MB", kb as f64 / 1024.0) } else { format!("{kb} KB") }
}
