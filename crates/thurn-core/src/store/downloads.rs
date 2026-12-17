//! A directory timestamp alone cannot distinguish Thurn's own edits from
//! a concurrent external change. Watch an already clean folder from before
//! a delivery or flag rename until the next scan. This is only a hint: never persist it.
use super::*;
#[cfg(target_os = "linux")]
use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use maildir::Snapshot;
use std::sync::{Arc, LazyLock, Mutex, Weak};

/// The UI, download worker and reconciler may each have their own connection.
/// Keep the hints alive only while this profile is open.
pub(super) type Shared = Arc<Mutex<Downloads>>;

pub(super) fn shared(paths: &Paths) -> Shared {
    static PROFILES: LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<Downloads>>>>> =
        LazyLock::new(Default::default);
    let mut profiles = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shared) = profiles.get(&paths.data_dir).and_then(Weak::upgrade) {
        return shared;
    }
    profiles.retain(|_, weak| weak.strong_count() > 0);
    let shared = Shared::default();
    profiles.insert(paths.data_dir.clone(), Arc::downgrade(&shared));
    shared
}

#[cfg(target_os = "linux")]
struct Expected {
    id: i64,
    from: Option<String>,
    file: String,
    flags: u8,
}

#[derive(Default)]
pub(super) struct Downloads {
    pub(super) incoming: Option<std::sync::mpsc::Sender<i64>>,
    #[cfg(target_os = "linux")]
    watching: HashMap<i64, Watch>,
}

#[cfg(target_os = "linux")]
struct Watch {
    events: Inotify,
    cur: WatchDescriptor,
    new: WatchDescriptor,
    baseline: i64,
    snapshot: Snapshot,
    expected: std::collections::VecDeque<Expected>,
}

#[cfg(target_os = "linux")]
impl Watch {
    fn start(db: &Connection, folder: i64, dir: &Path) -> Option<Self> {
        let baseline = db
            .query_row(
                "SELECT scan_mtime FROM folders WHERE id=?1",
                [folder],
                |r| r.get::<_, i64>(0),
            )
            .ok()?;
        if baseline <= 0
            || baseline >= maildir::mtime_cache_cutoff()
            || maildir::mtime(dir) != baseline
        {
            return None;
        }
        let events = Inotify::init().ok()?;
        let mask = WatchMask::CREATE
            | WatchMask::DELETE
            | WatchMask::MOVE
            | WatchMask::DELETE_SELF
            | WatchMask::MOVE_SELF
            | WatchMask::ONLYDIR;
        let cur = events.watches().add(dir.join("cur"), mask).ok()?;
        let new = events.watches().add(dir.join("new"), mask).ok()?;
        let snapshot = Snapshot::read(dir)?;
        if snapshot.mtime() != baseline || cur == new {
            return None;
        }
        Some(Self {
            events,
            cur,
            new,
            baseline,
            snapshot,
            expected: Default::default(),
        })
    }

    fn matches(&mut self, db: &Connection, folder: i64, snapshot: Snapshot) -> bool {
        if !self.snapshot.same_dirs(snapshot)
            || (self.expected.is_empty() && self.snapshot != snapshot)
        {
            return false;
        }
        // A message may be delivered and marked read before the first scan.
        // Check each transition against inotify, then the final state in SQLite.
        let mut changed = HashMap::new();
        let mut cookie = None;
        let mut buf = [0; 4096];
        loop {
            let events = match self.events.read_events(&mut buf) {
                Ok(events) => events,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return false,
            };
            for event in events {
                let sub = if event.wd == self.cur {
                    "cur"
                } else if event.wd == self.new {
                    "new"
                } else {
                    return false;
                };
                let Some(name) = event.name.and_then(|n| n.to_str()) else {
                    return false;
                };
                let file = format!("{sub}/{name}");
                let Some(next) = self.expected.front() else {
                    return false;
                };
                if let Some(from) = &next.from {
                    // Both ends must be part of the same kernel rename. The
                    // pair can straddle two reads of the inotify descriptor.
                    if cookie.is_none() {
                        if event.mask != EventMask::MOVED_FROM || event.cookie == 0 || from != &file
                        {
                            return false;
                        }
                        cookie = Some(event.cookie);
                        continue;
                    }
                    if event.mask != EventMask::MOVED_TO || cookie.take() != Some(event.cookie) {
                        return false;
                    }
                } else if event.mask != EventMask::CREATE && event.mask != EventMask::MOVED_TO {
                    return false;
                }
                if next.file != file {
                    return false;
                }
                if let Some((previous, _)) = changed.insert(next.id, (file, next.flags))
                    && next.from.as_ref() != Some(&previous)
                {
                    return false;
                }
                self.expected.pop_front();
            }
        }
        if !self.expected.is_empty() {
            return false;
        }
        let Ok(mut indexed) = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE id=?1 AND folder_id=?2 AND file=?3 AND flags=?4)"
        ) else { return false };
        // A filesystem change can outlive a failed or rolled-back transaction.
        for (id, (file, flags)) in changed {
            if !indexed
                .query_row(params![id, folder, file, flags], |r| r.get::<_, bool>(0))
                .unwrap_or(false)
            {
                return false;
            }
        }
        self.snapshot = snapshot;
        true
    }
}

impl Downloads {
    #[cfg(target_os = "linux")]
    pub(super) fn expect_file(
        &mut self,
        db: &Connection,
        folder: i64,
        dir: &Path,
        id: i64,
        from: Option<&Entry>,
        entry: &Entry,
    ) {
        if from == Some(entry) {
            return;
        }
        // Bound descriptors and memory during initial sync. Large backfills
        // and unavailable watches take the ordinary reconciliation path.
        if self.watching.len() < 8
            && let std::collections::hash_map::Entry::Vacant(slot) = self.watching.entry(folder)
            && let Some(watch) = Watch::start(db, folder, dir)
        {
            slot.insert(watch);
        }
        if let Some(watch) = self.watching.get_mut(&folder) {
            if watch.expected.len() >= 1024 {
                self.watching.remove(&folder);
                return;
            }
            watch.expected.push_back(Expected {
                id,
                from: from.map(Entry::rel),
                file: entry.rel(),
                flags: entry.flags(),
            });
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn expect_file(
        &mut self,
        _: &Connection,
        _: i64,
        _: &Path,
        _: i64,
        _: Option<&Entry>,
        _: &Entry,
    ) {
    }

    pub(super) fn accounted_for(
        &mut self,
        db: &Connection,
        folder: i64,
        last: i64,
        snapshot: Snapshot,
        cacheable: bool,
    ) -> bool {
        #[cfg(not(target_os = "linux"))]
        let _ = (db, folder);
        #[cfg(target_os = "linux")]
        if let Some(mut watch) = self.watching.remove(&folder) {
            if watch.baseline != last || !watch.matches(db, folder, snapshot) {
                return false;
            }
            // A same-tick rename could escape a timestamp check. Keep watching
            // until the new timestamp is old enough to cache safely.
            if !cacheable {
                self.watching.insert(folder, watch);
            }
            return true;
        }
        cacheable && snapshot.mtime() == last
    }
}

/// One receiver per running sync engine. Never retain MIME bytes in the queue.
pub(crate) struct Incoming {
    profile: Shared,
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    once: bool,
}

impl Incoming {
    pub(crate) fn start(store: &Store, paths: &Paths, once: bool, events: crate::sync::EventSender) -> Self {
        let profile = store.downloads.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel = stop.clone();
        let paths = paths.clone();
        let worker = std::thread::spawn(move || crate::filters::scan_incoming(&paths, rx, &cancel, events));
        profile.lock().unwrap().incoming = Some(tx);
        Self {
            profile,
            stop,
            worker: Some(worker),
            once,
        }
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        self.profile.lock().unwrap().incoming.take();
        // A one-shot CLI sync waits for its deliveries. Interactive shutdown
        // leaves unprocessed messages available for a later manual scan.
        if !self.once {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
