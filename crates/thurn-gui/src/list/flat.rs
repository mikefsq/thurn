use super::*;

impl MessageList {
    pub(super) fn sort_roots(&self) {
        let names = self.mailboxes.borrow();
        let sort = self.sort.get();
        self.lines().reorder(|v| match sort {
            Some((key, asc)) => v.sort_by(|a, b| {
                let o = compare(key, a, b, &names);
                if asc { o } else { o.reverse() }
            }),
            None => v.sort_by_key(|a| std::cmp::Reverse(a.date)),
        });
    }

    pub(super) fn sorted_position(&self, item: &Item) -> usize {
        let names = self.mailboxes.borrow();
        let (key, asc) = self.sort.get().unwrap_or((SortKey::Date, false));
        // Keep replies attached to their parent when reordering thread summaries.
        let model = self.lines();
        let lines = model.lines();
        let mut p = lines.partition_point(|x| {
            let o = compare(key, x, item, &names);
            x.depth > 0 || (if asc { o } else { o.reverse() }) != std::cmp::Ordering::Greater
        });
        while lines.get(p).is_some_and(|x| x.depth > 0) {
            p += 1;
        }
        p
    }
}

impl MessageList {
    /// Refresh the thread summary after a member changes.
    pub(super) fn refresh_root(&self, root: i64, row: Option<Row>) {
        let Some(p) = self.lines().line_of(root) else { return };
        let Some(mut item) = self.lines().line(p) else { return };
        if let Some(r) = row {
            item.row = r;
        }
        let kids = self.lines().kids().get(&root).cloned().unwrap_or_default();
        if kids.is_empty() {
            item.count = 1;
            item.date = item.row.date;
            item.thread_unread = false;
            item.open = false;
        } else {
            summarize(&mut item, &kids);
        }
        self.lines().replace(p, item);
    }

    /// Update or remove a reply and its visible row if the thread is expanded.
    pub(super) fn set_reply(&self, root: i64, idx: usize, row: Option<Row>) {
        let line = match self.lines().place(root) {
            Some(model::Place::Root(p)) if self.lines().line(p).is_some_and(|i| i.open) => Some(p + 1 + idx),
            _ => None,
        };
        let changed = {
            let model = self.lines();
            let mut kids = model.kids_mut();
            let Some(v) = kids.get_mut(&root) else { return };
            match row {
                Some(r) => {
                    v[idx].row = r;
                    Some(v[idx].clone())
                }
                None => {
                    v.remove(idx);
                    if v.is_empty() {
                        kids.remove(&root);
                    }
                    None
                }
            }
        };
        if let Some(l) = line {
            match changed {
                Some(it) => self.lines().replace(l, it),
                None => self.lines().remove(l),
            }
        }
    }

    pub(crate) fn refresh_paged(&self, seq: i64) -> anyhow::Result<Option<i64>> {
        // GTK shifts selections outside the splice automatically. A thread
        // that gained a reply can have a new representative inside the splice.
        let keep = (self.selection.selection().size() <= 128).then(|| self.selected_items());
        let model = self.lines();
        let (offset, height) = self.view.vadjustment()
            .filter(|a| a.value() > 0.0 && a.upper() > 0.0 && model.len() > 0)
            .map_or((0.0, 1.0), |a| (a.value(), a.upper() / model.len() as f64));
        let top = (offset / height) as u32;
        let Some((next, anchor)) = model.refresh_paged(seq, top)? else { return Ok(None) };
        if let Some(keep) = keep && self.selection.selection().size() < keep.len() as u64 {
            for item in keep {
                if let Some(pos) = self.line_for(item.row.id, true) {
                    self.selection.select_item(pos, false);
                }
            }
        }
        if offset > 0.0 && let Some(id) = anchor {
            let pos = match model.place(id) {
                Some(model::Place::Reply(root, _, None)) => model.line_of(root).map(|p| p as u32),
                _ => self.line_for(id, false),
            };
            self.restore_scroll(&model, offset + (pos.unwrap_or(top) as f64 - top as f64) * height);
        }
        Ok(Some(next))
    }

    pub(crate) fn unhide(&self, ids: &[i64]) -> bool {
        self.is_paged() && self.lines().visibility(ids, false).unwrap_or(false)
    }

    /// Apply small-list updates or an optimistic removal before a move completes.
    pub fn apply(&self, rows: Vec<Row>, gone: &[i64], threaded: bool) -> bool {
        if self.is_paged() {
            return rows.is_empty() && (gone.is_empty() || self.lines().visibility(gone, true)
                .inspect_err(|e| log::warn!("Updating message positions: {e:#}")).unwrap_or(false));
        }
        let in_thread = |id: i64| self.lines().kids().values().any(|v| v.iter().any(|k| k.row.id == id));
        let mut new = vec![];
        for row in rows {
            if self.lines().place(row.id).is_none() {
                new.push(row);
                continue;
            }
            // A changed parent reference requires rebuilding the thread structure.
            if threaded && self.find_row(row.id).is_some_and(|r| r.refs != row.refs) {
                return false;
            }
            self.update(row);
        }
        for &id in gone {
            if threaded && in_thread(id) {
                return false;  // Removing a member can change the representative row.
            }
            if let Some(model::Place::Root(p)) = self.lines().place(id) {
                self.lines().remove(p);
            }
        }
        if new.is_empty() {
            return true;
        }
        if !threaded {
            for row in new {
                let item = Item::new(row, 0);
                let p = self.sorted_position(&item);
                self.lines().insert(p, item);
            }
            return true;
        }
        // Reload off-thread when an edit would require rebuilding the References index.
        if self.len() > 25_000 {
            return false;
        }
        let mut by_id: HashMap<String, (i64, u16)> = HashMap::new();
        let mut by_ref: HashMap<String, i64> = HashMap::new();
        {
            let mut index = |root: i64, it: &Item| {
                if let Some(m) = &it.row.message_id {
                    by_id.insert(m.clone(), (root, it.depth));
                }
                for r in it.row.refs.split_whitespace() {
                    by_ref.insert(r.to_string(), root);
                }
            };
            for it in self.lines().lines().iter().filter(|i| i.depth == 0) {
                index(it.row.id, it);
            }
            for (root, v) in self.lines().kids().iter() {
                v.iter().for_each(|it| index(*root, it));
            }
        }
        for row in new {
            if row.message_id.as_deref().is_some_and(|m| by_ref.contains_key(m)) {
                return false;
            }
            let mut thread: Option<(i64, u16)> = None;
            for r in row.refs.split_whitespace() {
                let hit = by_id.get(r).map(|&(t, d)| (t, d + 1)).or_else(|| by_ref.get(r).map(|&t| (t, 1)));
                if let Some((t, d)) = hit {
                    if thread.is_some_and(|(x, _)| x != t) {
                        return false;
                    }
                    thread = Some((t, thread.map_or(d, |(_, e)| e.max(d))));
                }
            }
            let (id, mid, refs) = (row.id, row.message_id.clone(), row.refs.clone());
            let root = match thread {
                None => {
                    let item = Item::new(row, 0);
                    let p = self.sorted_position(&item);
                    self.lines().insert(p, item);
                    id
                }
                Some(_) => return false,
            };
            if let Some(m) = mid {
                by_id.insert(m, (root, thread.map_or(0, |(_, d)| d.max(1))));
            }
            for r in refs.split_whitespace() {
                by_ref.insert(r.to_string(), root);
            }
        }
        true
    }
}

impl MessageList {
    /// Every message in list order, including those in folded threads.
    pub fn ordered(&self) -> Vec<Row> {
        let model = self.lines();
        let kids = model.kids();
        let mut out = Vec::with_capacity(self.total());
        // Include the newest message inside the thread as well as in its summary.
        for it in self.lines().lines().iter().filter(|i| i.depth == 0) {
            match kids.get(&it.row.id) {
                Some(k) => out.extend(k.iter().map(|i| i.row.clone())),
                None => out.push(it.row.clone()),
            }
        }
        out
    }
}

impl MessageList {
    /// Update both appearances of a thread's newest message when its summary and reply are
    /// visible.
    pub fn update(&self, row: Row) {
        if self.lines().update_paged(&row) { return; }
        let id = row.id;
        let spot = self.lines().kids().iter().find_map(|(root, kids)|
            kids.iter().position(|k| k.row.id == id).map(|idx| (*root, idx)));
        if let Some((root, idx)) = spot {
            self.set_reply(root, idx, Some(row.clone()));
            self.refresh_root(root, (root == id).then_some(row));
        } else {
            self.refresh_root(id, Some(row));
        }
    }

    /// The listed row of a message (wherever it is).
    pub(super) fn find_row(&self, id: i64) -> Option<Row> {
        if let Some(p) = self.lines().line_of(id) {
            return self.lines().line(p).map(|i| i.row);
        }
        self.lines().kids().values().flat_map(|v| v.iter()).find(|k| k.row.id == id).map(|k| k.row.clone())
    }
}
