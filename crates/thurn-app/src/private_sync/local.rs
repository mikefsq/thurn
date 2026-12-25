//! Opt-in local address books and tasks. Keep one revision per object. A
//! mixed local calendar can contain events which must never enter this log.
use super::{Records, records::diff};
use crate::{config::LOCAL_PIM, store::Store};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) struct Local {
    contacts: bool,
    lists: BTreeMap<String, i64>,
    occupied: std::collections::BTreeSet<String>,
}

fn task(data: &str) -> bool {
    thurn_ical::ical::parse_for_edit(data).is_some_and(|root| {
        root.name == "VCALENDAR"
            && root
                .children
                .iter()
                .any(|c| c.name == "VTODO" && !c.text("UID").is_empty())
            && root
                .children
                .iter()
                .all(|c| matches!(c.name.as_str(), "VTODO" | "VTIMEZONE"))
    })
}

fn local_id(url: &str) -> bool {
    url.strip_prefix("local:")
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

impl Local {
    pub fn read(db: &Store, area: &str, out: &mut Records) -> Result<Self> {
        let contacts = area == "contacts";
        let mut lists = BTreeMap::new();
        let mut occupied = std::collections::BTreeSet::new();
        if contacts {
            for b in db
                .books()?
                .into_iter()
                .filter(|b| b.account == LOCAL_PIM && local_id(&b.url))
            {
                out.insert(format!("list/{}", b.url), b.name.into());
                for c in db.cards(Some(b.id))? {
                    out.insert(format!("item/{}/{}", b.url, c.url), c.data.into());
                }
                lists.insert(b.url, b.id);
            }
        } else {
            for c in crate::calendar::calendars(db)?
                .into_iter()
                .filter(|c| c.is_local() && c.has_tasks() && local_id(&c.url))
            {
                let mut any = false;
                db.visit_events(Some(c.id), |o| {
                    if task(&o.data) {
                        out.insert(format!("item/{}/{}", c.url, o.url), o.data.into());
                        any = true;
                    } else {
                        occupied.insert(format!("item/{}/{}", c.url, o.url));
                    }
                    Ok(())
                })?;
                if any || !c.has_events() {
                    out.insert(
                        format!("list/{}", c.url),
                        serde_json::to_value((c.name, c.color))?,
                    );
                }
                lists.insert(c.url, c.id);
            }
        }
        Ok(Self {
            contacts,
            lists,
            occupied,
        })
    }

    pub fn available(&self, key: &str) -> bool {
        if self.occupied.contains(key) {
            return false;
        }
        match key.split_once('/') {
            Some(("list", id)) => local_id(id),
            Some(("item", rest)) => rest
                .split_once('/')
                .is_some_and(|(id, url)| local_id(id) && !url.is_empty()),
            _ => false,
        }
    }

    pub fn apply(&self, db: &Store, before: &Records, after: &Records) -> Result<()> {
        let mut lists = self.lists.clone();
        for key in diff(before, after) {
            let Some(url) = key.strip_prefix("list/") else {
                continue;
            };
            let Some(value) = after.get(key) else {
                continue;
            };
            let (name, color): (String, String) = if self.contacts {
                (serde_json::from_value(value.clone())?, String::new())
            } else {
                serde_json::from_value(value.clone())?
            };
            ensure!(
                !name.trim().is_empty() && !name.chars().any(char::is_control),
                "Invalid local collection name"
            );
            let id = if self.contacts {
                db.upsert_book(LOCAL_PIM, url, &name)?
            } else {
                let id = db.upsert_calendar(LOCAL_PIM, url, &name, &color, false, false)?;
                if !lists.contains_key(url) {
                    db.set_calendar_components(id, "VTODO")?;
                }
                id
            };
            lists.insert(url.into(), id);
        }
        for key in diff(before, after) {
            let Some((list, url)) = key.strip_prefix("item/").and_then(|s| s.split_once('/'))
            else {
                continue;
            };
            // A concurrent creation can survive deletion of its parent
            // on a different device. Recover it under the permanent list ID.
            let id = if let Some(id) = lists.get(list) {
                *id
            } else {
                let label = format!("Recovered {}", &list[6..14]);
                let id = if self.contacts {
                    db.upsert_book(LOCAL_PIM, list, &label)?
                } else {
                    let id = db.upsert_calendar(LOCAL_PIM, list, &label, "", false, false)?;
                    db.set_calendar_components(id, "VTODO")?;
                    id
                };
                lists.insert(list.into(), id);
                id
            };
            let etag = Uuid::new_v4().to_string();
            if let Some(value) = after.get(key) {
                let data = value.as_str().context("Invalid local record")?;
                if self.contacts {
                    ensure!(
                        url.starts_with(&format!("{list}/"))
                            && thurn_ical::vcard::parse(data)
                                .is_some_and(|card| !card.uid().is_empty()),
                        "Invalid local contact"
                    );
                    db.put_card(id, url, &etag, data)?;
                } else {
                    ensure!(
                        task(data)
                            && (url.starts_with(&format!("{list}/"))
                                || url
                                    .strip_prefix("local-task:")
                                    .is_some_and(|s| Uuid::parse_str(s).is_ok())),
                        "Invalid local task"
                    );
                    db.put_event(id, url, &etag, data)?;
                }
            } else if self.contacts {
                db.delete_card(id, url)?;
            } else {
                db.delete_event(id, url)?;
            }
        }
        // Never cascade a list deletion into unsynced objects or calendar events.
        for key in diff(before, after).filter(|k| !after.contains_key(*k)) {
            if let Some(url) = key.strip_prefix("list/") {
                db.remove_empty_local_collection(url, self.contacts)?;
            }
        }
        Ok(())
    }
}
