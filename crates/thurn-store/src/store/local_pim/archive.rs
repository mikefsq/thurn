//! Run inside the same transaction as the Maildir handoff. Use fresh collection
//! IDs so a delayed server response can never overwrite a local object.
use super::*;
use crate::{config::Account, model::calendar};
use crate::store::calendar_rows;
use anyhow::Context;
use std::collections::HashSet;

fn unique_name(used: &mut HashSet<String>, source: &str, fallback: &str, owner: &str) -> String {
    let title = source.trim();
    let title = if title.is_empty() { fallback } else { title };
    if used.insert(title.to_lowercase()) {
        return title.to_owned();
    }
    let base = format!("{title} ({owner})");
    let mut candidate = base.clone();
    let mut i = 2;
    while !used.insert(candidate.to_lowercase()) {
        candidate = format!("{base} {i}");
        i += 1;
    }
    candidate
}

// Some providers have distinct objects with the same iCalendar/vCard UID.
// Keep both instead of overwriting the first with an upsert.
fn resource(used: &mut HashSet<String>, collection: &str, uid: &str, extension: &str) -> String {
    let key = digest(uid.as_bytes());
    let key = if used.insert(key.clone()) {
        key
    } else {
        Uuid::new_v4().to_string()
    };
    format!("{collection}/{key}.{extension}")
}

pub(crate) fn archive_collections(
    s: &Store,
    acct: &Account,
    calendars: bool,
    contacts: bool,
) -> Result<()> {
    if calendars {
        let all = calendar_rows::calendars(s)?;
        let mut names = all
            .iter()
            .filter(|c| c.is_local())
            .map(|c| c.name.to_lowercase())
            .collect();
        for cal in all.into_iter().filter(|c| c.account == acct.name) {
            let title = unique_name(&mut names, &cal.name, "Calendar", acct.label());
            let url = format!("local:{}", Uuid::new_v4());
            let id = s.upsert_calendar(LOCAL_PIM, &url, &title, &cal.color, false, false)?;
            s.set_calendar_components(id, "VEVENT,VTODO")?;
            let mut used = HashSet::new();
            let mut query =
                s.db.prepare("SELECT data FROM events WHERE calendar=?1 ORDER BY id")?;
            for data in query.query_map([cal.id], |r| r.get::<_, String>(0))? {
                let mut root = thurn_ical::ical::parse(&data?)
                    .filter(|r| r.name == "VCALENDAR")
                    .with_context(|| {
                        format!("Cannot read an item in {title}. Sync the calendar again.")
                    })?;
                let mut uid = None;
                for event in root
                    .children
                    .iter_mut()
                    .filter(|e| matches!(e.name.as_str(), "VEVENT" | "VTODO"))
                {
                    // Keep meeting links and embedded attachments. Exchange download
                    // handles aren't usable after the online account is removed.
                    event.remove(calendar::X_GRAPH_ID);
                    event.remove(calendar::ATTACHMENT_DATA);
                    if event.text("UID").is_empty() {
                        event.set_text("UID", &Uuid::new_v4().to_string());
                    }
                    uid.get_or_insert_with(|| event.text("UID"));
                }
                let uid = uid.with_context(|| format!("Unsupported calendar item in {title}."))?;
                let item = resource(&mut used, &url, &uid, "ics");
                s.put_event(id, &item, &Uuid::new_v4().to_string(), &root.to_string())?;
            }
        }
        s.drop_calendars(&acct.name, &[])?;
    }
    if contacts {
        let all = s.books()?;
        let mut names = all
            .iter()
            .filter(|b| b.account == LOCAL_PIM)
            .map(|b| b.name.to_lowercase())
            .collect();
        for book in all.into_iter().filter(|b| b.account == acct.name) {
            let title = unique_name(&mut names, &book.name, "Contacts", acct.label());
            let url = format!("local:{}", Uuid::new_v4());
            let id = s.upsert_book(LOCAL_PIM, &url, &title)?;
            let mut used = HashSet::new();
            let mut query =
                s.db.prepare("SELECT data FROM cards WHERE book=?1 ORDER BY id")?;
            for data in query.query_map([book.id], |r| r.get::<_, String>(0))? {
                let mut data = data?;
                let mut card = thurn_ical::vcard::parse(&data).with_context(|| {
                    format!("Cannot read a contact in {title}. Sync the address book again.")
                })?;
                if card.uid().is_empty() {
                    card.set_text("UID", &Uuid::new_v4().to_string());
                    data = card.to_string();
                }
                let item = resource(&mut used, &url, &card.uid(), "vcf");
                s.put_card(id, &item, &Uuid::new_v4().to_string(), &data)?;
            }
        }
        s.drop_books(&acct.name, &[])?;
    }
    Ok(())
}
