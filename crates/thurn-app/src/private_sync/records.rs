use super::{
    annotations::Mailboxes,
    local::Local,
    relationships::Relationships,
    settings::{File, Settings},
};
#[cfg(test)]
use crate::calendar::{self, Workflow};
use crate::{
    config::Config,
    store::Store,
    tasks::{
        Prefs,
        preferences::{Definitions, ViewDefinition},
    },
    ui_state::{MAIL, MailPreferences},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) type Records = BTreeMap<String, Value>;

enum Scope {
    Mail,
    Annotations(Mailboxes),
    Settings(Settings),
    Tasks(Box<Relationships>, bool),
    Local(Local),
}

pub(super) struct Snapshot {
    pub values: Records,
    scope: Scope,
}

pub(super) fn diff<'a>(a: &'a Records, b: &'a Records) -> impl Iterator<Item = &'a String> {
    a.keys()
        .filter(|k| a.get(*k) != b.get(*k))
        .chain(b.keys().filter(|k| !a.contains_key(*k)))
}

impl Snapshot {
    pub fn read(store: &Store, cfg: &Config, area: &str, local: bool) -> Result<Self> {
        let mut values = Records::new();
        let scope = match area {
            "annotations" => {
                let boxes = Mailboxes::new(store, cfg)?;
                boxes.load(store, &mut values)?;
                Scope::Annotations(boxes)
            }
            "local-tasks" | "contacts" => Scope::Local(Local::read(store, area, &mut values)?),
            "mail" => {
                if let Some(text) = store.state("", MAIL)? {
                    let settings: MailPreferences = serde_json::from_str(&text)?;
                    values.insert("threads".into(), settings.threads.into());
                    values.insert(
                        "headers".into(),
                        serde_json::to_value(settings.compose_headers)?,
                    );
                }
                Scope::Mail
            }
            "tasks" | "links" => {
                if area == "tasks" {
                    let defs = Prefs::load(store)?.definitions();
                    for (id, tag) in defs.tags {
                        values.insert(format!("tag/{id}"), serde_json::to_value(tag)?);
                    }
                    for (id, folder) in defs.folders {
                        values.insert(format!("folder/{id}"), folder.into());
                    }
                    for view in defs.saved {
                        values.insert(format!("view/{}", view.name), serde_json::to_value(view)?);
                    }
                }
                Scope::Tasks(
                    Box::new(Relationships::read(
                        store,
                        cfg,
                        local,
                        area == "links",
                        &mut values,
                    )?),
                    area == "links",
                )
            }
            _ => Scope::Settings(Settings::read(area, store, cfg, &mut values)?),
        };
        Ok(Self { values, scope })
    }

    pub fn available(&self, key: &str) -> bool {
        match &self.scope {
            Scope::Mail => matches!(key, "threads" | "headers"),
            Scope::Annotations(a) => a.available(key),
            Scope::Settings(s) => s.available(key),
            Scope::Tasks(t, _) => t.available(key),
            Scope::Local(l) => l.available(key),
        }
    }

    pub fn ready(&self, key: &str, v: Option<&Value>) -> bool {
        match &self.scope {
            Scope::Settings(s) => s.ready(key, v),
            Scope::Tasks(t, _) => t.ready(key, v),
            _ => true,
        }
    }

    pub fn write(&self, db: &Store, values: &Records, file: Option<File>) -> Result<()> {
        let tasks = match &self.scope {
            Scope::Settings(s) => return s.write(db, file, &self.values, values),
            Scope::Local(l) => return l.apply(db, &self.values, values),
            Scope::Annotations(a) => {
                for key in diff(&self.values, values) {
                    a.apply(db, key, values.get(key))?;
                }
                return Ok(());
            }
            Scope::Tasks(t, links) => {
                t.apply(db, &self.values, values)?;
                if *links {
                    return Ok(());
                }
                t
            }
            Scope::Mail => {
                let prefs = MailPreferences {
                    threads: serde_json::from_value(
                        values
                            .get("threads")
                            .context("Missing threading setting")?
                            .clone(),
                    )?,
                    compose_headers: serde_json::from_value(
                        values
                            .get("headers")
                            .context("Missing compose headers")?
                            .clone(),
                    )?,
                };
                db.set_state("", MAIL, Some(&serde_json::to_string(&prefs)?))?;
                return Ok(());
            }
        };
        let mut prefs = Prefs::load(db)?;
        let mut defs: Definitions = prefs.definitions();
        let mut views = BTreeMap::new();
        defs.tags.clear();
        defs.folders.clear();
        for (key, value) in values {
            if let Some(id) = key.strip_prefix("tag/") {
                defs.tags
                    .insert(id.to_owned(), serde_json::from_value(value.clone())?);
            } else if let Some(id) = key.strip_prefix("folder/") {
                defs.folders
                    .insert(id.to_owned(), serde_json::from_value(value.clone())?);
            } else if let Some(id) = key.strip_prefix("view/") {
                let v: ViewDefinition = serde_json::from_value(value.clone())?;
                ensure!(v.name == id, "Invalid saved view identity");
                views.insert(id.to_owned(), v);
            }
        }
        defs.saved = defs
            .saved
            .into_iter()
            .filter_map(|v| views.remove(&v.name))
            .collect();
        defs.saved.extend(views.into_values());
        prefs.apply_definitions(defs);
        tasks.apply_order(&mut prefs, &self.values, values)?;
        prefs.save(db)?;
        if diff(&self.values, values).any(|k| {
            k.starts_with("filing/") || k.starts_with("tag-order/") || k.starts_with("view-order/")
        }) {
            db.set_state(
                "",
                crate::tasks::preferences::ORDER_VERSION,
                Some(&uuid::Uuid::new_v4().to_string()),
            )?;
        }
        Ok(())
    }
}

#[test]
fn workflow_follows_provider_identity_and_preserves_device_links() -> Result<()> {
    fn seed(store: &Store, name: &str, user: &str, row: i64) -> Result<(Config, String)> {
        let cfg = toml::from_str(&format!(
            r#"[[account]]
name = "{name}"
mail_enabled = false
tasks_enabled = true
[[account.identity]]
address = "owner@example.org"
[account.imap]
host = "127.0.0.1"
user = "{user}"
[account.auth]
method = "password"
[account.cal]
url = "https://dav.example/"
"#
        ))?;
        let id =
            store.upsert_calendar(name, "https://dav.example/tasks/", "Work", "", false, false)?;
        store.set_calendar_components(id, "VTODO")?;
        store.put_event(id, "task", "v1", "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:one\nSUMMARY:Private subject\nEND:VTODO\nEND:VCALENDAR")?;
        let task =
            calendar::task_items(store, &calendar::visible_calendars(store, &cfg)?)?.remove(0);
        let key = format!("task.workflow.v1.{}", task.id());
        let mut workflow = serde_json::to_value(Workflow::default())?;
        workflow["flagged"] = Value::Bool(name == "first");
        workflow["source"] =
            serde_json::json!({"account": name, "message": "local message", "row": row, "date": 0});
        store.set_state(name, &key, Some(&workflow.to_string()))?;
        Ok((cfg, key))
    }
    let a = crate::headless::Session::new(0)?;
    let b = crate::headless::Session::new(0)?;
    let (cfg, _) = seed(&a.db, "first", "owner", 41)?;
    let (other, key) = seed(&b.db, "second", "OwNeR", 57)?;
    let local = Snapshot::read(&a.db, &cfg, "tasks", false)?;
    assert_eq!(local.values.len(), 1);
    let data = serde_json::to_string(&local.values)?;
    assert!(
        !data.contains("local message")
            && !data.contains("Private subject")
            && !data.contains("owner")
    );
    let peer = Snapshot::read(&b.db, &other, "tasks", false)?;
    assert!(peer.available(local.values.keys().next().unwrap()));
    peer.write(&b.db, &local.values, None)?;
    let workflow: Value = serde_json::from_str(&b.db.state("second", &key)?.unwrap())?;
    assert_eq!(workflow["flagged"], true);
    assert_eq!(workflow["source"]["row"], 57);
    Ok(())
}
