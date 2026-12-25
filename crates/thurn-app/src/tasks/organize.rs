use super::*;
mod definitions;
use std::collections::{BTreeMap, HashMap};

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Catalogue {
    pub tags: BTreeMap<String, Tag>,
    pub folders: BTreeMap<String, String>,
    pub filing: HashMap<String, String>,
    pub projects: HashSet<String>,
    pub selected: HashSet<String>,
    pub all: bool,
    pub retired: bool,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Tag {
    pub name: String,
    pub parent: String,
    pub dropped: bool,
    pub order: Vec<String>,
}

pub struct TagUndo {
    pub key: String,
    pub before: Tag,
    pub after: Option<String>,
    pub children: Vec<String>,
}

pub fn has(r: &TaskItem, name: &str) -> bool {
    r.task
        .categories
        .iter()
        .any(|s| s.to_lowercase() == name.to_lowercase())
}

impl Model {
    pub fn project_of(&self, i: usize) -> Option<usize> {
        std::iter::successors(Some(i), |&j| self.context[j].parent).find(|&j| self.items[j].workflow.project)
    }
    pub fn path(&self, i: usize) -> String {
        let mut path = std::iter::successors(Some(i), |&j| self.context[j].parent)
            .map(|j| self.items[j].task.summary.as_str())
            .collect::<Vec<_>>();
        path.push(&self.labels[self.index(self.items[i].task.calendar)]);
        path.reverse();
        path.join(" › ")
    }
}

impl Catalogue {
    pub fn import(&mut self, m: &Model) {
        let mut known: HashSet<_> = self.tags.values().map(|t| t.name.to_lowercase()).collect();
        for name in m.items.iter().flat_map(|r| &r.task.categories) {
            if !name.is_empty() && known.insert(name.to_lowercase()) {
                self.insert(name, "");
            }
        }
    }
    pub fn insert(&mut self, name: &str, parent: &str) -> String {
        let key = thurn_base::ids::new_uid();
        self.tags.insert(
            key.clone(),
            Tag {
                name: name.into(),
                parent: parent.into(),
                ..Default::default()
            },
        );
        key
    }
    pub fn find(&self, name: &str) -> Option<String> {
        self.tags
            .iter()
            .find(|(_, t)| t.name.to_lowercase() == name.to_lowercase())
            .map(|(id, _)| id.clone())
    }
    pub fn path(&self, id: &str) -> String {
        let mut names = vec![];
        let mut next = self.tags.get(id);
        while let Some(tag) = next {
            if names.len() >= self.tags.len() {
                break;
            }
            names.push(tag.name.as_str());
            next = self.tags.get(&tag.parent);
        }
        names.reverse();
        names.join(" › ")
    }
    pub fn ordered(&self) -> Vec<String> {
        let mut ids: Vec<_> = self
            .tags
            .iter()
            .filter(|(_, t)| !t.dropped || self.retired)
            .map(|(k, _)| k.clone())
            .collect();
        ids.sort_by_cached_key(|id| self.path(id).to_lowercase());
        ids
    }
    pub(crate) fn includes_project(&self, id: &str, view: &str) -> bool {
        if let Some(folder) = view.strip_prefix("folder:") {
            return self.filing.get(id).is_some_and(|f| f == folder);
        }
        self.projects.is_empty() || self.projects.contains(id)
    }
    pub fn folder_label(&self, view: &str) -> Option<String> {
        self.folders.get(view.strip_prefix("folder:")?).cloned()
    }
    pub(crate) fn includes_task(&self, r: &TaskItem) -> bool {
        if self.selected.is_empty() && (self.retired || !self.tags.values().any(|t| t.dropped)) {
            return !r.task.categories.is_empty();
        }
        let mut tags = self.tags.iter().filter(|(id, t)| {
            (!t.dropped || self.retired) && (self.selected.is_empty() || self.selected.contains(*id))
        });
        if self.all && !self.selected.is_empty() {
            tags.clone().next().is_some() && tags.all(|(_, t)| has(r, &t.name))
        } else {
            tags.any(|(_, t)| has(r, &t.name))
        }
    }
    pub fn sort(&self, key: &str, m: &Model, rows: &mut [(usize, bool)]) {
        if let Some(t) = self.tags.get(key)
            && !t.order.is_empty()
        {
            let rank: HashMap<_, _> = t.order.iter().enumerate().map(|(n, id)| (id, n)).collect();
            rows.sort_by_cached_key(|(i, _)| rank.get(&m.items[*i].id()).copied().unwrap_or(usize::MAX));
        }
    }
}

pub fn rename_terms(query: &str, old: &str, new: &str) -> String {
    let mut changed = false;
    let words = search::terms(query)
        .into_iter()
        .map(|s| {
            if s.trim_start_matches('-').to_lowercase() == format!("tag:{}", old.to_lowercase()) {
                changed = true;
                search::term(if s.starts_with('-') { "-tag" } else { "tag" }, new)
            } else {
                search::term("", &s)[1..].to_owned()
            }
        })
        .collect::<Vec<_>>();
    if changed { words.join(" ") } else { query.to_owned() }
}

pub type Edits = BTreeMap<String, bool>;

pub fn apply(tags: &mut Vec<String>, edits: &Edits) {
    for (tag, add) in edits {
        let same = |s: &String| s.to_lowercase() == tag.to_lowercase();
        if *add {
            if !tags.iter().any(same) {
                tags.push(tag.clone())
            }
        } else {
            tags.retain(|s| !same(s));
        }
    }
}

pub enum Restored {
    /// The tag still has this new name. Finish the rename back.
    Renamed(String),
    Recreated,
    Unchanged,
}

impl Catalogue {
    /// What Undo needs to restore a tag that is about to change.
    pub fn tag_undo(&self, key: &str, after: Option<String>) -> Option<TagUndo> {
        Some(TagUndo {
            key: key.to_owned(),
            before: self.tags.get(key)?.clone(),
            after,
            children: self
                .tags
                .iter()
                .filter(|(_, t)| t.parent == key)
                .map(|(id, _)| id.clone())
                .collect(),
        })
    }
    pub fn restore_tag(&mut self, d: &TagUndo) -> Restored {
        // A later local edit can reuse the old name. Never overwrite it.
        if self.find(&d.before.name).is_some_and(|k| k != d.key) {
            return Restored::Unchanged;
        }
        if let Some(new) = &d.after {
            return if self.tags.get(&d.key).is_some_and(|tag| tag.name == *new) {
                Restored::Renamed(new.clone())
            } else {
                Restored::Unchanged
            };
        }
        self.tags.insert(d.key.clone(), d.before.clone());
        for k in &d.children {
            if let Some(t) = self.tags.get_mut(k)
                && t.parent == d.before.parent
            {
                t.parent = d.key.clone();
            }
        }
        Restored::Recreated
    }
}

impl Model {
    /// Edits that rename a tag, or remove it, on these lists. True if a list
    /// outside them also uses the tag.
    pub fn tag_actions(&self, old: &str, new: Option<&str>, lists: &HashSet<i64>) -> (Vec<TaskAction>, bool) {
        let mut actions = vec![];
        let mut partial = false;
        for r in &self.items {
            if !has(r, old) {
                continue;
            }
            if !lists.contains(&r.task.calendar) {
                partial = true;
                continue;
            }
            let tags = r
                .task
                .categories
                .iter()
                .filter_map(|s| {
                    if s.to_lowercase() == old.to_lowercase() {
                        new.map(str::to_owned)
                    } else {
                        Some(s.clone())
                    }
                })
                .collect();
            actions.push(TaskAction::Edit(
                Box::new(r.clone()),
                TaskEdit {
                    categories: Some(tags),
                    ..Default::default()
                },
                r.workflow.clone(),
            ));
        }
        (actions, partial)
    }
}

impl Prefs {
    /// Rename or remove a tag definition, and follow it in the current and saved views.
    pub fn finish_tag(&mut self, key: &str, old: &str, new: Option<&str>) {
        let cat = &mut self.organize;
        if let Some(name) = new {
            if let Some(t) = cat.tags.get_mut(key) {
                t.name = name.to_owned();
            }
        } else {
            cat.selected.remove(key);
            if let Some(t) = cat.tags.remove(key) {
                for child in cat.tags.values_mut().filter(|c| c.parent == key) {
                    child.parent = t.parent.clone();
                }
            }
        }
        let dest = new.map_or_else(|| "Tags".into(), |n| format!("tag:{n}"));
        let target = format!("tag:{old}");
        if self.view == target {
            self.view = dest.clone();
        }
        for saved in &mut self.saved {
            if saved.scope == target && new.is_some() {
                saved.scope = dest.clone();
            }
            if let Some(n) = new {
                saved.rename_tag(old, n);
            }
        }
    }
}

#[test]
fn removed_tag_returns_with_its_children_unless_the_name_was_reused() {
    let mut p = Prefs { view: "tag:Home".into(), ..Default::default() };
    let home = p.organize.insert("Home", "");
    let garden = p.organize.insert("Garden", &home);
    p.saved.push(views::Saved { query: "tag:Home".into(), ..Default::default() });

    let undo = p.organize.tag_undo(&home, Some("House".into())).unwrap();
    p.finish_tag(&home, "Home", Some("House"));
    assert_eq!((p.view.as_str(), p.saved[0].query.as_str()), ("tag:House", "tag:House"));
    assert!(matches!(p.organize.restore_tag(&undo), Restored::Renamed(n) if n == "House"));
    p.finish_tag(&home, "House", Some("Home"));

    let undo = p.organize.tag_undo(&home, None).unwrap();
    p.finish_tag(&home, "Home", None);
    assert_eq!(p.view, "Tags");
    assert_eq!(p.organize.tags[&garden].parent, "");
    assert!(matches!(p.organize.restore_tag(&undo), Restored::Recreated));
    assert_eq!(p.organize.path(&garden), "Home › Garden");

    p.finish_tag(&home, "Home", None);
    p.organize.insert("Home", "");
    assert!(matches!(p.organize.restore_tag(&undo), Restored::Unchanged));
}

/// All lists affected by a tag rename, including completed and read-only tasks.
/// Across several lists the user must choose where to apply the change.
pub struct TagScope {
    pub list: usize,
    pub count: usize,
    pub writable: bool,
    pub selected: bool,
}
impl Model {
    pub fn tag_scopes(&self, tag: &str) -> Vec<TagScope> {
        let mut by_list = BTreeMap::new();
        for row in self.items.iter().filter(|row| has(row, tag)) {
            let list = self.index(row.task.calendar);
            let c = &self.lists[list];
            let scope = by_list.entry(list).or_insert_with(|| TagScope {
                list, count: 0, writable: c.task_capabilities().is_some_and(|a| a.categories), selected: false,
            });
            scope.count += 1;
            scope.writable &= row.task.check_edit(c).is_ok();
        }
        if by_list.len() == 1 && let Some(scope) = by_list.values_mut().next() {
            scope.selected = scope.writable;
        }
        by_list.into_values().collect()
    }
}
