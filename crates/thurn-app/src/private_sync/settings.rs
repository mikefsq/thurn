//! Only typed, explicitly selected preferences may cross the profile boundary.
use super::{Records, relationships::Collections};
use crate::{
    calendar::{self, CollectionKind},
    config::{self, Config, edit::ConfigEdit},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use toml_edit::{DocumentMut, Item};

pub(super) type File = (ConfigEdit, DocumentMut);

pub(super) enum Settings {
    Preferences,
    Subscriptions,
    Calendar(Collections, Vec<&'static str>),
    Visibility(Collections),
}

fn item<T: Serialize>(out: &mut Records, kind: &str, id: &str, value: &T) -> Result<()> {
    ensure!(
        out.insert(format!("{kind}/{id}"), serde_json::to_value(value)?)
            .is_none(),
        "Duplicate {kind} in private sync"
    );
    Ok(())
}

const DEFAULTS: [(&str, CollectionKind); 2] = [
    ("default_calendar", CollectionKind::Events),
    ("default_task_list", CollectionKind::Tasks),
];
const NUMBERS: [&str; 4] = ["day_start", "day_end", "default_minutes", "default_alert"];

impl Settings {
    pub fn read(area: &str, db: &Store, cfg: &Config, out: &mut Records) -> Result<Self> {
        match area {
            "preferences" => {
                for t in &cfg.tags {
                    item(out, "tag", &t.keyword(), t)?;
                }
                for s in &cfg.signatures {
                    item(out, "signature", &s.name, s)?;
                }
                for q in &cfg.searches {
                    item(out, "search", &q.name, q)?;
                }
                for folder in &cfg.search_folders {
                    item(out, "folder", folder, &true)?;
                }
                Ok(Self::Preferences)
            }
            "subscriptions" => {
                for s in &cfg.subscriptions {
                    item(out, "subscription", &s.name, s)?;
                }
                Ok(Self::Subscriptions)
            }
            "visibility" => {
                let lists = Collections::new(db, cfg, true)?;
                for (id, c) in &lists.by_id {
                    out.insert(id.clone(), c.visible.into());
                }
                Ok(Self::Visibility(lists))
            }
            "calendar" => {
                let lists = Collections::new(db, cfg, true)?;
                let p = &cfg.calendar;
                for (key, v) in NUMBERS.into_iter().zip([
                    p.day_start.map(i64::from),
                    p.day_end.map(i64::from),
                    p.default_minutes,
                    p.default_alert,
                ]) {
                    if let Some(v) = v {
                        out.insert(key.into(), v.into());
                    }
                }
                let mut unavailable = Vec::new();
                let all = calendar::visible_calendars(db, cfg)?;
                for ((key, kind), pref) in DEFAULTS
                    .into_iter()
                    .zip([&p.default_calendar, &p.default_task_list])
                {
                    if pref.is_some() {
                        if let Some(id) = kind
                            .destination(cfg, &all)
                            .ok()
                            .and_then(|c| lists.portable.get(&c.id))
                        {
                            out.insert(key.into(), id.clone().into());
                        } else {
                            unavailable.push(key);
                        }
                    }
                }
                Ok(Self::Calendar(lists, unavailable))
            }
            _ => anyhow::bail!("Unknown private sync area"),
        }
    }

    pub fn available(&self, k: &str) -> bool {
        match self {
            Self::Preferences => ["tag/", "signature/", "search/", "folder/"]
                .iter()
                .any(|s| k.starts_with(s)),
            Self::Subscriptions => k.starts_with("subscription/"),
            Self::Visibility(lists) => lists.by_id.contains_key(k),
            Self::Calendar(_, skip) => {
                NUMBERS.contains(&k)
                    || (DEFAULTS.iter().any(|(name, _)| *name == k) && !skip.contains(&k))
            }
        }
    }

    pub fn ready(&self, k: &str, v: Option<&Value>) -> bool {
        if let Self::Calendar(lists, _) = self
            && let Some((_, kind)) = DEFAULTS.iter().find(|(key, _)| *key == k)
            && let Some(v) = v
        {
            return v
                .as_str()
                .and_then(|id| lists.by_id.get(id))
                .is_some_and(|c| kind.writable(c));
        }
        true
    }

    pub fn write(
        &self,
        db: &Store,
        file: Option<File>,
        before: &Records,
        after: &Records,
    ) -> Result<()> {
        if let Self::Visibility(lists) = self {
            for (id, v) in after {
                if before.get(id) != Some(v) {
                    db.set_calendar_visible(
                        lists.by_id[id].id,
                        serde_json::from_value(v.clone())?,
                    )?;
                }
            }
            return Ok(());
        }
        let (file, mut doc) = file.context("Missing configuration lock")?;
        match self {
            Self::Calendar(lists, _) => {
                let section = doc
                    .entry("calendar")
                    .or_insert_with(toml_edit::table)
                    .as_table_like_mut()
                    .context("Invalid calendar settings")?;
                for key in NUMBERS.into_iter().chain(DEFAULTS.map(|(name, _)| name)) {
                    if before.get(key) == after.get(key) {
                        continue;
                    }
                    if let Some(v) = after.get(key) {
                        let field = if NUMBERS.contains(&key) {
                            toml_edit::value(v.as_i64().context("Invalid calendar preference")?)
                        } else {
                            toml_edit::value(
                                lists.by_id[v.as_str().context("Invalid calendar reference")?]
                                    .preference_key(),
                            )
                        };
                        section.insert(key, field);
                    } else {
                        section.remove(key);
                    }
                }
            }
            Self::Preferences => {
                replace(&mut doc, "tag", before, after, |t: &config::Tag| {
                    t.keyword()
                })?;
                replace(
                    &mut doc,
                    "search",
                    before,
                    after,
                    |s: &config::SavedSearch| s.name.clone(),
                )?;
                replace(
                    &mut doc,
                    "signature",
                    before,
                    after,
                    |s: &config::Signature| s.name.clone(),
                )?;
                if changed("folder/", before, after) {
                    let mut folders = toml_edit::Array::new();
                    for name in after.keys().filter_map(|k| k.strip_prefix("folder/")) {
                        folders.push(name);
                    }
                    doc["search_folders"] = toml_edit::value(folders);
                }
            }
            Self::Subscriptions => replace(
                &mut doc,
                "subscription",
                before,
                after,
                |s: &config::Subscription| s.name.clone(),
            )?,
            Self::Visibility(_) => unreachable!(),
        }
        file.save(&doc.to_string())?;
        Ok(())
    }
}

fn changed(prefix: &str, a: &Records, b: &Records) -> bool {
    a.keys()
        .chain(b.keys())
        .any(|k| k.starts_with(prefix) && a.get(k) != b.get(k))
}

fn replace<T: DeserializeOwned + Serialize>(
    doc: &mut DocumentMut,
    kind: &str,
    before: &Records,
    after: &Records,
    id: impl Fn(&T) -> String,
) -> Result<()> {
    let prefix = format!("{kind}/");
    if !changed(&prefix, before, after) {
        return Ok(());
    }
    let mut tables = toml_edit::ArrayOfTables::new();
    for (k, v) in after {
        if let Some(name) = k.strip_prefix(&prefix) {
            let entry: T = serde_json::from_value(v.clone())?;
            ensure!(id(&entry) == name, "Invalid {kind} identity");
            tables.push(
                toml::to_string(&entry)?
                    .parse::<DocumentMut>()?
                    .into_table(),
            );
        }
    }
    if tables.is_empty() {
        // An absent tag array reinstates the five built-ins.
        if kind == "tag" {
            doc[kind] = toml_edit::value(toml_edit::Array::new());
        } else {
            doc.remove(kind);
        }
    } else {
        doc[kind] = Item::ArrayOfTables(tables);
    }
    Ok(())
}
