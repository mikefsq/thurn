//! FSEvents can defer a whole batch of Maildir renames. Check directory
//! metadata as a backstop without polling individual messages or staging files.
use super::{Kick, UnboundedSender};
use crate::maildir::Snapshot;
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

/// Dropping the sender stops the worker on shutdown or Maildir relocation.
pub(super) fn watch(
    accounts: &[(PathBuf, UnboundedSender<Kick>)],
) -> std::io::Result<mpsc::Sender<()>> {
    let mut watched: Vec<_> = accounts
        .iter()
        .map(|(root, tx)| (root.clone(), tx.clone(), folders(root)))
        .collect();
    let (stop, stopped) = mpsc::channel();
    std::thread::Builder::new()
        .name("maildir-check".into())
        .spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                stopped.recv_timeout(Duration::from_secs(2))
            {
                for (root, tx, previous) in &mut watched {
                    let current = folders(root);
                    if *previous != current {
                        *previous = current;
                        let _ = tx.send(Kick::Local);
                    }
                }
            }
        })?;
    Ok(stop)
}
