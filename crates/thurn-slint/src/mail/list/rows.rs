//! Rows and selection of one mailbox view: a small list in memory or pages over SQLite.
use super::spans::Spans;
use std::{collections::{BTreeMap, HashMap, HashSet}, ops::Range};
use thurn_app::mailbox::{bulk::BATCH, list::{Item, ItemsChanged, Load, Mailboxes, Open, PAGE, Paged, Place, PreparedRows, compare, summarize}};
use thurn_store::store::{self, Row, browse::SortKey};

pub type Sort = Option<(SortKey, bool)>;

/// What the view must repaint. Splices come first, `dirty` holds positions after them.
#[derive(Default)]
pub struct Changes {
    pub splices: Vec<ItemsChanged>,
    pub dirty: Spans,
    /// Order or rows changed everywhere.
    pub all: bool,
}

#[derive(Default)]
pub struct Rows {
    lines: Vec<Item>,
    /// Replies by the id on the summary row, in conversation order.
    kids: HashMap<i64, Vec<Item>>,
    page: Option<Paged>,
    /// Rows on screen outlive the page cache, so they never blink.
    shown: BTreeMap<usize, Item>,
    pub selected: Spans,
    /// Keyboard row, and the fixed end of a Shift range.
    pub cursor: usize,
    pub anchor: usize,
    /// First visible row while another view is open.
    pub top: f64,
    pub changes: Changes,
}

impl Rows {
    pub fn new(rows: PreparedRows) -> Self {
        Self { lines: rows.roots, kids: rows.kids, page: rows.page, ..Default::default() }
    }

    pub fn discard(self) { PreparedRows { page: self.page, roots: self.lines, kids: self.kids }.discard(); }
    pub fn len(&self) -> usize { self.page.as_ref().map_or(self.lines.len(), Paged::len) }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn is_paged(&self) -> bool { self.page.is_some() }
    pub fn available(&self) -> bool { self.page.as_ref().is_none_or(|p| p.index.order_available()) }
    pub fn uses_shared_order(&self) -> bool { self.page.as_ref().is_some_and(|p| p.index.uses_shared_order()) }
    pub fn park(&mut self) {
        self.shown.clear();
        if let Some(p) = &mut self.page { p.park(); }
    }

    /// Messages in the list, in folded threads too.
    pub fn total(&self) -> usize {
        if let Some(p) = &self.page { return p.index.messages; }
        self.lines.iter().filter(|i| i.depth == 0).map(|i| i.count).sum()
    }

    fn splice(&mut self, start: usize, removed: usize, added: usize) {
        let end = start + removed;
        for s in [&mut self.selected, &mut self.changes.dirty] { s.splice(start, removed, added); }
        let shift = |pos: usize| if pos < start { pos } else if pos >= end { pos - removed + added } else { start };
        self.cursor = shift(self.cursor);
        self.anchor = shift(self.anchor);
        self.shown = std::mem::take(&mut self.shown).into_iter()
            .filter(|(pos, _)| !(start..end).contains(pos)).map(|(pos, i)| (shift(pos), i)).collect();
        self.changes.splices.push((start as u32, removed as u32, added as u32));
    }

    /// Row for display. A missing one comes with the read that fetches it.
    pub fn display(&mut self, pos: usize) -> (Option<Item>, Option<Load>) {
        let Some(page) = &mut self.page else { return (self.lines.get(pos).cloned(), None) };
        if pos >= page.len() { return (None, None); }
        let item = match self.shown.get(&pos) {
            Some(item) => Some(item.clone()),
            None => page.cached(pos),
        };
        let load = if item.is_none() { page.request(pos / PAGE * PAGE) } else { page.read_ahead(pos) };
        if let Some(item) = &item {
            self.shown.insert(pos, item.clone());
            if self.shown.len() > 512 { self.shown.retain(|p, _| p.abs_diff(pos) < 128); }
        }
        (item, load)
    }

    /// Loaded row without any read.
    pub fn peek(&mut self, pos: usize) -> Option<Item> {
        match &mut self.page {
            Some(page) => self.shown.get(&pos).cloned().or_else(|| page.cached(pos)),
            None => self.lines.get(pos).cloned(),
        }
    }

    /// Row for an explicit command. Reads its page when missing.
    pub fn line(&mut self, pos: usize) -> Option<Item> {
        self.peek(pos).or_else(|| self.page.as_mut()?.line(pos))
    }

    pub fn abandon(&mut self, base: usize, flag: &std::sync::Arc<std::sync::atomic::AtomicBool>) {
        if let Some(p) = &mut self.page { p.abandon(base, flag); }
    }

    pub fn finish(&mut self, base: usize, flag: &std::sync::Arc<std::sync::atomic::AtomicBool>, page: anyhow::Result<thurn_app::mailbox::list::Page>) {
        if self.page.as_mut().is_some_and(|p| p.finish(base, flag, page)) { self.repaint(base..base + PAGE); }
    }

    pub fn repaint(&mut self, range: Range<usize>) { self.changes.dirty.add(range.start..range.end.min(self.len())); }

    /// Line of a thread or single message.
    fn line_of(&self, id: i64) -> Option<usize> {
        match &self.page {
            Some(p) => match p.place(id)? { Place::Root(i) => Some(i), _ => None },
            None => self.lines.iter().position(|i| i.row.id == id && i.depth == 0),
        }
    }

    /// The summary row wins when an open thread shows the same message twice.
    fn place(&self, id: i64) -> Option<Place> {
        if let Some(p) = &self.page { return p.place(id); }
        if let Some(p) = self.line_of(id) { return Some(Place::Root(p)); }
        let (root, idx) = self.kids.iter().find_map(|(r, v)| v.iter().position(|i| i.row.id == id).map(|p| (*r, p)))?;
        let line = self.line_of(root).filter(|&p| self.lines[p].open);
        Some(Place::Reply(root, idx, line.map(|p| p + 1 + idx)))
    }

    pub fn contains(&self, id: i64) -> bool { self.place(id).is_some() }

    /// Where the message is visible now, or the line of its closed thread.
    pub fn nearest(&self, id: i64) -> Option<usize> {
        match self.place(id)? {
            Place::Root(p) | Place::Reply(_, _, Some(p)) => Some(p),
            Place::Reply(root, _, None) => self.line_of(root),
        }
    }

    /// Whether a reply replaced this message as the summary of its thread.
    pub fn folded(&self, id: i64) -> bool { matches!(self.place(id), Some(Place::Reply(..))) }

    /// Line of a message, after opening its thread.
    fn reveal(&mut self, id: i64) -> Option<usize> {
        match self.place(id)? {
            Place::Root(p) | Place::Reply(_, _, Some(p)) => Some(p),
            Place::Reply(root, idx, None) => {
                let line = self.line_of(root)?;
                self.set_open(line, true);
                Some(line + 1 + idx)
            }
        }
    }

    pub fn select_ids(&mut self, ids: &[i64]) {
        self.clear_selection();
        for &id in ids {
            if let Some(p) = self.reveal(id) { self.select(p..p + 1); }
        }
        if let Some(p) = self.selected.first() { (self.cursor, self.anchor) = (p, p); }
    }

    pub fn clear_selection(&mut self) {
        let old = std::mem::take(&mut self.selected);
        for r in old.ranges() { self.changes.dirty.add(r.clone()); }
    }

    pub fn select(&mut self, range: Range<usize>) {
        let range = range.start..range.end.min(self.len());
        self.selected.add(range.clone());
        self.changes.dirty.add(range);
    }

    pub fn deselect(&mut self, range: Range<usize>) {
        self.selected.remove(range.clone());
        self.repaint(range);
    }

    pub fn set_open(&mut self, pos: usize, open: bool) {
        let Some(mut root) = self.line(pos) else { return };
        if root.depth != 0 || root.open == open || root.count <= 1 { return; }
        let n = root.count;
        if let Some(page) = &mut self.page {
            page.set_open(&root, open);
        } else {
            let Some(replies) = self.kids.get(&root.row.id).cloned() else { return };
            if open { self.lines.splice(pos + 1..pos + 1, replies); } else { self.lines.drain(pos + 1..pos + 1 + n); }
            self.lines[pos].open = open;
        }
        root.open = open;
        if open { self.splice(pos + 1, 0, n); } else { self.splice(pos + 1, n, 0); }
        if self.is_paged() { self.shown.insert(pos, root); }
        self.repaint(pos..pos + 1);
    }

    pub fn toggle(&mut self, pos: usize) {
        if let Some(i) = self.line(pos) { self.set_open(pos, !i.open); }
    }

    pub fn set_all_open(&mut self, open: bool) {
        let keep = self.selection_ids(false).unwrap_or_default();
        if let Some(page) = &mut self.page {
            page.set_all_open(open);
            self.shown.clear();
            self.changes.all = true;
            // Replies in closed threads leave the selection.
            self.selected = Spans::default();
            let shown: Vec<_> = if keep.len() <= BATCH { keep.iter().filter_map(|&id| self.place(id)).collect() } else { vec![] };
            for place in shown {
                if let Place::Root(p) | Place::Reply(_, _, Some(p)) = place { self.selected.add(p..p + 1); }
            }
            return;
        }
        for pos in (0..self.len()).rev() { self.set_open(pos, open); }
    }

    pub fn reorder(&mut self, sort: Sort, names: &Mailboxes) {
        let keep = self.selection_ids(false).unwrap_or_default();
        let mut roots: Vec<Item> = self.lines.drain(..).filter(|i| i.depth == 0).collect();
        match sort {
            Some((key, asc)) => roots.sort_by(|a, b| {
                let o = compare(key, a, b, names);
                if asc { o } else { o.reverse() }
            }),
            None => roots.sort_by_key(|a| std::cmp::Reverse(a.date)),
        }
        for r in roots {
            let kids = r.open.then(|| self.kids.get(&r.row.id)).flatten();
            self.lines.push(r);
            self.lines.extend(kids.into_iter().flatten().cloned());
        }
        self.changes.all = true;
        self.select_ids(&keep);
    }

    fn sorted_position(&self, item: &Item, sort: Sort, names: &Mailboxes) -> usize {
        let (key, asc) = sort.unwrap_or((SortKey::Date, false));
        // Replies stay with their thread.
        let mut p = self.lines.partition_point(|x| {
            let o = compare(key, x, item, names);
            x.depth > 0 || (if asc { o } else { o.reverse() }) != std::cmp::Ordering::Greater
        });
        while self.lines.get(p).is_some_and(|x| x.depth > 0) { p += 1; }
        p
    }

    fn insert(&mut self, row: Row, sort: Sort, names: &Mailboxes) {
        let item = Item::new(row, 0);
        let p = self.sorted_position(&item, sort, names);
        self.lines.insert(p, item);
        self.splice(p, 0, 1);
    }

    /// Show new header data of one message, also on its thread.
    pub fn update(&mut self, row: &Row) {
        if let Some(page) = &mut self.page {
            let summary = page.update(row);
            let mut changed = vec![];
            for (pos, item) in &mut self.shown {
                if item.apply_header(row, summary) { changed.push(*pos); }
            }
            for pos in changed { self.repaint(pos..pos + 1); }
            return;
        }
        let reply = self.kids.iter().find_map(|(root, v)| v.iter().position(|k| k.row.id == row.id).map(|i| (*root, i)));
        let root = reply.map_or(row.id, |(root, _)| root);
        let line = self.line_of(root);
        if let Some((_, idx)) = reply {
            if let Some(k) = self.kids.get_mut(&root) { k[idx].row = row.clone(); }
            if let Some(p) = line.filter(|&p| self.lines[p].open) {
                self.lines[p + 1 + idx].row = row.clone();
                self.repaint(p + 1 + idx..p + 2 + idx);
            }
        }
        let Some(p) = line else { return };
        let item = &mut self.lines[p];
        if root == row.id { item.row = row.clone(); }
        match self.kids.get(&root) {
            Some(kids) => summarize(item, kids),
            None => item.date = item.row.date,
        }
        self.repaint(p..p + 1);
    }

    /// Small lists take changed and removed rows in place. False asks for a reload.
    pub fn apply(&mut self, rows: Vec<Row>, gone: &[i64], threaded: bool, sort: Sort, names: &Mailboxes) -> bool {
        if self.is_paged() { return rows.is_empty() && (gone.is_empty() || self.visibility(gone, true)); }
        let mut new = vec![];
        for row in rows {
            let Some(place) = self.place(row.id) else { new.push(row); continue };
            let old = match place {
                Place::Root(p) => &self.lines[p].row,
                Place::Reply(root, idx, _) => &self.kids[&root][idx].row,
            };
            // Another parent rebuilds the threads.
            if threaded && old.refs != row.refs { return false; }
            self.update(&row);
        }
        for &id in gone {
            // The thread can need another summary row.
            if threaded && self.kids.values().any(|v| v.iter().any(|k| k.row.id == id)) { return false; }
            if let Some(Place::Root(p)) = self.place(id) {
                self.lines.remove(p);
                self.splice(p, 1, 0);
            }
        }
        if new.is_empty() { return true; }
        if threaded {
            // Every id and reference in the list and the new mail, by thread. Any link means a rebuild.
            if self.len() > 25_000 { return false; }
            let mut known: HashSet<&str> = HashSet::new();
            let mut wanted: HashSet<&str> = HashSet::new();
            let all = self.lines.iter().filter(|i| i.depth == 0).chain(self.kids.values().flatten()).map(|i| &i.row);
            for row in all {
                known.extend(row.message_id.as_deref());
                wanted.extend(row.refs.split_whitespace());
            }
            for row in &new {
                if row.message_id.as_deref().is_some_and(|m| wanted.contains(m))
                    || row.refs.split_whitespace().any(|r| known.contains(r) || wanted.contains(r)) { return false; }
                known.extend(row.message_id.as_deref());
                wanted.extend(row.refs.split_whitespace());
            }
        }
        for row in new { self.insert(row, sort, names); }
        true
    }

    fn visibility(&mut self, ids: &[i64], hide: bool) -> bool {
        let Some(page) = &mut self.page else { return false };
        match page.visibility(ids, hide) {
            Ok(Some((start, removed, added))) => { self.splice(start as usize, removed as usize, added as usize); true }
            Ok(None) => false,
            Err(e) => { log::warn!("Updating message positions: {e:#}"); false }
        }
    }

    pub fn unhide(&mut self, ids: &[i64]) -> bool { self.visibility(ids, false) }

    /// Changes since `seq` in the index. None asks for a reload.
    pub fn refresh_paged(&mut self, seq: i64) -> anyhow::Result<Option<i64>> {
        let keep = if self.selected.len() <= BATCH { self.selection_ids(false)? } else { vec![] };
        let Some(page) = &mut self.page else { return Ok(None) };
        let Some((next, rows, splice)) = page.refresh_since(seq, self.shown.values().map(|i| i.row.id))? else { return Ok(None) };
        let count = self.selected.len();
        if let Some((start, removed, added)) = splice { self.splice(start as usize, removed as usize, added as usize); }
        for row in rows { self.update(&row); }
        if self.selected.len() < count {
            for id in keep {
                if let Some(p) = self.reveal(id) { self.select(p..p + 1); }
            }
        }
        Ok(Some(next))
    }

    /// Take over the rows of a finished load. Selection and open threads stay.
    pub fn install(&mut self, rows: PreparedRows, keep: &[i64]) -> Rows {
        let mut next = Rows::new(rows);
        if let (Some(page), Some(old)) = (&mut next.page, &self.page) { page.restore_open(old); }
        next.changes.all = true;
        next.select_ids(keep);
        std::mem::replace(self, next)
    }

    fn paged_count(&self, p: &Paged) -> usize {
        let rows = self.selected.len();
        if rows == p.len() { return rows - p.opened.len(); }
        // An open summary shows its newest reply twice.
        rows - p.opened.iter().filter(|o| self.selected.contains(o.line) && match self.selected.count_in(o.line + 1..o.line + 1 + o.count) {
            0 => false,
            n if n == o.count => true,
            _ => p.index.summary_offset(o.id).ok().flatten().is_some_and(|i| self.selected.contains(o.line + 1 + i)),
        }).count()
    }

    /// Selected messages, and the count with all their replies when known.
    pub fn scope(&mut self) -> (usize, Option<usize>) {
        let n = self.selected.len();
        if n == 0 { return (0, Some(0)); }
        if n == 1 {
            let item = self.selected.first().and_then(|p| self.peek(p));
            return (1, item.map(|i| if i.depth == 0 { i.count } else { self.thread_summary(i.row.id).map_or(1, |s| s.1) }));
        }
        if let Some(p) = &self.page {
            let count = self.paged_count(p);
            let total = if n == p.len() { Some(p.index.messages) }
                else if p.index.roots == p.index.messages { Some(count) } else { None };
            return (count, total);
        }
        if self.kids.is_empty() { return (n, Some(n)); }
        let (mut seen, mut total, mut pos) = (HashSet::new(), 0, 0);
        while let Some(item) = self.lines.get(pos) {
            let end = pos + 1 + if item.open { item.count } else { 0 };
            if self.selected.count_in(pos..end) != 0 {
                total += item.count;
                seen.extend((pos..end).filter(|&i| self.selected.contains(i)).map(|i| self.lines[i].row.id));
            }
            pos = end;
        }
        (seen.len(), Some(total))
    }

    pub fn select_conversations(&mut self) -> anyhow::Result<()> {
        if self.selected.is_empty() { return Ok(()); }
        if self.selected.len() == self.len() {
            self.set_all_open(true);
            self.select(0..usize::MAX);
            return Ok(());
        }
        if self.selected.len() == 1 && let Some(item) = self.selected.first().and_then(|p| self.line(p)) {
            if let Some((root, count)) = self.thread_summary(item.row.id) && let Some(pos) = self.line_of(root) {
                self.set_open(pos, true);
                self.clear_selection();
                self.select(pos..pos + count + 1);
            }
            return Ok(());
        }
        if let Some(page) = &mut self.page {
            let (mut result, mut opened, mut added) = (self.selected.clone(), vec![], 0);
            for (root, id, count) in page.index.groups()? {
                let line = page.root_line(root);
                let open = page.opened.binary_search_by_key(&root, |o| o.root).is_ok();
                let include = self.selected.contains(line) || open && self.selected.count_in(line + 1..line + 1 + count) != 0;
                if !include && !open { continue; }
                let start = line + added;
                if !open {
                    result.splice(start + 1, 0, count);
                    added += count;
                }
                if include { result.add(start..start + count + 1); }
                opened.push(Open { root, line: 0, id, count });
            }
            page.opened = opened;
            page.reindex();
            self.shown.clear();
            self.selected = result;
            self.changes.all = true;
            return Ok(());
        }
        for pos in (0..self.len()).rev() {
            let item = &self.lines[pos];
            if item.count <= 1 || item.depth > 0 { continue; }
            let n = item.count;
            if self.selected.contains(pos) || item.open && self.selected.count_in(pos + 1..pos + 1 + n) > 0 {
                self.set_open(pos, true);
                self.select(pos..pos + n + 1);
            }
        }
        Ok(())
    }

    /// Ids in list order, before any work can move a row. `threads` adds the replies of selected summaries.
    pub fn selection_ids(&self, threads: bool) -> anyhow::Result<Vec<i64>> {
        let (mut ids, mut seen) = (Vec::with_capacity(self.selected.len()), HashSet::new());
        let Some(page) = &self.page else {
            for pos in self.selected.iter() {
                let item = &self.lines[pos];
                match self.kids.get(&item.row.id).filter(|_| threads && item.count > 1) {
                    Some(kids) => ids.extend(kids.iter().map(|i| i.row.id).filter(|id| seen.insert(*id))),
                    None => ids.extend(seen.insert(item.row.id).then_some(item.row.id)),
                }
            }
            return Ok(ids);
        };
        if self.selected.len() == page.len() && (threads || page.index.roots == page.index.messages) { return page.index.message_ids(); }
        let (mut base, mut slots) = (usize::MAX, vec![]);
        for pos in self.selected.iter() {
            if pos / PAGE * PAGE != base {
                base = pos / PAGE * PAGE;
                slots = page.slots(base)?;
            }
            let slot = slots.get(pos - base).ok_or_else(|| anyhow::anyhow!("The selection changed. Try again."))?;
            if threads && slot.count > 1 {
                for offset in (0..slot.count).step_by(BATCH) {
                    let children = page.index.replies(slot.id, offset, BATCH)?;
                    anyhow::ensure!(children.len() == (slot.count - offset).min(BATCH), "Conversation changed during selection");
                    ids.extend(children.into_iter().map(|s| s.id).filter(|id| seen.insert(*id)));
                }
            } else if seen.insert(slot.id) { ids.push(slot.id); }
        }
        Ok(ids)
    }

    pub fn all_ids(&self) -> Vec<i64> {
        match &self.page {
            Some(p) => p.index.message_ids().unwrap_or_default(),
            None => self.ordered().iter().map(|r| r.id).collect(),
        }
    }

    /// Every message in list order, folded ones too.
    pub fn ordered(&self) -> Vec<&Row> {
        self.lines.iter().filter(|i| i.depth == 0).flat_map(|i| match self.kids.get(&i.row.id) {
            Some(kids) => kids.iter().map(|k| &k.row).collect(),
            None => vec![&i.row],
        }).collect()
    }

    pub fn neighbor(&self, id: Option<i64>, forward: bool, unread: bool, thread: bool) -> Option<i64> {
        if let Some(p) = &self.page { return p.index.neighbor(id, forward, unread, thread).ok().flatten(); }
        let rows = self.ordered();
        let pos = id.and_then(|id| rows.iter().position(|r| r.id == id));
        let skip: Vec<i64> = if thread { id.map(|id| self.thread_of(id)).unwrap_or_default().iter().map(|r| r.id).collect() } else { vec![] };
        let fits = |r: &&&Row| (!unread || r.flags & store::SEEN == 0) && !skip.contains(&r.id);
        let found = match (pos, forward) {
            (Some(p), true) => rows[p + 1..].iter().find(fits),
            (Some(p), false) => rows[..p].iter().rev().find(fits),
            (None, true) => rows.iter().find(fits),
            (None, false) => rows.iter().rev().find(fits),
        }?;
        // Threads start at their first message.
        if thread && !forward { return self.thread_of(found.id).first().map(|r| r.id); }
        Some(found.id)
    }

    pub fn selected_items(&mut self) -> Vec<Item> {
        let all: Vec<_> = self.selected.iter().collect();
        all.into_iter().filter_map(|p| self.line(p)).collect()
    }

    pub fn selected_rows(&mut self) -> Vec<Row> {
        let mut seen = HashSet::new();
        self.selected_items().into_iter().map(|i| i.row).filter(|r| seen.insert(r.id)).collect()
    }

    /// Label and new state of the menu item that marks the selection read or unread.
    pub fn read_action(&mut self) -> (&'static str, bool) {
        let (n, mut read, mut thread) = (self.selected.len(), false, false);
        for p in self.selected.iter().collect::<Vec<_>>() {
            let Some(i) = self.line(p) else { continue };
            read |= i.row.flags & store::SEEN == 0 || i.thread_unread;
            thread |= i.count > 1;
            if read && (thread || n > 1) { break; }
        }
        let label = match (thread, n, read) {
            (true, 1, true) => "Mark Thread Read",
            (true, 1, false) => "Mark Thread Unread",
            (_, 1, true) => "Mark Read",
            (_, 1, false) => "Mark Unread",
            (_, _, true) => "Mark Selection Read",
            (_, _, false) => "Mark Selection Unread",
        };
        (label, read)
    }

    /// Selected messages with all replies of selected threads.
    pub fn read_targets(&mut self) -> Vec<Row> {
        let mut seen = HashSet::new();
        self.selected_items().into_iter().flat_map(|i| if i.count > 1 { self.thread_of(i.row.id) } else { vec![i.row] })
            .filter(|r| seen.insert(r.id)).collect()
    }

    /// The one selected message. An open thread shows its newest one on two rows. `read` fetches a missing row.
    pub fn single(&mut self, read: bool) -> Option<Row> {
        if !(1..=2).contains(&self.selected.len()) { return None; }
        let mut rows = self.selected.iter().collect::<Vec<_>>().into_iter()
            .map(|p| if read { self.line(p) } else { self.peek(p) }).collect::<Option<Vec<_>>>()?.into_iter().map(|i| i.row);
        let first = rows.next()?;
        rows.all(|r| r.id == first.id).then_some(first)
    }

    pub fn neighbor_after_removal(&mut self, gone: &HashSet<i64>) -> Option<i64> {
        let p = self.selected.first()?.min(self.len());
        (p..self.len()).chain((0..p).rev()).find_map(|i| self.line(i).map(|i| i.row.id).filter(|id| !gone.contains(id)))
    }

    pub fn thread_summary(&self, id: i64) -> Option<(i64, usize)> {
        if let Some(p) = &self.page { return p.index.thread_summary(id).ok().flatten(); }
        let root = match self.place(id)? { Place::Root(_) => id, Place::Reply(root, ..) => root };
        self.kids.get(&root).map(|k| (root, k.len()))
    }

    /// All messages of a conversation, oldest first.
    pub fn thread_of(&self, id: i64) -> Vec<Row> {
        if let Some(p) = &self.page { return p.thread(id); }
        let root = match self.place(id) {
            Some(Place::Root(_)) => id,
            Some(Place::Reply(root, ..)) => root,
            None => return vec![],
        };
        let mut rows: Vec<Row> = match self.kids.get(&root) {
            Some(k) => k.iter().map(|i| i.row.clone()).collect(),
            None => self.line_of(root).map(|p| self.lines[p].row.clone()).into_iter().collect(),
        };
        rows.sort_by_key(|r| (r.date, r.id));
        rows
    }

    /// First line of the thread around `pos`.
    pub fn thread_line(&mut self, pos: usize) -> Option<usize> {
        (0..=pos).rev().find(|&p| self.line(p).is_some_and(|i| i.depth == 0))
    }
}
