//! Shared first-screen headers for date-ordered folders and All Inboxes.
//! Keep complete views only for recently visited folders.
use super::{Gui, RowLoad, SEARCH_LIMIT, list::PreparedRows};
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
    views: VecDeque<(Key, Loaded)>,
}

impl Cache {
    pub fn take(&mut self, key: &Key, store: &Store) -> Option<Loaded> {
        let i = self.views.iter().position(|(k, _)| k == key)?;
        let (_, data) = self.views.remove(i)?;
        if store.folder_revision(&key.folders).ok() == Some(data.stamp.revision) {
            return Some(data);
        }
        data.rows.discard();
        None
    }

    pub fn put(&mut self, key: Key, data: Loaded) {
        self.remove_if(|k| k == &key);
        self.views.push_front((key, data));
        if self.views.len() > MAX_VIEWS
            && let Some((_, old)) = self.views.pop_back()
        {
            old.rows.discard();
        }
    }

    pub fn remove_if(&mut self, predicate: impl Fn(&Key) -> bool) {
        let mut i = 0;
        while i < self.views.len() {
            if predicate(&self.views[i].0) {
                self.views.remove(i).unwrap().1.rows.discard();
            } else {
                i += 1;
            }
        }
    }
}

impl Key {
    fn load(
        &self,
        paths: Paths,
        q: &str,
        everywhere: bool,
        hide: &[i64],
        names: &HashMap<i64, (String, String)>,
        cancelled: Arc<AtomicBool>,
        opening: Option<(i64, Vec<thurn_core::store::Row>)>,
    ) -> anyhow::Result<Loaded> {
        let mut store = Store::open_reader(&paths)?;
        store.cancel_reads_when(cancelled.clone())?;
        let seq = store.change_seq()?;
        let revision = store.folder_revision(&self.folders)?;
        if q.is_empty() && (opening.is_some() || store.folder_count(&self.folders)? > 128) {
            let index = Browse::new(store, &self.folders, self.threaded, self.sort, hide)?;
            let count = index.messages;
            let known = match opening {
                Some((version, rows)) if version == revision && index.folder_revision(&self.folders)? == version => rows,
                _ => Vec::new(),
            };
            return Ok(Loaded {
                rows: PreparedRows::paged(index, paths, &known)?,
                stamp: Stamp { count, seq, revision },
            });
        }
        let mut rows = if q.is_empty() {
            store.list(&self.folders)?
        } else {
            // The mailbox map contains only enabled accounts in this profile.
            let all: Vec<i64>;
            let folders = if everywhere {
                all = names.keys().copied().collect();
                &all
            } else {
                &self.folders
            };
            store.search(q, Some(folders), SEARCH_LIMIT)?
        };
        anyhow::ensure!(!cancelled.load(Ordering::Relaxed), "list load cancelled");
        if !hide.is_empty() {
            rows.retain(|r| !hide.contains(&r.id));
        }
        let count = rows.len();
        Ok(Loaded {
            rows: PreparedRows::build(rows, self.threaded && q.is_empty(), self.sort, names),
            stamp: Stamp { count, seq, revision },
        })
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
        let folders = self.folder_list.borrow();
        let cfg = self.cfg();
        let enabled: HashSet<_> = cfg.mailbox_names().collect();
        let mut eligible: Vec<_> = folders
            .iter()
            .filter(|f| f.selectable && f.total > 0 && enabled.contains(f.account.as_str()))
            .collect();
        eligible.sort_by_key(|f| (f.special.as_deref() != Some("inbox"), f.special.is_none(), f.total));
        *self.warm_queue.borrow_mut() = eligible
            .into_iter()
            .take(thurn_core::store::browse::OPENING_FOLDERS)
            .map(|f| f.id)
            .collect();
        self.folder_cache
            .borrow_mut()
            .remove_if(|k| k.sort != self.list.sort_order() || k.threaded != self.threaded.get());
        self.warm_next();
    }

    pub(super) fn warm_next(&self) {
        if self.warm_load.get() || (self.row_load.borrow().is_some() && !self.opening_visible.get()) {
            return;
        }
        let ascending = match self.list.sort_order() {
            None => false,
            Some((SortKey::Date, ascending)) => ascending,
            _ => return,
        };
        let mut queue = self.warm_queue.borrow_mut();
        let n = queue.len().min(8);
        if n == 0 {
            return;
        }
        let folders: Vec<_> = queue.drain(..n).collect();
        let cache = self.opening_cache.clone();
        let paths = self.paths.clone();
        let weak = self.weak.clone();
        self.warm_load.set(true);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || -> anyhow::Result<()> {
                let store = Store::open_reader(&paths)?;
                for id in folders {
                    cache.warm(&store, id, ascending)?;
                }
                Ok(())
            })
            .await;
            if let Some(g) = weak.upgrade() {
                g.warm_load.set(false);
                if let Ok(Err(e)) = result {
                    log::debug!("Folder header prefetch: {e:#}");
                }
                g.warm_next();
            }
        });
    }

    pub(super) fn start_load(&self, spec: Key, key: Option<Key>, q: String, everywhere: bool, hide: Vec<i64>, opening: bool) -> RowLoad {
        let cancelled = Arc::new(AtomicBool::new(false));
        let token = cancelled.clone();
        let weak = self.weak.clone();
        let paths = self.paths.clone();
        let names = self.list.mailboxes.borrow().clone();
        let cache = self.opening_cache.clone();
        glib::spawn_future_local(async move {
            let mut seed = None;
            let date_order = match spec.sort {
                None => Some(false),
                Some((SortKey::Date, ascending)) => Some(ascending),
                _ => None,
            };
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
                        g.row_load.take();
                        g.install_loaded(
                            Loaded {
                                rows: prepared,
                                stamp: Stamp { count, seq, revision },
                            },
                            key,
                        );
                        g.warm_next();
                        return;
                    }
                    g.refilling.set(true);
                    g.list.install(prepared, &[]).discard();
                    g.refilling.set(false);
                    g.opening_visible.set(true);
                    g.count.set_text(&format!("Showing {count} messages · loading full list…"));
                    log::debug!("Opening headers displayed for {} folders", spec.folders.len());
                    g.warm_next();
                }
            }
            let flag = token.clone();
            let result = gio::spawn_blocking(move || spec.load(paths, &q, everywhere, &hide, &names, flag, seed))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Message loader stopped")));
            let Some(g) = weak.upgrade() else { return };
            if token.load(Ordering::Relaxed) {
                return;
            }
            g.row_load.take();
            match result {
                Ok(data) => g.install_loaded(data, key),
                Err(e) => {
                    g.list_spinner.stop();
                    g.count.set_text(if g.opening_visible.get() { "Full list unavailable" } else { "" });
                    g.set_status(&format!("Message list: {e:#}"), true);
                }
            }
            g.warm_next();
        });
        RowLoad { cancelled }
    }

    pub(super) fn install_loaded(&self, data: Loaded, key: Option<Key>) {
        let Loaded { rows, stamp } = data;
        let Stamp { count, seq, .. } = stamp;
        self.last_reload.set(Instant::now());
        let keep = self.list.selected_all().iter().map(|r| r.id).collect::<Vec<_>>();
        self.refilling.set(true);
        self.list.install(rows, &keep).discard();
        if let Some(id) = self.select_after_load.take() {
            self.list.go_to(id);
        }
        self.refilling.set(false);
        if let Some(k) = &key
            && self.store.folder_revision(&k.folders).ok() != Some(stamp.revision)
        {
            self.dirty_rows.set(true);
        }
        *self.active_folder.borrow_mut() = key.map(|k| (k, stamp));
        let was_opening = self.opening_visible.replace(false);
        self.show_selected(was_opening);
        if was_opening {
            for window in self.message_windows.borrow().iter().filter_map(|w| w.upgrade()) {
                if self.list.contains_id(window.id()) {
                    window.body_ready(self, window.id());
                }
            }
        }
        self.seq.set(seq);
        let limited = !self.query().is_empty() && count >= SEARCH_LIMIT;
        self.list_spinner.stop();
        self.count
            .set_text(&format!("{count} messages{}", if limited { " (first)" } else { "" }));
    }
}
