// A view is a local projection. Never write its grouping or order to a task.
use super::*;
use std::collections::{BTreeMap, HashMap};

pub const GROUPS: [&str; 6] = ["No grouping", "Project", "Tag", "Deadline", "Task list", "Task outline"];

pub(crate) fn outline_group() -> u32 {
    5
}

pub const MODES: [&str; 3] = ["All of", "Any of", "None of"];

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    // Keep these first four fields in order. serde also reads the original
    // [name, scope, query, sort] array as a struct sequence.
    pub name: String,
    pub scope: String,
    pub query: String,
    pub sort: u32,
    #[serde(default = "outline_group")]
    pub group: u32,
    #[serde(default)]
    pub rules: Group,
    #[serde(default)]
    pub orders: HashMap<String, Vec<String>>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub mode: u32,
    pub children: Vec<Rule>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum Rule {
    Term(String),
    Group(Group),
}

impl Group {
    pub fn at(&mut self, path: &[usize]) -> &mut Self {
        let mut g = self;
        for &i in path {
            let Rule::Group(child) = &mut g.children[i] else {
                unreachable!()
            };
            g = child;
        }
        g
    }
    pub fn rename(&mut self, old: &str, new: &str) {
        for child in &mut self.children {
            match child {
                Rule::Term(s) => *s = organize::rename_terms(s, old, new),
                Rule::Group(g) => g.rename(old, new),
            }
        }
    }
    pub fn valid(&self) -> bool {
        self.children.iter().all(|r| match r {
            Rule::Term(s) => !search::terms(s).is_empty(),
            Rule::Group(g) => !g.children.is_empty() && g.valid(),
        })
    }
    pub fn compile(&self) -> Compiled {
        Compiled::Group(
            self.mode,
            self.children
                .iter()
                .map(|r| match r {
                    Rule::Term(s) => Compiled::Term(search::terms(&s.to_lowercase())),
                    Rule::Group(g) => g.compile(),
                })
                .collect(),
        )
    }
}

pub enum Compiled {
    Group(u32, Vec<Compiled>),
    Term(Vec<String>),
}

impl Compiled {
    pub fn matches(&self, m: &Model, i: usize, day: Date) -> bool {
        match self {
            Self::Term(words) => search::matches(m, i, words, day),
            Self::Group(mode, rules) => {
                let hit = |r: &Compiled| r.matches(m, i, day);
                rules.is_empty()
                    || match mode {
                        1 => rules.iter().any(hit),
                        2 => !rules.iter().any(hit),
                        _ => rules.iter().all(hit),
                    }
            }
        }
    }
}

impl Saved {
    pub fn filtered(&self) -> bool {
        !self.rules.children.is_empty()
    }
    pub fn outline(&self) -> bool {
        self.group == outline_group()
    }
    pub(crate) fn rename_tag(&mut self, old: &str, new: &str) {
        self.query = organize::rename_terms(&self.query, old, new);
        self.rules.rename(old, new);
    }
    pub fn available(&self, m: &Model, p: &Prefs) -> bool {
        let v = &self.scope;
        VIEWS.contains(&v.as_str())
            || planner::range(v).is_some()
            || m.project(v).is_some()
            || p.organize.folder_label(v).is_some()
            || v.strip_prefix("tag:").is_some_and(|s| p.organize.find(s).is_some())
            || m.lists.iter().any(|l| l.task_list_id().id.to_string() == *v)
    }
    pub fn hits(&self, m: &Model, p: &Prefs, day: Date, query: &str) -> Vec<(usize, bool)> {
        if !self.available(m, p) {
            return vec![];
        }
        let rules = self.rules.compile();
        let scope = outline::scope(m, &self.scope, p, day, query);
        (0..m.items.len())
            .filter(|&i| scope(i) && rules.matches(m, i, day))
            .map(|i| (i, true))
            .collect()
    }
    pub fn groups(&self, m: &Model, p: &Prefs, shown: &[(usize, bool)], sort: u32) -> Vec<(String, String, Vec<usize>)> {
        let mut groups = BTreeMap::<String, (String, Vec<usize>)>::new();
        for &(i, _) in shown {
            let r = &m.items[i];
            let mut add = |key: String, title: String| {
                let ids = &mut groups.entry(key).or_insert_with(|| (title, vec![])).1;
                if ids.last() != Some(&i) {
                    ids.push(i);
                }
            };
            match self.group {
                1 => {
                    if let Some(j) = m.project_of(i) {
                        add(m.items[j].id(), m.path(j))
                    } else {
                        add("-".into(), "No project".into())
                    }
                }
                2 => {
                    if r.task.categories.is_empty() {
                        add("-".into(), "Untagged".into())
                    } else {
                        for name in &r.task.categories {
                            if let Some(key) = p.organize.find(name) {
                                add(key.clone(), p.organize.path(&key))
                            } else {
                                add(name.to_lowercase(), name.clone());
                            }
                        }
                    }
                }
                3 => {
                    if let Some(d) = m.context[i].dates.due() {
                        add(d.date().to_string(), d.date().strftime("%a, %b %-d, %Y").to_string())
                    } else {
                        add("z".into(), "No deadline".into())
                    }
                }
                4 => add(
                    r.task.binding.list.id.to_string(),
                    m.labels[m.index(r.task.calendar)].clone(),
                ),
                _ => add(String::new(), String::new()),
            }
        }
        let mut out = vec![];
        for (key, (title, mut ids)) in groups {
            let key = if self.group == 0 {
                String::new()
            } else {
                format!("{}:{key}", self.group)
            };
            match sort {
                1 => ids.sort_by_key(|&i| m.context[i].dates.due().map_or(i64::MAX, |d| d.instant.as_second())),
                2 => ids.sort_by_key(|&i| match m.items[i].task.priority {
                    0 => 10,
                    p => p,
                }),
                _ => {
                    if let Some(order) = self.orders.get(&key) {
                        let rank: HashMap<_, _> = order.iter().enumerate().map(|(n, id)| (id, n)).collect();
                        ids.sort_by_cached_key(|&i| rank.get(&m.items[i].id()).copied().unwrap_or(usize::MAX));
                    }
                }
            }
            out.push((key, title, ids));
        }
        if self.group != 3 {
            out.sort_by_cached_key(|(_, title, _)| title.to_lowercase());
        }
        out
    }
}

#[cfg(feature = "test-support")]
impl From<(String, String, String, u32)> for Saved {
    fn from((name, scope, query, sort): (String, String, String, u32)) -> Self {
        Self {
            name,
            scope,
            query,
            sort,
            group: outline_group(),
            ..Self::default()
        }
    }
}

#[test]
fn old_views_keep_their_source() {
    let saved: Saved = serde_json::from_str(r#"["Mail","Inbox","has:mail",1]"#).unwrap();
    assert_eq!(saved.scope, "Inbox");
    assert_eq!(saved.sort, 1);
    assert!(saved.outline());
    assert!(saved.orders.is_empty() && saved.rules.children.is_empty());
}
