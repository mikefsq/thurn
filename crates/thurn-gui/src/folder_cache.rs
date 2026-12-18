//! Shared first-screen headers for date-ordered folders and All Inboxes.
//! Keep complete views only for recently visited folders.
use super::{Gui, RowLoad, list::{PreparedRows, SavedView}};
use gtk::{gio, glib};
use std::collections::VecDeque;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use thurn_core::store::{Store, browse::SortKey};
use thurn_core::{
    Paths,
    store::browse::{Browse, Opening},
};

const MAX_VIEWS: usize = 8;

#[derive(Clone, PartialEq)]
pub(super) struct Key {
    pub folders: Vec<i64>,
    pub threaded: bool,
    pub sort: Option<(SortKey, bool)>,
}

pub(super) struct Loaded {
    pub rows: PreparedRows,
    pub stamp: Stamp,
}

#[derive(Clone, Copy)]
pub(super) struct Stamp {
    pub count: usize,
    pub seq: i64,
    pub revision: i64,
}

#[derive(Default)]
pub(super) struct Cache {
    views: VecDeque<(Key, SavedView, Stamp)>,
}

impl Cache {
    pub fn take(&mut self, key: &Key) -> Option<(SavedView, Stamp)> {
        let i = self.views.iter().position(|(k, _, _)| k == key)?;
        let (_, view, stamp) = self.views.remove(i)?;
        view.available().then_some((view, stamp))
    }

    pub fn put(&mut self, key: Key, view: SavedView, stamp: Stamp) {
        self.remove_if(|k| k == &key);
        self.views.push_front((key, view, stamp));
        self.views.truncate(MAX_VIEWS);
    }

    pub fn remove_if(&mut self, predicate: impl Fn(&Key) -> bool) {
        self.views.retain(|(key, _, _)| !predicate(key));
    }
}

enum LoadMode {
    Folder { publish: bool },
    Search { query: String, everywhere: bool },
}

impl Key {
    fn load(
        self,
        paths: Paths,
        mode: LoadMode,
        hide: &[i64],
        names: &HashMap<i64, (String, String)>,
        cancelled: Arc<AtomicBool>,
        opening: Option<(i64, Vec<thurn_core::store::Row>)>,
    ) -> anyhow::Result<Loaded> {
        let publish = self.threaded && matches!(mode, LoadMode::Folder { publish: true });
        let mut store = if publish { Store::open_browser(&paths)? } else { Store::open_reader(&paths)? };
        store.cancel_reads_when(cancelled.clone())?;
        let index = match mode {
            LoadMode::Search { query, everywhere } => {
                // Only enabled accounts appear in the mailbox map.
                let folders = if everywhere { names.keys().copied().collect() } else { self.folders };
                Browse::search(store, &folders, &query, self.sort, hide)?
            }
            LoadMode::Folder { .. } if opening.is_some() || store.folder_count(&self.folders)? > 128 => {
                Browse::new(store, &self.folders, self.threaded, self.sort, hide)?
            }
            LoadMode::Folder { .. } => {
                let seq = store.change_seq()?;
                let revision = store.folder_revision(&self.folders)?;
                let mut rows = store.list(&self.folders)?;
                anyhow::ensure!(!cancelled.load(Ordering::Relaxed), "list load cancelled");
                if !hide.is_empty() {
                    rows.retain(|r| !hide.contains(&r.id));
                }
                let count = rows.len();
                return Ok(Loaded {
                    rows: PreparedRows::build(rows, self.threaded, self.sort, names),
                    stamp: Stamp { count, seq, revision },
                });
            }
        };
        let count = index.messages;
        let (seq, revision) = index.snapshot();
        let known = match opening {
            Some((version, rows)) if version == revision => rows,
            _ => Vec::new(),
        };
        Ok(Loaded {
            rows: PreparedRows::paged(index, paths, &known)?,
            stamp: Stamp { count, seq, revision },
        })
    }
}

#[derive(Default)]
pub(super) struct Warmup {
    planned: Option<(bool, Vec<i64>)>,
    inboxes: VecDeque<i64>,
    hovered: Option<i64>,
}

impl Warmup {
    fn plan(&mut self, ascending: bool, mut inboxes: Vec<i64>) {
        inboxes.sort_unstable();
        // Folder counters can change many times during a sync. Do not
        // schedule more work unless the set of inboxes or order changed.
        if self.planned.as_ref().is_some_and(|(a,ids)| *a == ascending && *ids == inboxes) { return; }
        self.inboxes = inboxes.iter().take(thurn_core::store::browse::OPENING_FOLDERS).copied().collect();
        self.planned = Some((ascending, inboxes));
        self.hovered = None;
    }

    fn next(&mut self) -> Vec<i64> {
        if let Some(folder) = self.hovered.take() {
            self.inboxes.retain(|id| *id != folder);
            return vec![folder];
        }
        self.inboxes.drain(..self.inboxes.len().min(4)).collect()
    }
}

fn date_order(sort: Option<(SortKey, bool)>) -> Option<bool> {
    match sort {
        None => Some(false),
        Some((SortKey::Date, ascending)) => Some(ascending),
        _ => None,
    }
}

impl Gui {
    pub(super) fn folder_key(&self, mut folders: Vec<i64>) -> Key {
        folders.sort_unstable();
        Key {
            folders,
            sort: self.list.sort_order(),
            threaded: self.threaded.get(),
        }
    }

    pub(super) fn plan_folder_warmup(&self) {
        let sort = self.list.sort_order();
        self.rows.cache.borrow_mut().remove_if(|k| k.sort != sort || k.threaded != self.threaded.get());
        let Some(ascending) = date_order(sort) else {
            self.rows.warm_queue.take();
            return;
        };
        let cfg = self.cfg();
        let enabled: HashSet<_> = cfg.mailbox_names().collect();
        let inboxes = self.folder_state.list.borrow().iter()
            .filter(|f| f.special.as_deref() == Some("inbox") && f.selectable && f.total > 0 && enabled.contains(f.account.as_str()))
            .map(|f| f.id).collect();
        self.rows.warm_queue.borrow_mut().plan(ascending, inboxes);
        self.warm_next();
    }

    pub(super) fn prefetch_folder(&self, id: i64) {
        if date_order(self.list.sort_order()).is_none() || self.view_folders().contains(&id) { return; }
        let cfg = self.cfg();
        if self.folder_state.list.borrow().iter().any(|f| f.id == id && f.selectable && f.total > 0
            && cfg.mailbox_names().any(|name| name == f.account)) {
            self.rows.warm_queue.borrow_mut().hovered = Some(id);
            self.warm_next();
        }
    }

    pub(super) fn warm_next(&self) {
        if self.rows.warm_load.get() || self.rows.load.borrow().is_some() { return; }
        let Some(ascending) = date_order(self.list.sort_order()) else { return };
        // A foreground opening already read these folders into the same cache.
        let active = self.view_folders();
        let folders = loop {
            let mut queued = self.rows.warm_queue.borrow_mut().next();
            if queued.is_empty() { return; }
            queued.retain(|id| !active.contains(id));
            if !queued.is_empty() { break queued; }
        };
        let cache = self.rows.opening_cache.clone();
        let paths = self.paths.clone();
        let weak = self.weak.clone();
        self.rows.warm_load.set(true);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || -> anyhow::Result<()> {
                let store = Store::open_reader(&paths)?;
                let timer = crate::profile::Timer::start();
                let count = folders.len();
                for id in folders {
                    cache.warm(&store, id, ascending)?;
                }
                timer.record("folder_prefetch",count);
                Ok(())
            })
            .await;
            if let Some(g) = weak.upgrade() {
                g.rows.warm_load.set(false);
                if let Ok(Err(e)) = result {
                    log::debug!("Folder header prefetch: {e:#}");
                }
                g.warm_next();
            }
        });
    }

    pub(super) fn start_load(&self, spec: Key, key: Option<Key>, q: String, everywhere: bool, hide: Vec<i64>, opening: bool) -> RowLoad {
        let timer = crate::profile::Timer::start();
        let cancelled = Arc::new(AtomicBool::new(false));
        let token = cancelled.clone();
        let weak = self.weak.clone();
        let paths = self.paths.clone();
        // A same-folder refresh must leave the displayed order intact until
        // GTK restores selection, open threads and the scroll anchor. Use
        // private positions for that refresh and republish on a later open.
        let mode = if q.is_empty() {
            LoadMode::Folder { publish: !self.list.uses_shared_order() }
        } else {
            LoadMode::Search { query: q, everywhere }
        };
        let names = self.list.mailboxes.borrow().clone();
        let cache = self.rows.opening_cache.clone();
        glib::spawn_future_local(async move {
            let mut seed = None;
            let date_order = date_order(spec.sort);
            if opening
                && key.is_some()
                && let Some(ascending) = date_order
            {
                let folders = spec.folders.clone();
                let paths = paths.clone();
                let flag = token.clone();
                let result = gio::spawn_blocking(move || {
                    let mut store = Store::open_reader(&paths)?;
                    store.cancel_reads_when(flag)?;
                    cache.read(&store, &folders, ascending)
                })
                .await;
                let Some(g) = weak.upgrade() else { return };
                if token.load(Ordering::Relaxed) {
                    return;
                }
                if let Ok(Ok(Opening {
                    rows,
                    complete,
                    seq,
                    revision,
                })) = result
                {
                    let count = rows.len();
                    if !complete {
                        seed = Some((revision, rows.clone()));
                    }
                    let prepared = PreparedRows::build(rows, complete && spec.threaded, spec.sort, &names);
                    if complete {
                        if !g.rows.finish_load(&token) { return; }
                        g.install_loaded(
                            Loaded {
                                rows: prepared,
                                stamp: Stamp { count, seq, revision },
                            },
                            key,
                        );
                        timer.record("folder_complete",count);
                        g.warm_next();
                        return;
                    }
                    g.rows.refilling.set(true);
                    g.list.install(prepared, &[]).discard();
                    g.rows.refilling.set(false);
                    g.rows.opening_visible.set(true);
                    timer.record("folder_opening",count);
                    g.count.set_text(&format!("Showing {count} messages · loading full list…"));
                    log::debug!("Opening headers displayed for {} folders", spec.folders.len());
                    g.warm_next();
                }
            }
            let flag = token.clone();
            let result = gio::spawn_blocking(move || spec.load(paths, mode, &hide, &names, flag, seed))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Message loader stopped")));
            let Some(g) = weak.upgrade() else { return };
            if token.load(Ordering::Relaxed) {
                return;
            }
            if !g.rows.finish_load(&token) { return; }
            match result {
                Ok(data) => {
                    let count = data.stamp.count;
                    g.install_loaded(data, key);
                    timer.record("folder_complete", count);
                }
                Err(e) => {
                    g.rows.select_after_load.set(None);
                    g.list_spinner.stop();
                    g.count.set_text(if g.rows.opening_visible.get() { "Full list unavailable" } else { "" });
                    g.set_status(&format!("Message list: {e:#}"), true);
                }
            }
            g.warm_next();
        });
        RowLoad { cancelled }
    }

    pub(super) fn install_loaded(&self, data: Loaded, key: Option<Key>) {
        let timer = crate::profile::Timer::start();
        let Loaded { rows, stamp } = data;
        let Stamp { count, seq, .. } = stamp;
        self.rows.last_reload.set(Instant::now());
        let keep = self.list.selection_ids(false).unwrap_or_default();
        self.rows.refilling.set(true);
        if self.rows.opening_visible.get() {
            self.list.finish_opening(rows, &keep).discard();
        } else {
            self.list.install(rows, &keep).discard();
        }
        if let Some(id) = self.rows.select_after_load.take() {
            self.list.go_to(id);
        }
        self.rows.refilling.set(false);
        if let Some(k) = &key
            && self.store.folder_revision(&k.folders).ok() != Some(stamp.revision)
        {
            self.rows.dirty.set(true);
            crate::dispatch::wake();
        }
        *self.rows.active.borrow_mut() = key.map(|k| (k, stamp));
        let was_opening = self.rows.opening_visible.replace(false);
        self.show_selected(was_opening);
        if was_opening {
            for window in self.windows.messages.borrow().iter().filter_map(|w| w.upgrade()) {
                if self.list.contains_id(window.id()) {
                    window.body_ready(self, window.id());
                }
            }
        }
        timer.record("list_install",count);
        self.rows.seq.set(seq);
        self.list_spinner.stop();
        self.count.set_text(&format!("{count} messages"));
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warmup_coalesces_updates_and_prioritizes_latest_hover() {
        let mut queue = Warmup::default();
        queue.plan(false, vec![2,1]);
        queue.hovered = Some(4);
        queue.hovered = Some(3);
        assert_eq!(queue.next(), [3]);
        assert_eq!(queue.next(), [1,2]);
        queue.plan(false, vec![1,2]);
        assert!(queue.next().is_empty());
        queue.plan(true, vec![1,2]);
        queue.hovered = Some(2);
        assert_eq!(queue.next(), [2]);
        assert_eq!(queue.next(), [1]);
        assert_eq!(date_order(Some((SortKey::From, false))), None);
    }
}
