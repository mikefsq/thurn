use super::{Records, annotations::Mailboxes};
use crate::{
    calendar::{self, Calendar, MailSource, MeetingDeadline, Workflow},
    config::Config,
    store::Store,
    tasks::Prefs,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Maps are rebuilt from the local profile. Neither collection row IDs nor
/// account display names are portable.
#[derive(Default)]
pub(super) struct Collections {
    pub by_id: BTreeMap<String, Calendar>,
    pub portable: BTreeMap<i64, String>,
    list_ids: BTreeMap<String, String>,
}

impl Collections {
    pub fn new(db: &Store, cfg: &Config, local: bool) -> Result<Self> {
        let accounts = calendar::accounts(cfg);
        let bindings = super::mapping::Bindings::current(db, cfg)?;
        let mut result = Self::default();
        for list in calendar::visible_calendars(db, cfg)? {
            let mut portable = list.clone();
            if list.is_local() {
                if !local {
                    continue;
                }
            } else if !list.is_subscription() {
                let Some(account) = accounts.iter().find(|a| a.name == list.account) else {
                    continue;
                };
                let Some(scope) =
                    bindings.calendar(account, list.details.remote_account.is_some())?
                else {
                    continue;
                };
                portable.account = scope;
            }
            let id = portable.task_list_id().id.to_string();
            result.portable.insert(list.id, id.clone());
            result
                .list_ids
                .insert(list.task_list_id().id.to_string(), id.clone());
            ensure!(
                result.by_id.insert(id, list).is_none(),
                "Ambiguous calendar identity"
            );
        }
        Ok(result)
    }
}

struct Binding {
    pub account: String,
    pub id: Uuid,
    pub original: Workflow,
}

pub(super) struct Relationships {
    bindings: BTreeMap<String, Binding>,
    collections: Collections,
    mail: Option<Mailboxes>,
    ids: BTreeMap<String, String>,
    unavailable: BTreeSet<String>,
}

fn portable_group(
    group: &str,
    ids: &BTreeMap<String, String>,
    lists: &BTreeMap<String, String>,
) -> Option<String> {
    match group.split_once(':') {
        Some(("1", id)) if id != "-" => Some(format!("1:{}", ids.get(id)?)),
        Some(("4", id)) => Some(format!("4:{}", lists.get(id)?)),
        _ => Some(group.to_string()),
    }
}

impl Relationships {
    pub fn read(
        db: &Store,
        cfg: &Config,
        local: bool,
        links: bool,
        out: &mut Records,
    ) -> Result<Self> {
        // A provider task may reference a local meeting even when only
        // provider task workflows are selected.
        let collections = Collections::new(db, cfg, local || links)?;
        let mut this = Self {
            bindings: BTreeMap::new(),
            collections,
            mail: links.then(|| Mailboxes::new(db, cfg)).transpose()?,
            ids: BTreeMap::new(),
            unavailable: BTreeSet::new(),
        };
        let lists: Vec<_> = this
            .collections
            .by_id
            .values()
            .filter(|c| c.has_tasks() && !c.is_subscription() && (local || !c.is_local()))
            .cloned()
            .collect();
        for item in calendar::task_items(db, &lists)? {
            let b = &item.task.binding;
            if b.uid.is_empty() {
                continue;
            }
            let scope = &this.collections.portable[&item.task.calendar];
            let list = &this.collections.by_id[scope];
            let mut id = Uuid::new_v5(&scope.parse()?, b.uid.as_bytes());
            if let Some(r) = &b.recurrence_id {
                id = Uuid::new_v5(&id, r.param("TZID").unwrap_or_default().as_bytes());
                id = Uuid::new_v5(&id, r.value.as_bytes());
            }
            let id = id.to_string();
            if let Some(mail) = &this.mail {
                if let Some(source) = &item.workflow.source {
                    let key = format!("source/{id}");
                    if let Some((account, msg, date)) = source.portable()
                        && let Some((scope, _)) = mail.0.iter().find(|(_, name)| *name == account)
                    {
                        out.insert(key, serde_json::to_value((scope, msg, date))?);
                    } else {
                        this.unavailable.insert(key);
                    }
                }
                if let Some(m) = &item.workflow.meeting {
                    let key = format!("meeting/{id}");
                    if let Some(scope) = this.collections.portable.get(&m.calendar) {
                        let mut deadline = m.clone();
                        deadline.calendar = 0;
                        out.insert(key, serde_json::to_value((scope, deadline))?);
                    } else {
                        this.unavailable.insert(key);
                    }
                }
            } else {
                let mut w = item.workflow.clone();
                w.source = None;
                w.meeting = None;
                if w != Workflow::default() {
                    out.insert(format!("workflow/{id}"), serde_json::to_value(w)?);
                }
            }
            this.ids.insert(item.id(), id.clone());
            let binding = Binding {
                account: list.account.clone(),
                id: b.id,
                original: item.workflow,
            };
            ensure!(
                this.bindings.insert(id, binding).is_none(),
                "Ambiguous provider task identity"
            );
        }
        if !links {
            this.organization(&Prefs::load(db)?, out)?;
        }
        Ok(this)
    }

    fn organization(&self, p: &Prefs, out: &mut Records) -> Result<()> {
        for (id, folder) in &p.organize.filing {
            if let Some(key) = self.ids.get(id) {
                out.insert(format!("filing/{key}"), folder.clone().into());
            }
        }
        let mut order = |key: String, items: &[String]| -> Result<()> {
            let ids: Vec<_> = items.iter().filter_map(|id| self.ids.get(id)).collect();
            if !ids.is_empty() {
                out.insert(key, serde_json::to_value(ids)?);
            }
            Ok(())
        };
        for (id, t) in &p.organize.tags {
            order(format!("tag-order/{id}"), &t.order)?;
        }
        for view in &p.saved {
            for (group, items) in &view.orders {
                if let Some(key) = portable_group(group, &self.ids, &self.collections.list_ids) {
                    order(
                        format!("view-order/{}", serde_json::to_string(&(&view.name, key))?),
                        items,
                    )?;
                }
            }
        }
        Ok(())
    }

    // Keep portable references distinct from older, profile-specific scopes.
    // A legacy view is upgraded by the device that can identify its source.
    pub fn export_scope(&self, scope: &str) -> Option<String> {
        if let Some(id) = scope.strip_prefix("project:") {
            Some(format!("sync-project:{}", self.ids.get(id)?))
        } else if Uuid::parse_str(scope).is_ok() {
            Some(format!(
                "sync-list:{}",
                self.collections.list_ids.get(scope)?
            ))
        } else {
            Some(scope.to_owned())
        }
    }

    pub fn import_scope(&self, scope: &str) -> Option<String> {
        if let Some(id) = scope.strip_prefix("sync-project:") {
            let binding = self.bindings.get(id)?;
            Some(format!("project:{}", binding.id))
        } else if let Some(id) = scope.strip_prefix("sync-list:") {
            Some(
                self.collections
                    .by_id
                    .get(id)?
                    .task_list_id()
                    .id
                    .to_string(),
            )
        } else {
            self.export_scope(scope).map(|_| scope.to_owned())
        }
    }

    pub fn available(&self, key: &str) -> bool {
        if self.unavailable.contains(key) {
            return false;
        }
        let Some((kind, id)) = key.split_once('/') else {
            return false;
        };
        if self.mail.is_some() {
            return matches!(kind, "meeting" | "source") && self.bindings.contains_key(id);
        }
        match kind {
            "workflow" | "filing" => self.bindings.contains_key(id),
            "tag" | "folder" | "view" | "tag-order" | "view-order" => true,
            _ => false,
        }
    }

    pub fn ready(&self, key: &str, value: Option<&Value>) -> bool {
        let Some(v) = value else {
            return true;
        };
        let scope = || v.get(0).and_then(Value::as_str);
        match key.split_once('/') {
            Some(("view", _)) => v
                .get("scope")
                .and_then(Value::as_str)
                .is_some_and(|s| self.import_scope(s).is_some()),
            Some(("source", _)) => {
                scope().is_some_and(|s| self.mail.as_ref().is_some_and(|m| m.0.contains_key(s)))
            }
            Some(("meeting", _)) => scope().is_some_and(|s| {
                self.collections
                    .by_id
                    .get(s)
                    .is_some_and(Calendar::has_events)
            }),
            Some(("tag-order" | "view-order", _)) => v.as_array().is_some_and(|items| {
                items
                    .iter()
                    .all(|id| id.as_str().is_some_and(|i| self.bindings.contains_key(i)))
            }),
            _ => true,
        }
    }

    pub fn apply(&self, db: &Store, before: &Records, after: &Records) -> Result<()> {
        for (id, b) in &self.bindings {
            let mut w = b.original.clone();
            let changed = |key: &str| before.get(key) != after.get(key);
            if let Some(mail) = &self.mail {
                let key = format!("source/{id}");
                if changed(&key) {
                    w.source = if let Some(value) = after.get(&key) {
                        let (scope, msg, date): (String, String, i64) =
                            serde_json::from_value(value.clone())?;
                        ensure!(!msg.is_empty(), "Missing source Message-ID");
                        Some(MailSource::from_reference(
                            mail.0[&scope].clone(),
                            msg,
                            date,
                        ))
                    } else {
                        None
                    };
                }
                let key = format!("meeting/{id}");
                if changed(&key) {
                    w.meeting = if let Some(value) = after.get(&key) {
                        let (scope, mut m): (String, MeetingDeadline) =
                            serde_json::from_value(value.clone())?;
                        m.calendar = self.collections.by_id[&scope].id;
                        Some(m)
                    } else {
                        None
                    };
                }
            } else {
                let key = format!("workflow/{id}");
                if !changed(&key) {
                    continue;
                }
                w = after
                    .get(&key)
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?
                    .unwrap_or_default();
                w.meeting.clone_from(&b.original.meeting);
                w.source.clone_from(&b.original.source);
            }
            if w != b.original {
                let text = (w != Workflow::default())
                    .then(|| serde_json::to_string(&w))
                    .transpose()?;
                db.set_state(
                    &b.account,
                    &format!("task.workflow.v1.{}", b.id),
                    text.as_deref(),
                )?;
            }
        }
        Ok(())
    }

    pub fn apply_order(&self, p: &mut Prefs, before: &Records, after: &Records) -> Result<()> {
        let reverse = |m: &BTreeMap<String, String>| {
            m.iter()
                .map(|(a, b)| (b.clone(), a.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        let ids = reverse(&self.ids);
        let lists = reverse(&self.collections.list_ids);
        for key in super::records::diff(before, after) {
            let Some((kind, id)) = key.split_once('/') else {
                continue;
            };
            let saved = after.get(key);
            if kind == "filing" {
                let local = &ids[id];
                if let Some(folder) = saved
                    .and_then(Value::as_str)
                    .filter(|f| p.organize.folders.contains_key(*f))
                {
                    p.organize.filing.insert(local.clone(), folder.into());
                } else {
                    p.organize.filing.remove(local);
                }
                continue;
            }
            let order = match kind {
                "tag-order" => p.organize.tags.get_mut(id).map(|t| &mut t.order),
                "view-order" => {
                    let (name, group): (String, String) = serde_json::from_str(id)?;
                    let Some(local) = portable_group(&group, &ids, &lists) else {
                        continue;
                    };
                    p.saved
                        .iter_mut()
                        .find(|v| v.name == name)
                        .map(|v| v.orders.entry(local).or_default())
                }
                _ => None,
            };
            if let Some(order) = order {
                let remote: Vec<String> = saved
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?
                    .unwrap_or_default();
                let mut next = remote
                    .iter()
                    .map(|id| ids.get(id).cloned().context("Missing ordered task"))
                    .collect::<Result<Vec<_>>>()?;
                next.extend(
                    order
                        .iter()
                        .filter(|id| !self.ids.contains_key(*id))
                        .cloned(),
                );
                *order = next;
            }
        }
        Ok(())
    }
}
