//! Remove only Thurn's local sign-ins. A single filename can be both a Graph
//! token for one legacy key and the primary token for another account.
use super::token_stems;
use crate::{Paths, config::Config, secrets};
use anyhow::{Result, ensure};
use std::{collections::HashSet, fs, io::ErrorKind, os::unix::fs::MetadataExt, path::Path};

pub const RETRY: &str =
    "Some saved sign-ins could not be checked or removed. Run thurn-cli db clean to retry.";

#[derive(PartialEq, Eq)]
struct FileId(u64, u64, i64, i64);

fn identity(meta: &fs::Metadata) -> FileId {
    FileId(meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
}

#[derive(Default, PartialEq, Eq)]
pub struct Cleanup {
    files: Vec<(String, FileId)>,
    items: Vec<secrets::Entry>,
    pub keyring_unavailable: bool,
    pub files_unavailable: bool,
}

impl Cleanup {
    pub fn len(&self) -> usize {
        self.files.len() + self.items.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|(file, _)| file.as_str())
    }
    pub fn items(&self) -> impl Iterator<Item = (&str, &str)> {
        self.items
            .iter()
            .map(|e| (e.kind.as_str(), e.name.as_str()))
    }

    // Use only filenames returned by read_dir. Never build a path from an
    // account key or a keyring attribute. Ignore links and unrelated files.
    fn scan_files(
        &mut self,
        paths: &Paths,
        keep: &HashSet<String>,
        known: &HashSet<String>,
        sweep: bool,
    ) -> Result<()> {
        let dir = paths.tokens();
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            m => ensure!(m?.is_dir(), "Invalid token directory"),
        }
        for item in fs::read_dir(dir)? {
            let item = item?;
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            let Some(stem) = name
                .strip_suffix(".json")
                .or_else(|| name.strip_suffix(".tmp"))
            else {
                continue;
            };
            if keep.contains(stem) || (!sweep && !known.contains(stem)) {
                continue;
            }
            let meta = item.metadata()?;
            if !meta.is_file() {
                continue;
            }
            // For sign-ins whose index has already been removed, verify the
            // token format instead of treating arbitrary JSON as disposable.
            if !known.contains(stem) && !is_token(&item.path(), &meta)? {
                continue;
            }
            self.files.push((name, identity(&meta)));
        }
        self.files.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(())
    }

    pub(crate) fn remove(&self, paths: &Paths, expected_config: &str) -> Result<()> {
        ensure!(
            fs::read_to_string(&paths.config_file)? == expected_config,
            "Settings changed before credential cleanup"
        );
        let mut failed = self.keyring_unavailable || self.files_unavailable;
        for (name, expected) in &self.files {
            let path = paths.tokens().join(name);
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Ok(meta) if meta.is_file() && identity(&meta) == *expected => {
                    failed |= fs::remove_file(path).is_err();
                }
                _ => failed = true,
            }
        }
        failed |= secrets::delete_entries(&self.items).is_err();
        ensure!(!failed, "{RETRY}");
        Ok(())
    }
}

fn is_token(path: &Path, meta: &fs::Metadata) -> Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;
    if meta.len() > 1024 * 1024 {
        return Ok(false);
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        identity(&file.metadata()?) == identity(meta),
        "Token file changed"
    );
    Ok(serde_json::from_reader::<_, crate::oauth::Token>(file).is_ok())
}

/// For direct removal, limit cleanup to one exact key. For maintenance,
/// include valid token files and Thurn keyring items with no remaining rows.
pub(crate) fn plan<'a>(
    paths: &Paths,
    cfg: &Config,
    removed: impl IntoIterator<Item = &'a str>,
    sweep: bool,
) -> Cleanup {
    let active: HashSet<&str> = cfg
        .accounts
        .iter()
        .map(|a| a.name.as_str())
        .chain(cfg.dav.iter().map(|a| a.name.as_str()))
        .chain(cfg.local.iter().map(|a| a.name.as_str()))
        .collect();
    let keep: HashSet<_> = active.iter().flat_map(|key| token_stems(key)).collect();
    let removed: HashSet<_> = removed.into_iter().collect();
    let known: HashSet<_> = removed.iter().flat_map(|key| token_stems(key)).collect();
    let mut cleanup = Cleanup::default();
    cleanup.files_unavailable = cleanup.scan_files(paths, &keep, &known, sweep).is_err();

    // An isolated profile can opt in to a shared desktop keyring. Its config
    // cannot establish which unrelated desktop items have been orphaned.
    let sweep_keyring = sweep && paths.standard();
    match secrets::entries() {
        Ok(entries) => {
            cleanup.items = entries
                .into_iter()
                .filter(|item| {
                    if item.kind == "oauth" {
                        item.name.strip_suffix(".json").is_some_and(|stem| {
                            !keep.contains(stem) && (sweep_keyring || known.contains(stem))
                        })
                    } else {
                        !active.contains(item.name.as_str())
                            && (sweep_keyring || removed.contains(item.name.as_str()))
                    }
                })
                .collect();
        }
        Err(_) => cleanup.keyring_unavailable = true,
    }
    cleanup
}

/// Cleanup runs after the account change has committed. A locked keyring
/// cannot roll back a completed removal or conversion.
pub(crate) fn after_removal(paths: &Paths, account: &str, updated: &str) -> Option<&'static str> {
    let result = super::validate_text(updated)
        .and_then(|cfg| plan(paths, &cfg, [account], false).remove(paths, updated));
    if result.is_err() {
        log::warn!("{RETRY}");
        Some(RETRY)
    } else {
        None
    }
}
