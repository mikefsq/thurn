//! Shared first-screen headers for date-ordered folders and All Inboxes.
//! Keep complete views only for recently visited folders.
use super::{Gui, RowLoad, list::{PreparedRows, SavedView}};
use gtk::{gio, glib};
use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
pub(super) use thurn_app::mailbox::loading::*;
use thurn_store::store::{Store, browse::Opening};

const MAX_VIEWS: usize = 8;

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
            let mut queued = self.rows.warm_queue.borrow_mut().next_folders();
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
                    g.feedback.hide();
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
                    g.list_failed(&e);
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
        let top = self.list.near_top();
        if self.rows.opening_visible.get() {
            self.list.finish_opening(rows, &keep).discard();
        } else {
            self.list.install(rows, &keep).discard();
        }
        self.list.show_arrivals(top);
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
        self.show_count(count);
    }
}
