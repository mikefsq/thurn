//! View lifetime and patch decisions. Each UI supplies its own parked rows.
use super::*;
use crate::{config::Config, store::Folder};
use std::collections::HashSet;
pub trait Parked: Sized {
    fn available(&self) -> bool;
    fn discard(self) {}
}
pub struct Views<T>(VecDeque<(Key, T, Stamp)>);
impl<T> Default for Views<T> {
    fn default() -> Self {
        Self(VecDeque::new())
    }
}
impl<T: Parked> Views<T> {
    pub fn take(&mut self, key: &Key) -> Option<(T, Stamp)> {
        let i = self.0.iter().position(|(k, _, _)| k == key)?;
        let (_, rows, stamp) = self.0.remove(i)?;
        if rows.available() {
            return Some((rows, stamp));
        }
        rows.discard();
        None
    }
    pub fn put(&mut self, key: Key, rows: T, stamp: Stamp) {
        self.remove_if(|k| *k == key);
        self.0.push_front((key, rows, stamp));
        if self.0.len() > 8
            && let Some((_, rows, _)) = self.0.pop_back()
        {
            rows.discard();
        }
    }
    pub fn remove_if(&mut self, which: impl Fn(&Key) -> bool) {
        // Invalidate through discard so large row sets can be released off the UI thread.
        for i in (0..self.0.len()).rev() {
            if which(&self.0[i].0) {
                let (_, rows, _) = self.0.remove(i).unwrap();
                rows.discard();
            }
        }
    }
}

impl Stamp {
    /// Read the sequence first so a concurrent change cannot be skipped.
    pub fn reusable(
        &self,
        store: &Store,
        key: &Key,
        patch: impl FnOnce() -> Option<i64>,
    ) -> Option<(i64, i64)> {
        let latest = store.change_seq().ok();
        let revision = store.folder_revision(&key.folders).ok();
        let seq = if revision == Some(self.revision) {
            latest.unwrap_or(self.seq)
        } else {
            date_order(key.sort)?;
            patch()?
        };
        Some((seq, revision.unwrap_or(self.revision)))
    }
}

/// A rejected or offline move may have no change-log entry.
pub fn reconcile_moves(store: &Store, pending: &[i64], folders: &[i64]) -> bool {
    pending.iter().any(|id| match store.folder_of(*id) {
        Ok(Some(folder)) => folders.contains(&folder),
        Ok(None) => false,
        Err(_) => true,
    })
}

pub struct Patch {
    pub seq: i64,
    pub rows: Vec<Row>,
    pub gone: Vec<i64>,
}
impl Patch {
    /// None requests a full background reload. Avoid a large quadratic scan.
    pub fn read(
        store: &Store,
        seq: i64,
        len: usize,
        folders: impl FnOnce() -> Vec<i64>,
    ) -> Option<Self> {
        let (seq, ids) = store.changes_since(seq, 500).ok()??;
        if ids.len().saturating_mul(len) > 2_000_000 {
            return None;
        }
        let mut patch = Self {
            seq,
            rows: vec![],
            gone: vec![],
        };
        if !ids.is_empty() {
            let folders: HashSet<_> = folders().into_iter().collect();
            for id in ids {
                match store.row(id).ok()? {
                    Some(row) if folders.contains(&row.folder_id) => patch.rows.push(row),
                    _ => patch.gone.push(id),
                }
            }
        }
        Some(patch)
    }
}
impl Warmup {
    pub fn plan_inboxes(&mut self, ascending: bool, cfg: &Config, folders: &[Folder]) {
        let enabled: HashSet<_> = cfg.mailbox_names().collect();
        let inboxes = folders
            .iter()
            .filter(|f| {
                f.special.as_deref() == Some("inbox")
                    && f.selectable
                    && f.total > 0
                    && enabled.contains(f.account.as_str())
            })
            .map(|f| f.id)
            .collect();
        self.plan(ascending, inboxes);
    }

    pub fn hover(&mut self, id: i64, cfg: &Config, folders: &[Folder]) -> bool {
        if !folders.iter().any(|f| {
            f.id == id
                && f.selectable
                && f.total > 0
                && cfg.mailbox_names().any(|name| name == f.account)
        }) {
            return false;
        }
        self.hovered = Some(id);
        true
    }

    pub fn next_inactive(&mut self, active: &[i64]) -> Option<Vec<i64>> {
        loop {
            let mut queued = self.next_folders();
            if queued.is_empty() {
                return None;
            }
            queued.retain(|id| !active.contains(id));
            if !queued.is_empty() {
                return Some(queued);
            }
        }
    }
}
pub fn warm(
    paths: &Paths,
    cache: &browse::OpeningCache,
    folders: Vec<i64>,
    ascending: bool,
) -> anyhow::Result<()> {
    let store = Store::open_reader(paths)?;
    let timer = crate::profile::Timer::start();
    let count = folders.len();
    for id in folders {
        cache.warm(&store, id, ascending)?;
    }
    timer.record("folder_prefetch", count);
    Ok(())
}

#[test]
fn prefetch_skips_visible_hover_and_continues_to_other_inboxes() {
    let mut queue = Warmup::default();
    queue.plan(false, vec![1, 2, 3]);
    queue.hovered = Some(1);
    assert_eq!(queue.next_inactive(&[1, 3]), Some(vec![2]));
    assert_eq!(queue.next_inactive(&[1, 3]), None);
}

use std::{
    cell::Cell,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Refresh {
    last: Cell<Option<Instant>>,
    retry: Cell<Option<(usize, Instant)>>,
}

#[derive(Debug, PartialEq)]
pub enum Update {
    Wait,
    Reload,
    Show,
}

impl Refresh {
    pub fn reset(&self) {
        self.retry.set(None);
    }
    pub fn pending(&self) -> bool {
        self.retry.get().is_some()
    }
    pub fn loaded(&self) {
        self.last.set(Some(Instant::now()));
    }
    fn after(&self, d: Duration) -> Instant {
        self.last.get().map_or_else(Instant::now, |at| at + d)
    }
    pub fn due(&self) -> Instant {
        self.retry
            .get()
            .map_or_else(|| self.after(Duration::from_millis(700)), |(_, due)| due)
    }
    fn checks_due(&self) -> Instant {
        self.after(Duration::from_secs(5))
    }
    pub fn deadline(&self, dirty: bool, loading: bool, checks: &AtomicBool) -> Option<Instant> {
        let rows = (dirty && !loading).then(|| self.due());
        let scans = checks.load(Ordering::Acquire).then(|| self.checks_due());
        rows.into_iter().chain(scans).min()
    }
    pub fn ready(&self, dirty: &Cell<bool>, loading: bool, checks: &AtomicBool) -> bool {
        if self.checks_due() <= Instant::now() && checks.swap(false, Ordering::AcqRel) {
            dirty.set(true);
        }
        dirty.get() && !loading && self.due() <= Instant::now()
    }
    pub fn update(
        &self,
        dirty: &Cell<bool>,
        loading: bool,
        search: bool,
        patch: impl FnOnce() -> bool,
    ) -> Update {
        if loading {
            dirty.set(true);
            return Update::Wait;
        }
        if self
            .retry
            .get()
            .is_some_and(|(_, due)| Instant::now() < due)
        {
            return Update::Wait;
        }
        if search || !patch() {
            Update::Reload
        } else if self.pending() {
            Update::Wait
        } else {
            Update::Show
        }
    }
    /// A busy shared thread index rolls back its write. Keep the previous rows
    /// and sequence until retry. Other failures require a fresh load.
    pub fn paged(
        &self,
        result: anyhow::Result<Option<i64>>,
        shared: bool,
        dirty: &Cell<bool>,
        seq: &Cell<i64>,
        wake: impl FnOnce(Instant),
    ) -> Update {
        let retries = self.retry.take().map_or(0, |(n, _)| n);
        match result {
            Ok(Some(next)) => {
                seq.set(next);
                dirty.set(false);
                self.loaded();
                Update::Show
            }
            Ok(None) => Update::Reload,
            Err(error) => {
                if shared && let Some(delay) = browse::thread_patch_retry(&error, retries) {
                    let due = Instant::now() + delay;
                    self.retry.set(Some((retries + 1, due)));
                    dirty.set(true);
                    wake(due);
                    return Update::Wait;
                }
                log::warn!("Refreshing message pages: {error:#}");
                Update::Reload
            }
        }
    }
}

#[test]
fn refreshing_waits_for_load_and_reloads_search_results() {
    let timing = Refresh::default();
    let dirty = Cell::new(false);
    assert_eq!(
        timing.update(&dirty, true, false, || unreachable!()),
        Update::Wait
    );
    assert!(dirty.get());
    assert_eq!(
        timing.update(&dirty, false, true, || unreachable!()),
        Update::Reload
    );
    let seq = Cell::new(8);
    assert_eq!(
        timing.paged(Ok(Some(12)), true, &dirty, &seq, |_| unreachable!()),
        Update::Show
    );
    assert_eq!(seq.get(), 12);
    assert!(!dirty.get());
    assert_eq!(timing.deadline(false, false, &AtomicBool::new(false)), None);
}

/// Changes to sent mail can affect a conversation in another folder.
pub fn stale(
    store: &Store,
    folder: Option<i64>,
    seq: i64,
    contains: impl FnOnce(i64) -> bool,
    search: bool,
) -> bool {
    match folder {
        Some(id) => search || contains(id),
        None => store.change_seq().is_ok_and(|next| next != seq),
    }
}
