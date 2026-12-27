//! Shared definitions and local window state have separate persistence keys.
//! Numeric task and calendar IDs are local to this database, even for DAV tasks.
use super::{
    PREFS, Prefs,
    organize::Tag,
    views::{Group, Saved},
};
use crate::store::Store;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

pub(crate) const ORDER_VERSION: &str = "tasks.order.revision";

pub const DEFINITIONS: &str = "tasks.definitions.v1";

#[derive(Clone, Serialize, Deserialize)]
pub struct Definitions {
    pub(crate) tags: BTreeMap<String, TagDefinition>,
    pub(crate) folders: BTreeMap<String, String>,
    pub(crate) saved: Vec<ViewDefinition>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct TagDefinition {
    name: String,
    parent: String,
    dropped: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ViewDefinition {
    pub(crate) name: String,
    pub(crate) scope: String,
    query: String,
    sort: u32,
    group: u32,
    rules: Group,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Device {
    // Flatten so the pre-split window record can be read directly.
    #[serde(flatten)]
    window: Prefs,
    tag_order: BTreeMap<String, Vec<String>>,
    view_order: BTreeMap<String, HashMap<String, Vec<String>>>,
}

impl Prefs {
    /// Filing and ordering use separate portable records. Exclude window preferences.
    pub fn definitions(&self) -> Definitions {
        Definitions {
            tags: self
                .organize
                .tags
                .iter()
                .map(|(id, t)| {
                    (
                        id.clone(),
                        TagDefinition {
                            name: t.name.clone(),
                            parent: t.parent.clone(),
                            dropped: t.dropped,
                        },
                    )
                })
                .collect(),
            folders: self.organize.folders.clone(),
            saved: self
                .saved
                .iter()
                .map(|v| ViewDefinition {
                    name: v.name.clone(),
                    scope: v.scope.clone(),
                    query: v.query.clone(),
                    sort: v.sort,
                    group: v.group,
                    rules: v.rules.clone(),
                })
                .collect(),
        }
    }

    pub fn apply_definitions(&mut self, definitions: Definitions) {
        let cat = &mut self.organize;
        let mut old = std::mem::take(&mut cat.tags);
        cat.tags = definitions
            .tags
            .into_iter()
            .map(|(key, t)| {
                let order = old.remove(&key).map(|tag| tag.order).unwrap_or_default();
                (
                    key,
                    Tag {
                        name: t.name,
                        parent: t.parent,
                        dropped: t.dropped,
                        order,
                    },
                )
            })
            .collect();
        cat.folders = definitions.folders;
        cat.filing
            .retain(|_, folder| cat.folders.contains_key(folder));
        cat.selected.retain(|key| cat.tags.contains_key(key));
        // Saved views are named. Reordering definitions must not shuffle local rows.
        let mut orders: HashMap<_, _> = self.saved.drain(..).map(|v| (v.name, v.orders)).collect();
        self.saved = definitions
            .saved
            .into_iter()
            .map(|v| Saved {
                orders: orders.remove(&v.name).unwrap_or_default(),
                name: v.name,
                scope: v.scope,
                query: v.query,
                sort: v.sort,
                group: v.group,
                rules: v.rules,
            })
            .collect();
    }

    pub fn load(store: &Store) -> Result<Self> {
        // Before the split, the window record contained the complete preferences.
        let order_version = store.state("", ORDER_VERSION)?;
        let mut device: Device = store
            .state("", PREFS)?
            .map(|text| serde_json::from_str(&text))
            .transpose()
            .context("Cannot read task window settings")?
            .unwrap_or_default();
        let p = &mut device.window;
        p.order_at_load.replace(order_version);
        if let Some(text) = store.state("", DEFINITIONS)? {
            p.definitions_at_load.replace(Some(text.clone()));
            p.apply_definitions(
                serde_json::from_str(&text).context("Cannot read task definitions")?,
            );
            for (id, tag) in &mut p.organize.tags {
                if let Some(order) = device.tag_order.remove(id) {
                    tag.order = order;
                }
            }
            for view in &mut p.saved {
                if let Some(order) = device.view_order.remove(&view.name) {
                    view.orders = order;
                }
            }
        }
        if p.view.is_empty() {
            p.view = "All Tasks".into();
        }
        Ok(device.window)
    }

    pub fn refresh_definitions(&mut self, store: &Store) -> Result<()> {
        if store.state("", ORDER_VERSION)? != *self.order_at_load.borrow() {
            let latest = Self::load(store)?;
            self.apply_definitions(latest.definitions());
            self.definitions_at_load = latest.definitions_at_load;
            self.order_at_load = latest.order_at_load;
            self.organize.filing = latest.organize.filing;
            self.organize.tags = latest.organize.tags;
            self.saved = latest.saved;
        } else if let Some(text) = store.state("", DEFINITIONS)?
            && self.definitions_at_load.get_mut().as_ref() != Some(&text)
        {
            self.apply_definitions(serde_json::from_str(&text)?);
            self.definitions_at_load.replace(Some(text));
        }
        Ok(())
    }

    pub fn save(&self, store: &Store) -> Result<()> {
        let shared = serde_json::to_string(&self.definitions())?;
        let mut device = Device {
            window: self.clone(),
            ..Default::default()
        };
        let catalog = &mut device.window.organize;
        catalog.folders.clear();
        for (id, tag) in std::mem::take(&mut catalog.tags) {
            if !tag.order.is_empty() {
                device.tag_order.insert(id, tag.order);
            }
        }
        for view in device.window.saved.drain(..) {
            if !view.orders.is_empty() {
                device.view_order.insert(view.name, view.orders);
            }
        }
        let local = serde_json::to_string(&device)?;
        let mut baseline = self.definitions_at_load.borrow_mut();
        let edited = baseline.as_ref() != Some(&shared);
        store.transaction(|db| {
            anyhow::ensure!(
                db.state("", ORDER_VERSION)? == *self.order_at_load.borrow(),
                "Task order changed. Refresh and try again."
            );
            if edited {
                let current = db.state("", DEFINITIONS)?;
                if current.as_ref() != Some(&shared) {
                    anyhow::ensure!(
                        current == *baseline,
                        "Task definitions changed in another window. Refresh and try again."
                    );
                    db.set_state("", DEFINITIONS, Some(&shared))?;
                    db.set_state(
                        "",
                        "private.changed.tasks",
                        Some(&uuid::Uuid::new_v4().to_string()),
                    )?;
                }
            }
            db.set_state("", PREFS, Some(&local))
        })?;
        if edited {
            *baseline = Some(shared);
        }
        Ok(())
    }
}

#[test]
fn legacy_window_migrates_without_exporting_device_ids() -> Result<()> {
    let session = crate::headless::Session::new(0)?;
    let db = &session.db;
    let mut old = Prefs {
        width: 1172,
        ..Default::default()
    };
    old.organize.tags.insert(
        "tag".into(),
        Tag {
            name: "Hardware".into(),
            order: vec!["row-17".into()],
            ..Default::default()
        },
    );
    old.organize.folders.insert("folder".into(), "Home".into());
    old.organize.filing.insert("row-17".into(), "folder".into());
    old.exclude_all.insert("source-id".into());
    let mut view = Saved {
        name: "Work".into(),
        query: "has:mail".into(),
        ..Default::default()
    };
    view.orders.insert("local".into(), vec!["row-17".into()]);
    old.saved.push(view);
    db.set_state("", PREFS, Some(&serde_json::to_string(&old)?))?;
    let p = Prefs::load(db)?;
    p.save(db)?;
    let text = db.state("", DEFINITIONS)?.unwrap();
    assert!(text.contains("Hardware") && text.contains("has:mail"));
    assert!(!text.contains("width") && !text.contains("row-17") && !text.contains("source-id"));
    assert!(!db.state("", PREFS)?.unwrap().contains("has:mail"));
    let reopened = Prefs::load(db)?;
    assert_eq!(reopened.width, 1172);
    assert!(reopened.saved == old.saved);
    assert_eq!(reopened.organize.tags["tag"].order, ["row-17"]);
    assert_eq!(reopened.organize.filing, old.organize.filing);
    let mut other = Prefs {
        width: 800,
        ..Default::default()
    };
    other.apply_definitions(serde_json::from_str(&text)?);
    assert_eq!(other.width, 800);
    assert!(other.organize.tags["tag"].order.is_empty());
    assert!(other.saved[0].orders.is_empty());
    Ok(())
}
