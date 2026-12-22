//! Backstop delayed FSEvents with Maildir directory snapshots. For recently
//! active folders also check for a write spanning watcher registration.
use super::{Kick, UnboundedSender};
use crate::{
    maildir::{self, Snapshot},
    platform::filesystem,
};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

fn folders(root: &Path) -> HashMap<PathBuf, Snapshot> {
    let mut pending = vec![root.to_owned()];
    let mut snapshots = HashMap::new();
    while let Some(dir) = pending.pop() {
        let Ok(children) = fs::read_dir(&dir) else {
            continue;
        };
        for child in children.flatten() {
            if !matches!(child.file_name().to_str(), Some("cur" | "new" | "tmp"))
                && child.file_type().is_ok_and(|t| t.is_dir())
            {
                pending.push(child.path());
            }
        }
        if let Some(snapshot) = Snapshot::read(&dir) {
            snapshots.insert(dir, snapshot);
        }
    }
    snapshots
}

// An in-place write can leave both directory timestamps unchanged. Recheck
// recently delivered files once on the next tick, even if FSEvents missed
// the write during registration. Limit directory entries across the account.
const MAX_ENTRIES: usize = 128;

fn stamp(meta: &fs::Metadata) -> (u64, i64) {
    (meta.len(), filesystem::modified_ns(meta))
}

struct Baseline {
    directories: HashMap<PathBuf, Snapshot>,
    pending: Vec<(PathBuf, (u64, i64))>,
}

impl Baseline {
    fn new(directories: HashMap<PathBuf, Snapshot>, cutoff: i64) -> Self {
        let mut recent: Vec<_> = directories.iter().filter(|(_, s)| s.mtime() >= cutoff).collect();
        recent.sort_unstable_by_key(|(_, s)| std::cmp::Reverse(s.mtime()));
        let pending = recent.into_iter()
            .flat_map(|(folder, _)| [folder.join("new"), folder.join("cur")])
            .filter(|dir| dir.symlink_metadata().is_ok_and(|m| m.is_dir()))
            .filter_map(|dir| fs::read_dir(dir).ok())
            .flatten()
            .take(MAX_ENTRIES)
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let meta = entry.metadata().ok()?;
                let (size, modified) = stamp(&meta);
                (meta.is_file() && modified >= cutoff).then(|| (entry.path(), (size, modified)))
            })
            .collect();
        Self { directories, pending }
    }

    fn changed(&mut self, root: &Path) -> bool {
        let current = folders(root);
        if self.directories != current {
            *self = Self::new(current, maildir::mtime_cache_cutoff());
            return true;
        }
        std::mem::take(&mut self.pending).into_iter().any(|(path, before)| {
            fs::symlink_metadata(path).is_ok_and(|meta| stamp(&meta) != before)
        })
    }
}

/// Dropping the sender stops the worker on shutdown or Maildir relocation.
pub(super) fn watch(
    accounts: &[(PathBuf, UnboundedSender<Kick>)],
) -> std::io::Result<mpsc::Sender<()>> {
    let mut watched: Vec<_> = accounts
        .iter()
        .map(|(root, tx)| {
            let baseline = Baseline::new(folders(root), maildir::mtime_cache_cutoff());
            (root.clone(), tx.clone(), baseline)
        })
        .collect();
    let (stop, stopped) = mpsc::channel();
    std::thread::Builder::new()
        .name("maildir-check".into())
        .spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                stopped.recv_timeout(Duration::from_secs(2))
            {
                for (root, tx, previous) in &mut watched {
                    if previous.changed(root) {
                        let _ = tx.send(Kick::Local);
                    }
                }
            }
        })?;
    Ok(stop)
}

#[test]
fn recheck_in_place_edit_without_a_native_event() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    maildir::create(root)?;
    let message = root.join("new/cur");
    fs::write(&message, b"original")?;
    let mut baseline = Baseline::new(folders(root), 0);
    assert_eq!(baseline.pending.len(), 1);
    fs::write(&message, b"external edit")?;
    assert!(baseline.changed(root));
    assert!(!baseline.changed(root));

    let mut unchanged = Baseline::new(folders(root), 0);
    fs::write(root.join("tmp/staged"), b"incomplete")?;
    assert!(!unchanged.changed(root));
    Ok(())
}
