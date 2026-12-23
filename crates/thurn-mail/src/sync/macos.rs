//! Backstop delayed FSEvents with Maildir directory snapshots. For recently
//! active folders also check for a write spanning watcher registration.
use super::{Kick, UnboundedSender};
use crate::maildir::{self, FileStamp, Snapshot};
use notify::{
    EventKind,
    event::{CreateKind, ModifyKind, RenameMode},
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

// FSEvents can replay the directory setup after registration. The snapshot
// watcher covers folder membership, including newly created Maildirs.
pub(super) fn ignore_event(kind: EventKind, relative: &Path, path: &Path) -> bool {
    match kind {
        EventKind::Create(CreateKind::Folder) => true,
        EventKind::Modify(ModifyKind::Metadata(_))
            if !relative
                .parent()
                .is_some_and(|d| d.ends_with("cur") || d.ends_with("new")) =>
        {
            true
        }
        EventKind::Modify(
            ModifyKind::Name(RenameMode::Any) | ModifyKind::Data(_) | ModifyKind::Metadata(_),
        )
        | EventKind::Create(CreateKind::Other | CreateKind::Any) => maildir::just_downloaded(path),
        _ => false,
    }
}

#[derive(Default)]
struct Sample {
    files: HashMap<PathBuf, FileStamp>,
    complete: bool,
}

impl Sample {
    fn read(folder: &Path, remaining: &mut usize) -> Self {
        let mut sample = Self {
            complete: true,
            ..Self::default()
        };
        for sub in ["new", "cur"] {
            let dir = folder.join(sub);
            let Some(entries) = dir
                .symlink_metadata()
                .ok()
                .filter(|m| m.is_dir())
                .and_then(|_| fs::read_dir(dir).ok())
            else {
                sample.complete = false;
                continue;
            };
            for entry in entries {
                if *remaining == 0 {
                    sample.complete = false;
                    return sample;
                }
                *remaining -= 1;
                if let Ok(entry) = entry
                    && let Some(stamp) = FileStamp::read(&entry.path())
                {
                    sample.files.insert(entry.path(), stamp);
                } else {
                    sample.complete = false;
                }
            }
        }
        sample
    }

    // Only suppress a proven set of additions. If either listing was
    // truncated, a concurrent external change could be outside our sample.
    fn only_downloads_since(&self, old: &Self) -> bool {
        self.complete
            && old.complete
            && self.files.len() > old.files.len()
            && old
                .files
                .iter()
                .all(|(path, stamp)| self.files.get(path) == Some(stamp))
            && self
                .files
                .keys()
                .all(|path| old.files.contains_key(path) || maildir::just_downloaded(path))
    }
}

struct Baseline {
    directories: HashMap<PathBuf, Snapshot>,
    samples: HashMap<PathBuf, Sample>,
    recheck_since: Option<i64>,
}

impl Baseline {
    fn new(directories: HashMap<PathBuf, Snapshot>, cutoff: i64) -> Self {
        let mut recent: Vec<_> = directories
            .iter()
            .filter(|(_, s)| s.mtime() >= cutoff)
            .collect();
        recent.sort_unstable_by_key(|(_, s)| std::cmp::Reverse(s.mtime()));
        let mut remaining = MAX_ENTRIES;
        let mut samples = HashMap::new();
        for (folder, snapshot) in recent {
            if remaining == 0 {
                break;
            }
            let mut sample = Sample::read(folder, &mut remaining);
            // Change between snapshot and listing land in sample but not snapshot. Never suppress from it.
            sample.complete &= Snapshot::read(folder).as_ref() == Some(snapshot);
            samples.insert(folder.clone(), sample);
        }
        Self {
            directories,
            samples,
            recheck_since: Some(cutoff),
        }
    }

    fn changed(&mut self, root: &Path) -> bool {
        let current = folders(root);
        let edited = self.recheck_since.take().is_some_and(|cutoff| {
            self.samples.values().any(|sample| {
                sample.files.iter().any(|(path, before)| {
                    before.modified >= cutoff && FileStamp::read(path) != Some(*before)
                })
            })
        });
        if self.directories == current {
            return edited;
        }

        let next = Self::new(current, maildir::mtime_cache_cutoff());
        let changed = edited
            || self.directories.len() != next.directories.len()
            || next.directories.iter().any(|(folder, after)| {
                let Some(before) = self.directories.get(folder) else {
                    return true;
                };
                if before == after {
                    return false;
                }
                !before.same_dirs(*after)
                    || !next
                        .samples
                        .get(folder)
                        .zip(self.samples.get(folder))
                        .is_some_and(|(new, old)| new.only_downloads_since(old))
            });
        *self = next;
        changed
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
fn replayed_setup_and_download_events_preserve_external_changes() -> std::io::Result<()> {
    use notify::event::{DataChange, MetadataKind};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    maildir::create(root)?;
    let ignore = |kind, path: &Path| ignore_event(kind, path.strip_prefix(root).unwrap(), path);
    let metadata = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Extended));
    for folder in [root.to_owned(), root.join("new"), root.join("cur")] {
        assert!(ignore(EventKind::Create(CreateKind::Folder), &folder));
        assert!(ignore(metadata, &folder));
    }
    let entry = maildir::new_entry(42, "0123456789abcdef", 42, 0);
    let path = maildir::deliver_download(root, &entry, b"original", None)?;
    let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
    let write = EventKind::Modify(ModifyKind::Data(DataChange::Content));
    for event in [metadata, rename, write] {
        assert!(ignore(event, &path));
    }
    fs::write(&path, b"external edit")?;
    assert!(!ignore(write, &path));
    fs::remove_file(&path)?;
    assert!(!ignore(rename, &path));
    Ok(())
}

#[test]
fn snapshot_suppresses_only_confirmed_downloads() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    maildir::create(root)?;
    let mut baseline = Baseline::new(folders(root), 0);
    let download = |uid| maildir::new_entry(42, "0123456789abcdef", uid, 0);
    let path = maildir::deliver_download(root, &download(1), b"mail", None)?;
    maildir::deliver_download(root, &download(2), b"mail", Some(&path))?;
    assert!(!baseline.changed(root));
    maildir::rename(
        root,
        &download(1),
        &download(1).with_flags(crate::store::SEEN),
    )?;
    assert!(baseline.changed(root));
    maildir::deliver_download(root, &download(3), b"mail", None)?;
    fs::write(root.join("new/tmp"), b"external")?;
    assert!(baseline.changed(root));
    fs::remove_file(root.join(download(2).rel()))?;
    assert!(baseline.changed(root));
    Ok(())
}

#[test]
fn recheck_in_place_edit_without_a_native_event() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    maildir::create(root)?;
    let message = root.join("new/cur");
    fs::write(&message, b"original")?;
    let mut baseline = Baseline::new(folders(root), 0);
    assert_eq!(baseline.samples[root].files.len(), 1);
    fs::write(&message, b"external edit")?;
    assert!(baseline.changed(root));
    assert!(!baseline.changed(root));

    let mut unchanged = Baseline::new(folders(root), 0);
    fs::write(root.join("tmp/staged"), b"incomplete")?;
    assert!(!unchanged.changed(root));
    Ok(())
}
