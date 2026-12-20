use super::*;

impl MessageList {
    /// The line a message is on now (its thread opened if `open`).
    pub(super) fn line_for(&self, id: i64, open: bool) -> Option<u32> {
        match self.lines().place(id)? {
            model::Place::Root(p) => Some(p as u32),
            model::Place::Reply(_, _, Some(p)) => Some(p as u32),
            model::Place::Reply(root, idx, None) => {
                if !open {
                    return None;
                }
                let rp = self.lines().line_of(root)?;
                self.lines().set_open(rp, true);
                Some((rp + 1 + idx) as u32)
            }
        }
    }

    /// Select these messages, opening the threads they're in.
    pub fn select_ids(&self, ids: &[i64]) {
        self.selection.unselect_all();
        for &id in ids {
            if let Some(p) = self.line_for(id, true) {
                self.selection.select_item(p, false);
            }
        }
    }
}

impl MessageList {
    /// Distinct messages and, when known, the count after including replies.
    pub(crate) fn selection_scope(&self) -> (usize, Option<usize>) {
        let set = self.selection.selection();
        let n = set.size() as usize;
        if n == 0 { return (0, Some(0)); }
        let model = self.lines();
        if n == 1 {
            let total = model.item(set.minimum()).and_then(|o| item_of(&o)).map(|item| {
                if item.depth == 0 { item.count } else { self.thread_summary(item.row.id).map_or(1, |s| s.1) }
            });
            return (1, total);
        }
        if let Some(p) = model.paged().as_ref() {
            let count = p.selection_count(&set);
            let total = if n == p.len() { Some(p.index.messages) }
                else if p.index.roots == p.index.messages { Some(count) } else { None };
            return (count, total);
        }
        if model.kids().is_empty() { return (n, Some(n)); }
        let lines = model.lines();
        let mut seen = HashSet::new();
        let mut total = 0;
        let mut pos = 0;
        while pos < lines.len() {
            let item = &lines[pos];
            let end = pos + if item.open { item.count } else { 0 };
            if set.size_in_range(pos as u32, end as u32) != 0 {
                total += item.count;
                for i in pos..=end {
                    if set.contains(i as u32) { seen.insert(lines[i].row.id); }
                }
            }
            pos = end + 1;
        }
        (seen.len(), Some(total))
    }

    pub(crate) fn select_conversations(&self) -> anyhow::Result<()> {
        let set = self.selection.selection();
        if set.is_empty() { return Ok(()); }
        if set.size() == 1 && let Some(item) = self.lines().line(set.minimum() as usize) {
            let Some((root, count)) = self.thread_summary(item.row.id) else { return Ok(()) };
            if let Some(pos) = self.lines().line_of(root) {
                self.lines().set_open(pos, true);
                self.selection.select_range(pos as u32, count as u32 + 1, true);
            }
        } else if set.size() as usize == self.lines().len() {
            self.set_all_open(true);
            self.selection.select_all();
        } else {
            let selected = self.lines().select_conversations(&set)?;
            self.selection.set_selection(&selected, &gtk::Bitset::new_range(0, self.selection.n_items()));
        }
        Ok(())
    }

    /// Take an immutable ID snapshot before any work can move a row. Walk
    /// compact slots a page at a time, without populating the header cache.
    pub(crate) fn selection_ids(&self, threads: bool) -> anyhow::Result<Vec<i64>> {
        let set = self.selection.selection();
        let Some((rest, first)) = gtk::BitsetIter::init_first(&set) else { return Ok(vec![]) };
        let model = self.lines();
        let pages = model.paged();
        let Some(page) = pages.as_ref() else {
            let lines = model.lines();
            let kids = model.kids();
            let mut seen = HashSet::new();
            let mut ids = Vec::new();
            for pos in std::iter::once(first).chain(rest) {
                let item = &lines[pos as usize];
                if threads && item.count > 1 && let Some(children) = kids.get(&item.row.id) {
                    ids.extend(children.iter().map(|i| i.row.id).filter(|id| seen.insert(*id)));
                } else if seen.insert(item.row.id) {
                    ids.push(item.row.id);
                }
            }
            return Ok(ids);
        };
        if set.size() as usize == page.len() && (threads || page.index.roots == page.index.messages) {
            return page.index.message_ids();
        }
        let mut ids = Vec::with_capacity(set.size() as usize);
        let mut seen = HashSet::new();
        let mut base = usize::MAX;
        let mut slots = Vec::new();
        for pos in std::iter::once(first).chain(rest) {
            let pos = pos as usize;
            let start = pos / paged::PAGE * paged::PAGE;
            if start != base {
                slots = page.slots(start)?;
                base = start;
            }
            let slot = slots.get(pos-base).ok_or_else(|| anyhow::anyhow!("The selection changed. Try again."))?;
            if threads && slot.count > 1 {
                for offset in (0..slot.count).step_by(128) {
                    let children = page.index.replies(slot.id, offset, 128)?;
                    anyhow::ensure!(children.len() == (slot.count-offset).min(128), "Conversation changed during selection");
                    ids.extend(children.into_iter().map(|s| s.id).filter(|id| seen.insert(*id)));
                }
            } else if seen.insert(slot.id) {
                ids.push(slot.id);
            }
        }
        Ok(ids)
    }

    pub(crate) fn all_ids(&self) -> Vec<i64> {
        if let Some(p) = self.lines().paged().as_ref() {
            return p.index.message_ids().unwrap_or_default();
        }
        self.ordered().into_iter().map(|r| r.id).collect()
    }
    pub(crate) fn paged_neighbor(&self, id: Option<i64>, forward: bool, unread: bool, thread: bool) -> Option<Option<i64>> {
        self.lines().paged().as_ref().map(|p| p.index.neighbor(id, forward, unread, thread).ok().flatten())
    }
}

impl MessageList {
    /// Select one message (opening its thread) and scroll to it.
    pub fn go_to(&self, id: i64) {
        self.select_ids(&[id]);
        if let Some(p) = self.first_selected_pos() {
            self.view.scroll_to(p, None, gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT, None);
        }
    }

    pub(super) fn selected_items(&self) -> Vec<Item> {
        let set = self.selection.selection();
        let mut out = vec![];
        if let Some((it, first)) = gtk::BitsetIter::init_first(&set) {
            for pos in std::iter::once(first).chain(it) {
                if let Some(item) = self.lines().line(pos as usize) { out.push(item); }
            }
        }
        out
    }

    /// The selected messages, in list order.
    pub fn selected_all(&self) -> Vec<Row> {
        let mut seen = HashSet::new();
        self.selected_items().into_iter().map(|i| i.row).filter(|r| seen.insert(r.id)).collect()
    }

    pub fn read_menu_action(&self) -> (&'static str, bool) {
        let set = self.selection.selection();
        let mut read = false;
        let mut thread = false;
        if let Some((rest, first)) = gtk::BitsetIter::init_first(&set) {
            let model = self.lines();
            for pos in std::iter::once(first).chain(rest) {
                if let Some(i) = model.line(pos as usize) {
                    read |= i.row.flags & store::SEEN == 0 || i.thread_unread;
                    thread |= i.count > 1;
                    if read && (thread || set.size() > 1) { break; }
                }
            }
        }
        let label = match (thread, set.size(), read) {
            (true, 1, true) => "Mark Thread Read",
            (true, 1, false) => "Mark Thread Unread",
            (_, 1, true) => "Mark Read",
            (_, 1, false) => "Mark Unread",
            (_, _, true) => "Mark Selection Read",
            (_, _, false) => "Mark Selection Unread",
        };
        (label, read)
    }

    pub(crate) fn large_thread_selected(&self) -> bool {
        self.selected_items().iter().map(|i| i.count).sum::<usize>() > crate::bulk::BATCH
    }

    pub fn selected_read_targets(&self) -> Vec<Row> {
        let mut seen = HashSet::new();
        self.selected_items().into_iter().flat_map(|item| {
            if item.count > 1 { self.thread_of(item.row.id) } else { vec![item.row] }
        }).filter(|r| seen.insert(r.id)).collect()
    }

    /// Request missing headers without blocking GTK. Completion rechecks the
    /// active selection before it asks the preview to display the message.
    pub(crate) fn preview_selection(&self) -> Option<Row> {
        let selected = self.selection.selection();
        if !(1..=2).contains(&selected.size()) { return None; }
        let model = self.lines();
        let item = item_of(&model.item(selected.minimum())?)?;
        if selected.size()==2 && item_of(&model.item(selected.maximum())?)?.row.id != item.row.id {return None;}
        Some(item.row.clone())
    }

    pub(crate) fn row_at(&self, pos: u32) -> Option<Row> {
        self.lines().line(pos as usize).map(|i| i.row)
    }

    /// Return a message only for a single-row selection.
    pub fn selected(&self) -> Option<Row> {
        let set = self.selection.selection();
        if set.size() == 1 {
            return self.row_at(set.minimum());
        }
        if set.size() != 2 {
            return None;
        }
        let all = self.selected_all();
        if all.len() == 1 { all.into_iter().next() } else { None }
    }

    /// The position of the first selected line (for moving on after a delete).
    pub fn first_selected_pos(&self) -> Option<u32> {
        gtk::BitsetIter::init_first(&self.selection.selection()).map(|(_, p)| p)
    }

    pub fn neighbor_after_removal(&self, gone: &HashSet<i64>) -> Option<i64> {
        if self.is_paged() {
            let p = self.first_selected_pos()? as usize;
            return (p..self.lines().len()).chain((0..p).rev()).filter_map(|i| self.lines().line(i)).map(|i| i.row.id).find(|id| !gone.contains(id));
        }
        let model = self.lines();
        let lines = model.lines();
        let pos = (self.first_selected_pos()? as usize).min(lines.len());
        lines[pos..].iter().chain(lines[..pos].iter().rev()).map(|item| item.row.id).find(|id| !gone.contains(id))
    }
}

impl MessageList {
    /// Expand or collapse all threads in the current view.
    pub fn set_all_open(&self, open: bool) {
        if self.lines().expand_paged(open) {
            return;
        }
        for pos in (0..self.lines().len()).rev() {
            self.lines().set_open(pos, open);
        }
    }

    pub fn thread_summary(&self, id: i64) -> Option<(i64, usize)> {
        let model = self.lines();
        if let Some(p) = model.paged().as_ref() {
            return p.index.thread_summary(id).ok().flatten();
        }
        let root = match model.place(id)? {
            model::Place::Root(_) => id,
            model::Place::Reply(root, _, _) => root,
        };
        model.kids().get(&root).map(|kids| (root, kids.len()))
    }

    pub fn thread_of(&self, id: i64) -> Vec<Row> {
        if let Some(p) = self.lines().paged().as_ref() {
            return p.thread(id);
        }
        let root = match self.lines().place(id) {
            Some(model::Place::Root(_)) => id,
            Some(model::Place::Reply(r, _, _)) => r,
            None => return vec![],
        };
        let mut out: Vec<Row> = match self.lines().kids().get(&root) {
            Some(k) => k.iter().map(|i| i.row.clone()).collect(),
            None => self.lines().line_of(root).and_then(|p| self.lines().line(p)).map(|i| vec![i.row]).unwrap_or_default(),
        };
        out.sort_by_key(|r| (r.date, r.id));
        out
    }
}
