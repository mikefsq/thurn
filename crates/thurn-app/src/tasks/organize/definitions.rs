use super::*;

impl Catalogue {
    pub fn folder_name_available(&self, id: Option<&str>, name: &str) -> bool {
        !name.trim().is_empty()
            && !self.folders.iter().any(|(k, v)| {
                Some(k.as_str()) != id && v.to_lowercase() == name.trim().to_lowercase()
            })
    }

    pub fn tag_name_available(&self, id: Option<&str>, name: &str) -> bool {
        !name.trim().is_empty()
            && !name.contains(',')
            && self
                .find(name.trim())
                .as_deref()
                .is_none_or(|k| Some(k) == id)
    }

    pub fn remove_folder(&mut self, key: &str) {
        self.folders.remove(key);
        self.filing.retain(|_, v| v != key);
    }

    fn parent_allowed(&self, id: &str, destination: &str) -> bool {
        let mut key = destination;
        for _ in 0..=self.tags.len() {
            if key.is_empty() {
                return true;
            }
            if key == id {
                return false;
            }
            let Some(tag) = self.tags.get(key) else {
                return false;
            };
            key = &tag.parent;
        }
        false
    }

    pub fn destinations(&self, id: &str, project: bool) -> Vec<(String, String)> {
        let mut entries = vec![(String::new(), "Top level".into())];
        if project {
            entries.extend(self.folders.clone());
        } else {
            entries.extend(
                self.ordered()
                    .into_iter()
                    .filter(|k| self.parent_allowed(id, k))
                    .map(|key| {
                        let path = self.path(&key);
                        (key, path)
                    }),
            );
        }
        entries
    }

    /// Recheck after a picker has been open. A stale target must never introduce a cycle.
    pub fn place(&mut self, id: &str, project: bool, destination: &str) {
        if project {
            if destination.is_empty() {
                self.filing.remove(id);
            } else if self.folders.contains_key(destination) {
                self.filing.insert(id.into(), destination.into());
            }
        } else if self.parent_allowed(id, destination)
            && let Some(tag) = self.tags.get_mut(id)
        {
            tag.parent = destination.into();
        }
    }
}

impl views::Saved {
    pub fn reorder(&mut self, key: String, ids: Vec<String>) -> bool {
        let visible: HashSet<_> = ids.iter().cloned().collect();
        if visible.len() != ids.len() {
            return false;
        }
        let order = self.orders.entry(key).or_default();
        let mut unique = HashSet::new();
        order.retain(|id| unique.insert(id.clone()));
        let mut new = ids.into_iter();
        for old in order.iter_mut().filter(|id| visible.contains(*id)) {
            if let Some(id) = new.next() {
                *old = id;
            }
        }
        order.extend(new);
        true
    }
}

#[test]
fn changed_hierarchy_cannot_create_a_cycle_or_orphan() {
    let mut c = Catalogue::default();
    let a = c.insert("One", "");
    let b = c.insert("Two", &a);
    c.place(&a, false, &b);
    c.place(&a, false, "gone");
    assert!(c.tags[&a].parent.is_empty());
    assert!(!c.destinations(&a, false).iter().any(|(id, _)| id == &b));
    assert!(!c.tag_name_available(None, " one "));
    c.folders.insert("f".into(), "Work".into());
    c.place("project", true, "f");
    c.remove_folder("f");
    assert!(c.filing.is_empty());
}
