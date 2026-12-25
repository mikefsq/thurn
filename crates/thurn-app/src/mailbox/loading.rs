//! Load a folder or search off the main thread, and warm likely next folders.
use super::list::{Mailboxes, PreparedRows};
use crate::{Paths, store::{Row, Store, browse::{self, Browse, SortKey}}};
use std::{collections::VecDeque, sync::{Arc, atomic::{AtomicBool, Ordering}}};

#[derive(Clone, PartialEq)]
pub struct Key {
    pub folders: Vec<i64>,
    pub threaded: bool,
    pub sort: Option<(SortKey, bool)>,
}

pub struct Loaded {
    pub rows: PreparedRows,
    pub stamp: Stamp,
}

#[derive(Clone, Copy)]
pub struct Stamp {
    pub count: usize,
    pub seq: i64,
    pub revision: i64,
}

mod cache;
pub use cache::{Refresh, Update, Views, Parked, Patch, reconcile_moves, stale, warm};

pub enum LoadMode {
    Folder { publish: bool },
    Search { query: String, everywhere: bool },
}

impl Key {
    pub fn load(
        self,
        paths: Paths,
        mode: LoadMode,
        hide: &[i64],
        names: &Mailboxes,
        cancelled: Arc<AtomicBool>,
        opening: Option<(i64, Vec<Row>)>,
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
pub struct Warmup {
    planned: Option<(bool, Vec<i64>)>,
    inboxes: VecDeque<i64>,
    pub hovered: Option<i64>,
}

impl Warmup {
    pub fn plan(&mut self, ascending: bool, mut inboxes: Vec<i64>) {
        inboxes.sort_unstable();
        // Folder counters can change many times during a sync. Do not
        // schedule more work unless the set of inboxes or order changed.
        if self.planned.as_ref().is_some_and(|(a,ids)| *a == ascending && *ids == inboxes) { return; }
        self.inboxes = inboxes.iter().take(browse::OPENING_FOLDERS).copied().collect();
        self.planned = Some((ascending, inboxes));
        self.hovered = None;
    }

    pub fn next_folders(&mut self) -> Vec<i64> {
        if let Some(folder) = self.hovered.take() {
            self.inboxes.retain(|id| *id != folder);
            return vec![folder];
        }
        self.inboxes.drain(..self.inboxes.len().min(4)).collect()
    }
}

pub fn date_order(sort: Option<(SortKey, bool)>) -> Option<bool> {
    match sort {
        None => Some(false),
        Some((SortKey::Date, ascending)) => Some(ascending),
        _ => None,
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
        assert_eq!(queue.next_folders(), [3]);
        assert_eq!(queue.next_folders(), [1,2]);
        queue.plan(false, vec![1,2]);
        assert!(queue.next_folders().is_empty());
        queue.plan(true, vec![1,2]);
        queue.hovered = Some(2);
        assert_eq!(queue.next_folders(), [2]);
        assert_eq!(queue.next_folders(), [1]);
        assert_eq!(date_order(Some((SortKey::From, false))), None);
    }
}
