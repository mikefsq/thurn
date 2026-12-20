//! A bounded header cache over the stable SQLite ordering. Expanded threads
//! insert logical rows without moving or loading the underlying root messages.
use super::{Item, model::Place};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use thurn_core::{
    Paths,
    store::{
        Row, Store,
        browse::{Browse, FlatSnapshot, Refresh, Slot, Splice},
    },
};

pub(super) type ItemsChanged = (u32, u32, u32); // start, removed, added
pub(super) type Page = Vec<Option<Item>>;

pub(super) const PAGE: usize = 64;
const CACHE_PAGES: usize = 4;

enum Positions {
    Flat(FlatSnapshot),
    // The list connection owns the ordered IDs or a view of the thread cache.
    // Copy at most one page of compact slots, never its full ordering.
    Indexed(Vec<Slot>, Vec<bool>),
}

// Each view has one database path. Keep at most a demand and a prefetch
// reader, never holding the mutex across a query or a connection open.
type Readers = Arc<Mutex<Vec<Store>>>;

pub(super) struct Load {
    readers: Readers,
    pub base: usize,
    pub cancel: Arc<AtomicBool>,
    paths: Paths,
    positions: Positions,
}

impl Load {
    pub fn run(self) -> anyhow::Result<Page> {
        anyhow::ensure!(!self.cancel.load(Ordering::Relaxed), "page cancelled");
        let timer = crate::profile::Timer::start();
        let cached = self.readers.lock().unwrap().pop();
        let reused = cached.is_some();
        let mut store = match cached {
            Some(reader) => reader,
            None => Store::open_reader(&self.paths)?,
        };
        store.cancel_reads_when(self.cancel)?;
        let (store, slots, open) = match self.positions {
            Positions::Flat(snapshot) => {
                let (store, slots) = snapshot.read(store, self.base, PAGE)?;
                let open = vec![false; slots.len()];
                (store, slots, open)
            }
            Positions::Indexed(slots, open) => (store, slots, open),
        };
        let rows = store.browse_rows(&slots)?;
        // Failed or interrupted reads drop the connection. Replace the
        // progress handler on checkout before doing any further work.
        let mut readers = self.readers.lock().unwrap();
        if readers.len() < 2 {
            readers.push(store);
        }
        drop(readers);
        timer.record(if reused { "page_reused_reader" } else { "page_new_reader" }, rows.len());
        Ok(Paged::items(slots, open, rows))
    }
}

struct Open {
    root: usize,
    line: usize,
    id: i64,
    count: usize,
}

pub(super) struct Paged {
    pub index: Browse,
    opened: Vec<Open>,
    added: usize,
    paths: Option<Paths>,
    readers: Readers,
    pending: HashMap<usize, Arc<AtomicBool>>,
    last_page: Option<usize>,
    pages: VecDeque<(usize, Page)>,
}

impl Drop for Paged {
    fn drop(&mut self) {
        self.cancel_reads();
    }
}

impl Paged {
    pub fn new(index: Browse) -> Self {
        Self {
            index,
            opened: vec![],
            added: 0,
            paths: None,
            readers: Default::default(),
            pending: Default::default(),
            last_page: None,
            pages: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.index.roots + self.added
    }

    fn root_line(&self, pos: usize) -> usize {
        let before = self.opened.partition_point(|o| o.root < pos);
        pos + self.opened[..before].last().map_or(0, |o| o.line - o.root + o.count)
    }

    pub fn place(&self, id: i64) -> Option<Place> {
        let (pos, root, child) = self.index.locate(id).ok()??;
        let line = self.root_line(pos);
        Some(match child {
            None => Place::Root(line),
            Some(idx) => {
                let visible = self.opened.binary_search_by_key(&pos, |o| o.root).is_ok();
                Place::Reply(root, idx, visible.then_some(line + 1 + idx))
            }
        })
    }

    pub(super) fn slots(&self, base: usize) -> anyhow::Result<Vec<thurn_core::store::browse::Slot>> {
        let mut items = Vec::with_capacity(PAGE);
        let end = (base + PAGE).min(self.len());
        while base + items.len() < end {
            let line = base + items.len();
            let before = self.opened.partition_point(|o| o.line < line);
            let previous = self.opened[..before].last();
            let slots = if let Some(o) = previous.filter(|o| line <= o.line + o.count) {
                self.index
                    .replies(o.id, line - o.line - 1, (end - line).min(o.line + o.count + 1 - line))?
            } else {
                let offset = previous.map_or(0, |o| o.line - o.root + o.count);
                let stop = self.opened.get(before).map_or(end, |o| end.min(o.line + 1));
                self.index.root_page(line - offset, stop - line)?
            };
            if slots.is_empty() {
                break;
            }
            items.extend(slots);
        }
        Ok(items)
    }

    fn page_slots(&self, base: usize) -> anyhow::Result<(Vec<Slot>, Vec<bool>)> {
        let slots = self.slots(base)?;
        let open = slots
            .iter()
            .enumerate()
            .map(|(i, s)| s.count > 1 && self.opened.binary_search_by_key(&(base + i), |o| o.line).is_ok())
            .collect();
        Ok((slots, open))
    }

    fn items(slots: Vec<Slot>, open: Vec<bool>, rows: std::collections::HashMap<i64, Row>) -> Page {
        slots
            .into_iter()
            .zip(open)
            .map(|(slot, open)| {
                let mut item = Item::new(rows.get(&slot.id)?.clone(), slot.depth);
                item.count = slot.count;
                item.thread_unread = slot.count > 1 && slot.unread;
                item.open = open;
                Some(item)
            })
            .collect()
    }

    fn page(&self, base: usize) -> anyhow::Result<Page> {
        let (slots, open) = self.page_slots(base)?;
        let rows = self.index.rows(&slots)?;
        Ok(Self::items(slots, open, rows))
    }

    pub fn prepare(&mut self, paths: Paths, known: &[Row]) -> anyhow::Result<()> {
        self.paths = Some(paths);
        for base in (0..self.len()).step_by(PAGE).take(2) {
            let (slots, open) = self.page_slots(base)?;
            let missing: Vec<_> = slots
                .iter()
                .copied()
                .filter(|s| !known.iter().any(|r| r.id == s.id))
                .collect();
            let mut rows = if missing.is_empty() {
                Default::default()
            } else {
                self.index.rows(&missing)?
            };
            rows.extend(known.iter().cloned().map(|r| (r.id, r)));
            self.pages.push_back((base, Self::items(slots, open, rows)));
        }
        self.index.release_read_cache()
    }

    fn remember(&mut self, base: usize, page: Page) {
        self.pages.push_front((base, page));
        if self.pages.len() > CACHE_PAGES {
            // Keep the opening pages ready when the user returns to this folder.
            let last = self
                .pages
                .iter()
                .rposition(|(pos, _)| *pos >= 2 * PAGE)
                .unwrap_or(CACHE_PAGES);
            self.pages.remove(last);
        }
    }

    pub fn park(&mut self) {
        self.cancel_reads();
        let readers = std::mem::take(&mut self.readers);
        if !readers.lock().unwrap().is_empty() {
            gtk::gio::spawn_blocking(move || drop(readers));
        }
        // Keep the first two pages and thread expansion state, without
        // retaining distant headers for every inactive folder.
        self.pages.retain(|(base, _)| *base < PAGE * 2);
        let _ = self.index.release_read_cache();
    }

    fn cancel_reads(&mut self) {
        for (_, flag) in self.pending.drain() {
            flag.store(true, Ordering::Release);
        }
        self.last_page = None;
    }

    pub fn cached(&mut self, pos: usize) -> Option<Item> {
        let base = pos / PAGE * PAGE;
        let i = self.pages.iter().position(|(start, _)| *start == base)?;
        self.pages.swap(0, i);
        self.pages.front()?.1.get(pos - base)?.clone()
    }

    pub fn request(&mut self, base: usize) -> Option<Load> {
        if base >= self.len() || self.pending.contains_key(&base) || self.pages.iter().any(|(b, _)| *b == base) {
            return None;
        }
        let paths = self.paths.clone()?;
        let positions = match self.index.flat_snapshot() {
            Some(snapshot) => Positions::Flat(snapshot),
            None => {
                let (slots, open) = self
                    .page_slots(base)
                    .inspect_err(|e| log::warn!("Reading list positions: {e:#}"))
                    .ok()?;
                Positions::Indexed(slots, open)
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending.insert(base, cancel.clone());
        Some(Load {
            readers: self.readers.clone(),
            base,
            cancel,
            paths,
            positions,
        })
    }

    pub fn read_ahead(&mut self, pos: usize) -> Option<Load> {
        let base = pos / PAGE * PAGE;
        if self.last_page == Some(base) {
            return None;
        }
        let backwards = self.last_page.replace(base).is_some_and(|old| old > base);
        let next = if backwards {
            base.checked_sub(PAGE)?
        } else {
            base + PAGE
        };
        self.request(next)
    }

    pub fn abandon(&mut self, base: usize, flag: &Arc<AtomicBool>) {
        if self.pending.get(&base).is_some_and(|f| Arc::ptr_eq(f, flag)) {
            self.pending.remove(&base);
        }
    }

    pub fn finish(&mut self, base: usize, flag: &Arc<AtomicBool>, result: anyhow::Result<Page>) -> bool {
        if !self.pending.get(&base).is_some_and(|f| Arc::ptr_eq(f, flag)) {
            return false;
        }
        self.pending.remove(&base);
        if !self.pages.iter().any(|(b, _)| *b == base) {
            let Ok(page) = result.inspect_err(|e| log::warn!("Loading message headers: {e:#}")) else {
                return false;
            };
            self.remember(base, page);
        }
        true
    }

    // Preserve expanded conversations when sync rebuilds this view. The newest
    // message representing the thread may have changed since the last load.
    pub fn restore_open(&mut self, previous: &Self) {
        if previous.opened.is_empty() {
            return;
        }
        let roots: std::collections::HashSet<_> = previous
            .opened
            .iter()
            .filter_map(|o| self.index.locate(o.id).ok().flatten().map(|(_, root, _)| root))
            .collect();
        self.opened = self
            .index
            .groups()
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, id, _)| roots.contains(id))
            .map(|(root, id, count)| Open {
                root,
                id,
                count,
                line: 0,
            })
            .collect();
        self.reindex();
    }

    pub fn line(&mut self, pos: usize) -> Option<Item> {
        if pos >= self.len() {
            return None;
        }
        let base = pos / PAGE * PAGE;
        if let Some(i) = self.pages.iter().position(|(start, _)| *start == base) {
            self.pages.swap(0, i);
        } else {
            let page = self
                .page(base)
                .inspect_err(|e| log::warn!("Reading message list page: {e:#}"))
                .ok()?;
            self.remember(base, page);
        }
        self.pages.front()?.1.get(pos - base)?.clone()
    }

    fn reindex(&mut self) {
        self.added = 0;
        for open in &mut self.opened {
            open.line = open.root + self.added;
            self.added += open.count;
        }
        self.pages.clear();
        self.cancel_reads();
    }

    pub fn set_open(&mut self, item: &Item, open: bool) {
        let Some((pos, id, _)) = self.index.locate(item.row.id).ok().flatten() else {
            return;
        };
        match self.opened.binary_search_by_key(&pos, |o| o.root) {
            Ok(i) if !open => {
                self.opened.remove(i);
            }
            Err(i) if open => self.opened.insert(
                i,
                Open {
                    root: pos,
                    line: 0,
                    id,
                    count: item.count,
                },
            ),
            _ => return,
        }
        self.reindex();
    }

    // Expanded summaries also appear among their own children. Count them
    // once, without paging headers into memory on Select All.
    pub(super) fn selection_count(&self, set: &gtk::Bitset) -> usize {
        let rows = set.size() as usize;
        if rows == self.len() { return rows - self.opened.len(); }
        let duplicates = self.opened.iter().filter(|o| {
            let line = o.line as u32;
            if !set.contains(line) { return false; }
            match set.size_in_range(line + 1, line + o.count as u32) as usize {
                0 => false,
                n if n == o.count => true,
                _ => self.index.summary_offset(o.id).ok().flatten()
                    .is_some_and(|i| set.contains(line + 1 + i as u32)),
            }
        }).count();
        rows - duplicates
    }

    pub(super) fn select_conversations(&mut self, selected: &gtk::Bitset) -> anyhow::Result<gtk::Bitset> {
        let groups = self.index.groups()?;
        let result = selected.copy();
        let mut opened = Vec::new();
        let mut added = 0;
        for (root, id, count) in groups {
            let line = self.root_line(root) as u32;
            let open = self.opened.binary_search_by_key(&root, |o| o.root).is_ok();
            let include = selected.contains(line) ||
                (open && selected.size_in_range(line + 1, line + count as u32) != 0);
            if include || open {
                let start = line + added;
                if !open {
                    result.splice(start + 1, 0, count as u32);
                    added += count as u32;
                }
                if include { result.add_range(start, count as u32 + 1); }
                opened.push(Open { root, line: 0, id, count });
            }
        }
        self.opened = opened;
        self.reindex();
        Ok(result)
    }

    pub fn set_all_open(&mut self, open: bool) {
        self.opened = if open {
            self.index
                .groups()
                .unwrap_or_default()
                .into_iter()
                .map(|(root, id, count)| Open {
                    root,
                    id,
                    count,
                    line: 0,
                })
                .collect()
        } else {
            vec![]
        };
        self.reindex();
    }

    pub fn thread(&self, id: i64) -> Vec<Row> {
        let Some((_, root, _)) = self.index.locate(id).ok().flatten() else {
            return vec![];
        };
        let members = self.index.replies(root, 0, u32::MAX as usize).unwrap_or_default();
        if members.is_empty() {
            return self.index.row(root).ok().flatten().into_iter().collect();
        }
        let mut rows = Vec::with_capacity(members.len());
        for chunk in members.chunks(256) {
            let Ok(mut found) = self.index.rows(chunk) else {
                return vec![];
            };
            for slot in chunk {
                if let Some(mut row) = found.remove(&slot.id) {
                    // Include local read edits while the sync worker persists the flag.
                    if slot.unread {
                        row.flags &= !thurn_core::store::SEEN;
                    } else {
                        row.flags |= thurn_core::store::SEEN;
                    }
                    rows.push(row);
                }
            }
        }
        rows.sort_by_key(|r| (r.date, r.id));
        rows
    }

    // Translate a root splice into visible GTK lines, including any expanded
    // conversations. Pages and prefetches are keyed by the previous positions.
    fn splice(&mut self, old_roots: usize, span: Splice) -> ItemsChanged {
        let start = self.root_line(span.prefix);
        let end = self.root_line(old_roots - span.suffix);
        let mut opened = Vec::new();
        for mut o in self.opened.drain(..) {
            if o.root >= old_roots - span.suffix {
                o.root = self.index.roots - (old_roots - o.root);
            } else if o.root >= span.prefix {
                let position = self.index.locate(o.id).ok().flatten().or_else(|| {
                    self.index.locate(*span.survivors.get(&o.id)?).ok().flatten()
                });
                let Some((root, id, _)) = position else {
                    continue;
                };
                let Some(slot) = self.index.root_page(root, 1).ok().and_then(|v| v.into_iter().next()) else {
                    continue;
                };
                if slot.count <= 1 {
                    continue;
                }
                o.root = root;
                o.id = id;
                o.count = slot.count;
            }
            opened.push(o);
        }
        opened.sort_unstable_by_key(|o| o.root);
        opened.dedup_by_key(|o| o.root);
        self.opened = opened;
        self.reindex();
        let new_end = self.root_line(self.index.roots - span.suffix);
        (start as u32, (end - start) as u32, (new_end - start) as u32)
    }

    pub fn visibility(&mut self, ids: &[i64], hide: bool) -> anyhow::Result<Option<ItemsChanged>> {
        let old = self.index.roots;
        let span = if hide { self.index.hide(ids)? } else { self.index.unhide(ids)? };
        Ok(span.map(|s| self.splice(old, s)))
    }

    pub fn refresh_since(
        &mut self,
        seq: i64,
        live: impl Iterator<Item = i64>,
    ) -> anyhow::Result<Option<Refresh<ItemsChanged>>> {
        let cached = self
            .pages
            .iter()
            .flat_map(|(_, page)| page.iter().flatten().map(|item| item.row.id))
            .chain(live)
            .collect();
        let old = self.index.roots;
        let Some((next, rows, span)) = self.index.refresh_since(seq, &cached)? else {
            return Ok(None);
        };
        let splice = span.map(|s| self.splice(old, s));
        if next != seq {
            // A prefetch started before this snapshot may still contain old headers.
            self.cancel_reads();
        }
        Ok(Some((next, rows, splice)))
    }

    pub fn update(&mut self, row: &Row) -> Option<(i64, bool)> {
        self.cancel_reads();
        let summary = self
            .index
            .set_member_unread(row.id, row.flags & thurn_core::store::SEEN == 0)
            .inspect_err(|e| log::warn!("Updating thread unread count: {e:#}"))
            .ok()
            .flatten();
        for (_, page) in &mut self.pages {
            for item in page.iter_mut().flatten() {
                item.apply_header(row, summary);
            }
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurn_core::{
        Paths,
        store::{Store, browse::SortKey, parse_header},
    };

    #[test]
    fn backfill_keeps_the_index_and_invalidates_stale_prefetch() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("thurn-refresh-test-{}", std::process::id()));
        let paths = Paths {
            config_file: dir.join("config.toml"),
            data_dir: dir.clone(),
        };
        let writer = Store::open(&paths)?;
        let folder = writer.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        let other = writer.upsert_folder("b", "INBOX", None, Some("inbox"), true)?;
        let headers: Vec<_> = (1..=1024)
            .map(|uid| {
                let mut h = parse_header(uid, b"Subject: Test\r\n\r\n", Some(uid as i64), 42, 1);
                h.message_id = Some(uid.to_string());
                if uid == 1024 {
                    h.refs = "1".into();
                }
                h
            })
            .collect();
        writer.insert_headers(folder, &headers)?;
        let build = |sort| Browse::new(Store::open_reader(&paths)?, &[folder], true, sort, &[]);
        let mut page = Paged::new(build(None)?);
        page.prepare(paths.clone(), &[])?;
        let stale = page.read_ahead(PAGE).unwrap();
        assert!(!page.pending.is_empty());
        let seq = writer.change_seq()?;
        writer.insert_headers(other, &headers[..1])?;
        writer.transaction(|s| {
            for id in 2..=700 {
                s.set_flag(id, thurn_core::store::FLAGGED, true)?;
            }
            Ok(())
        })?;
        let body = b"Subject: Test\r\n\r\nBody";
        writer.store_body(folder, 1024, body)?;
        writer.store_body(folder, 850, body)?;
        writer.store_body(folder, 810, body)?;
        writer.set_flag(1, thurn_core::store::SEEN, false)?;
        let (seq, rows, span) = page.refresh_since(seq, [810].into_iter())?.expect("no reordering");
        assert!(page.pending.is_empty());
        assert!(stale.cancel.load(Ordering::Acquire));
        let mut changed = rows.iter().map(|row| row.id).collect::<Vec<_>>();
        changed.sort_unstable();
        assert_eq!(changed, [1, 810, 1024]); // folded reply, live uncached row, cached root
        assert!(span.is_none());
        for row in rows {
            page.update(&row);
        }
        let top = page.line(0).unwrap();
        assert!(top.row.has_body && top.thread_unread);
        assert!(page.line(174).unwrap().row.has_body);
        let mut status = build(Some((SortKey::Status, true)))?;
        writer.set_flag(1, thurn_core::store::SEEN, true)?;
        assert!(status.refresh_since(seq, &Default::default())?.is_none());
        let (seq, rows, span) = page.refresh_since(seq, std::iter::empty())?.unwrap();
        assert!(span.is_none());
        for row in rows {
            page.update(&row);
        }
        assert!(!page.line(0).unwrap().thread_unread);
        writer.discard(700)?;
        let (seq, _, span) = page.refresh_since(seq, std::iter::empty())?.unwrap();
        assert_eq!(span, Some((324, 1, 0)));
        assert_eq!(page.line(324).unwrap().row.id, 699);
        writer.insert_headers(folder, &[parse_header(1025, body, Some(2048), 42, 0)])?;
        let (_, _, span) = page.refresh_since(seq, std::iter::empty())?.unwrap();
        assert_eq!(span, Some((0, 0, 1)));
        assert_eq!(page.line(0).unwrap().row.id, writer.ids_for_uids(folder, &[1025])?[0]);
        drop((status, page, writer));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn search_pages_past_the_old_limit_without_loading_every_header() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("thurn-search-test-{}", std::process::id()));
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let writer = Store::open(&paths)?;
        let folder = writer.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        let other = writer.upsert_folder("b", "INBOX", None, Some("inbox"), true)?;
        let raw = b"Subject: Project update\r\n\r\n";
        let headers = (1..=5100).map(|uid| parse_header(uid, raw, Some(uid as i64), uid, 0)).collect::<Vec<_>>();
        writer.insert_headers(folder, &headers)?;
        writer.insert_headers(other, &headers[..1])?;
        let search = |folders: &[i64], q, sort, hide: &[i64]| {
            Browse::search(Store::open_reader(&paths)?, folders, q, sort, hide)
        };
        let mut page = Paged::new(search(&[folder], "project is:unread", None, &[])?);
        page.prepare(paths.clone(), &[])?;
        assert_eq!(page.len(), 5100);
        assert_eq!(page.pages.len(), 2);
        assert_eq!(page.line(0).unwrap().row.id, 5100);
        assert_eq!(page.line(5001).unwrap().row.id, 99);
        assert_eq!(page.line(5099).unwrap().row.id, 1);
        assert!(page.pages.len() <= CACHE_PAGES);
        assert_eq!(page.index.locate(99)?.unwrap().0, 5001);
        assert_eq!(page.index.neighbor(Some(99), true, false, false)?, Some(98));
        assert_eq!(search(&[folder, other], "account:b", None, &[])?.messages, 1);
        assert_eq!(search(&[], "project", None, &[])?.messages, 0);
        let sorted = search(&[folder], "subject:proj", Some((SortKey::Size, true)), &[1])?;
        assert_eq!(sorted.root_page(0, 1)?[0].id, 2);
        assert_eq!(sorted.messages, 5099);
        drop((page, sorted, writer));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn distant_pages_and_threads_keep_their_positions_with_a_bounded_cache() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("thurn-page-test-{}", std::process::id()));
        let paths = Paths {
            config_file: dir.join("config.toml"),
            data_dir: dir.clone(),
        };
        let writer = Store::open(&paths)?;
        let folder = writer.upsert_folder("test", "INBOX", None, Some("inbox"), true)?;
        let headers: Vec<_> = (1..=1024)
            .map(|n| {
                let mut h = parse_header(n, b"Subject: Test\r\n\r\n", Some(n as i64), n, 1);
                h.message_id = Some(n.to_string());
                h.subject = format!("{n:04}");
                if n == 961 {
                    h.refs = "1".into();
                }
                if n == 962 || n == 2 {
                    h.refs = "missing".into();
                }
                h
            })
            .collect();
        writer.insert_headers(folder, &headers)?;
        let build = |sort| Browse::new(Store::open_reader(&paths)?, &[folder], true, sort, &[]);
        let mut p = Paged::new(build(None)?);
        assert_eq!(p.index.messages, 1024);
        assert_eq!(p.len(), 1022);
        assert!(p.pages.is_empty());
        p.prepare(paths.clone(), &[])?;
        assert_eq!(p.pages.len(), 2);
        let load = p.read_ahead(PAGE).expect("next page scheduled");
        assert_eq!(load.base, 2 * PAGE);
        let flag = load.cancel.clone();
        let page = load.run()?;
        assert!(p.finish(2 * PAGE, &flag, Ok(page.clone())));
        assert_eq!(p.readers.lock().unwrap().len(), 1);
        flag.store(true, Ordering::Release);
        let mut reused = p.request(3 * PAGE).unwrap();
        // Opening another connection here would fail. Also verify the old
        // cancellation token doesn't interrupt the next request.
        reused.paths.data_dir = dir.join("absent");
        let token = reused.cancel.clone();
        assert!(p.finish(3 * PAGE, &token, reused.run()));
        assert_eq!(p.readers.lock().unwrap().len(), 1);
        assert_eq!(page[0].as_ref().unwrap().row.id, p.line(2 * PAGE).unwrap().row.id);
        for i in (0..p.len()).step_by(PAGE) {
            assert!(p.line(i).is_some());
        }
        assert_eq!(p.pages.len(), CACHE_PAGES);
        assert_eq!(p.line(p.len() - 1).unwrap().row.id, 3);
        assert!(p.line(p.len()).is_none());
        p.park();
        assert!(p.readers.lock().unwrap().is_empty());
        assert_eq!(p.pages.len(), 2);
        assert!(p.pages.iter().all(|(key, _)| *key < 2 * PAGE));
        let a = p.line(62).unwrap();
        let b = p.line(63).unwrap();
        assert_eq!((a.row.id, a.count, b.row.id, b.count), (962, 2, 961, 2));
        assert_eq!(p.index.neighbor(Some(962), true, false, true)?, Some(1));
        assert_eq!(p.index.neighbor(Some(961), false, false, true)?, Some(2));
        assert!(matches!(p.place(1), Some(Place::Reply(961, 0, None))));
        // Both representations of the newest message and a folded member share
        // one unread aggregate. It must survive page eviction and repeated sync.
        let mut newest = b.row.clone();
        let mut older = p.index.row(1)?.unwrap();
        for row in [&mut newest, &mut older] {
            row.flags &= !thurn_core::store::SEEN;
            p.update(row);
        }
        newest.flags |= thurn_core::store::SEEN;
        p.update(&newest);
        assert!(p.line(63).unwrap().thread_unread);
        older.flags |= thurn_core::store::SEEN;
        p.update(&older);
        p.update(&older);
        p.pages.clear();
        assert!(!p.line(63).unwrap().thread_unread);
        p.set_open(&a, true);
        p.set_open(&b, true);
        assert_eq!(
            (62..69).map(|i| p.line(i).unwrap().row.id).collect::<Vec<_>>(),
            [962, 2, 962, 961, 1, 961, 960]
        );
        assert!(matches!(p.place(1), Some(Place::Reply(961, 0, Some(66)))));
        p.set_open(&a, false);
        assert!(matches!(p.place(1), Some(Place::Reply(961, 0, Some(64)))));
        let mut sorted = Paged::new(build(Some((SortKey::Subject, true)))?);
        sorted.restore_open(&p);
        assert_eq!(sorted.line(0).unwrap().row.id, 3);
        assert!(matches!(sorted.place(1), Some(Place::Reply(961, 0, Some(_)))));
        p.set_all_open(false);
        assert_eq!(p.len(), 1022);
        let new = parse_header(1025, b"Subject: New\r\n\r\n", Some(2048), 1, 0);
        writer.insert_headers(folder, &[new])?;
        assert_eq!(p.line(0).unwrap().row.id, 1024);
        let refreshed = Paged::new(build(None)?);
        assert_eq!(refreshed.index.root_page(0, 1)?[0].id, 1025);
        drop((p, sorted, refreshed, writer));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
