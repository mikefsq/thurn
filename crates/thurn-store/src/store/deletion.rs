//! Keep a committed tombstone until both SQLite and config.toml agree.
//! No database write transaction spans a recursive filesystem deletion.
use crate::config::edit;
use crate::oauth::credentials;
use super::{Store, local, lock_account, rename, sha_hex};
use crate::Paths;
use crate::platform::filesystem;
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
struct Plan {
    #[serde(default)]
    provider: Option<crate::config::Provider>,
    original: String,
    updated: String,
    local: bool,
    purge: bool,
    #[serde(default)]
    keep_account: bool,
    cache: Option<Cache>,
}

#[derive(Serialize, Deserialize)]
struct Cache {
    path: PathBuf,
    parent_inode: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_identity: Option<Vec<u8>>,
    #[serde(flatten)]
    root: filesystem::RecordedId,
    changed: (i64, i64),
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// Derive the deletion target from the still-verified configuration on each
// attempt. A saved filename alone must never authorize recursive removal.
fn managed(paths: &Paths, key: &str) -> Result<Option<PathBuf>> {
    let (mut locations, archives) = paths.mail_locations()?;
    let Some(path) = locations.remove(key) else {
        return Ok(None);
    };
    local::protect_archives(&path, &archives)?;
    for other in locations.values() {
        ensure!(
            !local::overlaps(&path, other)?,
            "Cannot purge a Maildir that overlaps another account."
        );
    }
    Ok(Some(path))
}

impl Cache {
    fn capture(paths: &Paths, key: &str) -> Result<Option<Self>> {
        let Some(path) = managed(paths, key)? else {
            return Ok(None);
        };
        let Some(meta) = metadata(&path)? else {
            return Ok(None);
        };
        #[cfg(windows)]
        crate::platform::permissions::check_path(&path)?;
        ensure!(meta.is_dir(), "Cannot purge a linked or invalid Maildir.");
        let path = path.canonicalize()?;
        let parent = path.parent().context("Missing Maildir parent")?;
        let parent_id = filesystem::RecordedId::capture(filesystem::file_id(parent)?);
        let (id, changed) = filesystem::inspect(&path, &meta)?;
        Ok(Some(Self {
            path,
            parent_inode: parent_id.inode,
            parent_identity: parent_id.identity,
            root: filesystem::RecordedId::capture(id),
            changed,
        }))
    }

    fn remove(
        &self,
        store: &Store,
        paths: &Paths,
        key: &str,
        id: Uuid,
        marked: bool,
    ) -> Result<()> {
        let configured = paths
            .mail_locations()?
            .0
            .remove(key)
            .context("The Maildir is no longer configured.")?;
        let parent = configured
            .parent()
            .context("Missing Maildir parent")?
            .canonicalize()?;
        let parent_id = filesystem::RecordedId { inode: self.parent_inode, identity: self.parent_identity.clone() };
        ensure!(
            parent.join(configured.file_name().context("Missing Maildir name")?) == self.path
                && parent_id.matches(filesystem::file_id(&parent)?),
            "Maildir location changed. Check the original drive."
        );
        // After detaching, only the unique hidden directory can be removed.
        // In particular, never recursively delete a newly created original path.
        let detached = parent.join(format!(".thurn-purge-{id}"));
        if marked {
            if metadata(&detached)?.is_none() {
                managed(paths, key)?;
                let m =
                    fs::symlink_metadata(&self.path).context("Cannot find the original Maildir")?;
                let (id, changed) = filesystem::inspect(&self.path, &m)?;
                ensure!(
                    m.is_dir() && self.root.matches(id) && changed == self.changed,
                    "The Maildir changed after removal was requested. Refusing to delete it."
                );
                filesystem::rename_new(&self.path, &detached)
                    .context("Cannot detach the Maildir for deletion")?;
            }
            filesystem::sync_dir(&parent)?;
            #[cfg(any(test, feature = "test-support"))]
            super::checkpoint("renamed_for_deletion");
            store.db.execute(
                "UPDATE pending_deletions SET phase='detached' WHERE id=?1",
                [id.to_string()],
            )?;
        }
        #[cfg(any(test, feature = "test-support"))]
        super::checkpoint("detached");
        if let Some(m) = metadata(&detached)? {
            ensure!(
                m.is_dir() && self.root.matches(filesystem::file_id(&detached)?),
                "The detached Maildir was replaced."
            );
            local::protect_archives(&detached, &paths.mail_locations()?.1)?;
            fs::remove_dir_all(&detached).context("Cannot finish deleting the detached Maildir")?;
        }
        filesystem::sync_dir(&parent)?;
        Ok(())
    }
}

pub fn remove(
    paths: &Paths,
    key: &str,
    original: &str,
    updated: &str,
    local: bool,
    purge: bool,
    reviewed: Option<(i64, i64)>,
) -> Result<Option<&'static str>> {
    remove_inner(paths, key, original, updated, local, purge, reviewed, false)
}

/// Same durable deletion journal, but retain the disabled account configuration.
pub fn clear_local_data(paths: &Paths, key: &str, original: &str, updated: &str, reviewed: (i64, i64)) -> Result<Option<&'static str>> {
    remove_inner(paths, key, original, updated, false, true, Some(reviewed), true)
}

#[allow(clippy::too_many_arguments)]
fn remove_inner(paths: &Paths, key: &str, original: &str, updated: &str, local: bool, purge: bool,
    reviewed: Option<(i64, i64)>, keep_account: bool) -> Result<Option<&'static str>> {
    if purge {
        managed(paths, key)?;
    }
    let store = Store::open_index(paths, purge)?;
    store.db.pragma_update(None, "synchronous", "FULL")?;
    let _location = rename::location_lock(paths, true)?;
    let _account = lock_account(&paths.data_dir, key)?.context("Maildir is being indexed.")?;
    let _outbox = store.lock_outbox_for_removal(paths, key)?;
    if let Some(counts) = reviewed {
        ensure!(store.outbox_counts(key)? == counts, "The outbox changed. Review the account before removing it.");
    }
    let file = edit::ConfigEdit::lock(&paths.config_file)?;
    let id = Uuid::new_v4();
    let plan = Plan {
        provider: edit::validate_text(original)?.account(key).ok().and_then(|a| a.oauth_provider()),
        original: sha_hex(original.as_bytes()),
        updated: sha_hex(updated.as_bytes()),
        local,
        purge,
        keep_account,
        cache: if purge {
            Cache::capture(paths, key)?
        } else {
            None
        },
    };
    // Detach has no filesystem work. Keep its index rollback and the
    // publication record in the same transaction.
    let phase = if purge { "marked" } else { "cleared" };
    store.transaction(|s| {
        ensure!(
            s.state(key, "mail_move")?.is_none(),
            "Finish moving the Maildir before removing this account."
        );
        ensure!(
            fs::read_to_string(&file.path)? == original,
            "Settings changed. Try removing the account again."
        );
        if !purge {
            s.forget_account(key)?;
        }
        s.db.execute(
            "INSERT INTO pending_deletions(id, account, plan, phase) VALUES (?1,?2,?3,?4)",
            params![id.to_string(), key, serde_json::to_string(&plan)?, phase],
        )?;
        #[cfg(any(test, feature = "test-support"))]
        super::checkpoint("before_delete_commit");
        Ok(())
    })?;
    #[cfg(any(test, feature = "test-support"))]
    super::checkpoint("marked");
    plan.finish(&store, paths, &file, key, id, phase)
        .context("Account marked for removal. Restart Thurn to finish deletion.")
}

impl Plan {
    fn finish(
        &self,
        store: &Store,
        paths: &Paths,
        file: &edit::ConfigEdit,
        key: &str,
        id: Uuid,
        phase: &str,
    ) -> Result<Option<&'static str>> {
        let mut text = fs::read_to_string(&file.path)?;
        if phase != "published" {
            let cleared = phase == "cleared";
            let hash = sha_hex(text.as_bytes());
            ensure!(
                hash == self.original || (cleared && hash == self.updated),
                "Settings changed during removal. Restore the matching config.toml and restart Thurn."
            );
            let updated = if hash == self.original {
                if self.keep_account { edit::cleared_account_text(&text, key)? }
                else { edit::without_account_text(&text, key)? }
            } else {
                text.clone()
            };
            ensure!(
                sha_hex(updated.as_bytes()) == self.updated,
                "Removal settings no longer match."
            );
            edit::validate_text(&updated)?;
            if !cleared {
                if self.purge && !self.local {
                    if let Some(cache) = &self.cache {
                        cache.remove(store, paths, key, id, phase == "marked")?;
                    }
                    store.purge_outbox_files(paths, key)?;
                }
                #[cfg(any(test, feature = "test-support"))]
                super::checkpoint("purged");
                store.transaction(|s| {
                    s.forget_account(key)?;
                    s.db.execute(
                        "UPDATE pending_deletions SET phase='cleared' WHERE id=?1",
                        [id.to_string()],
                    )?;
                    #[cfg(any(test, feature = "test-support"))]
                    super::checkpoint("before_index_commit");
                    Ok(())
                })?;
                #[cfg(any(test, feature = "test-support"))]
                super::checkpoint("index_cleared");
            }
            credentials::publish_removal(file, paths, &text, &updated)?;
            text = updated;
            #[cfg(any(test, feature = "test-support"))]
            super::checkpoint("delete_settings");
            store.db.execute(
                "UPDATE pending_deletions SET phase='published' WHERE id=?1",
                [id.to_string()],
            )?;
        }
        let warning = if self.keep_account {
            credentials::after_local_data_clear(paths, key, &text, self.provider)
        } else if self.local { None } else {
            credentials::after_removal(paths, key, &text, self.provider)
        };
        if warning == Some(credentials::RETRY) { return Ok(warning); }
        #[cfg(any(test, feature = "test-support"))]
        super::checkpoint("delete_credentials");
        store.db.execute(
            "DELETE FROM pending_deletions WHERE id=?1",
            [id.to_string()],
        )?;
        Ok(warning)
    }
}

/// The caller holds the exclusive profile lock. Never open the normal store
/// here, since startup would otherwise try to relocate a deleted Maildir.
pub(super) fn resume(store: &Store, paths: &Paths) -> Result<(bool, Option<&'static str>)> {
    let mut query = store.db.prepare(
        "SELECT id, account, plan, phase FROM pending_deletions ORDER BY phase='published'",
    )?;
    let rows = query
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut resumed = false;
    let mut retry = None;
    for (id, key, plan, phase) in rows {
        let plan: Plan = serde_json::from_str(&plan)?;
        let _locks = if phase != "published" {
            resumed = true;
            Some((
                rename::location_lock(paths, true)?,
                lock_account(&paths.data_dir, &key)?.context("Maildir is being indexed.")?,
                store.lock_outbox_for_removal(paths, &key)?,
            ))
        } else {
            None
        };
        let file = edit::ConfigEdit::lock(&paths.config_file)?;
        retry = plan
            .finish(store, paths, &file, &key, Uuid::parse_str(&id)?, &phase)?
            .or(retry);
    }
    Ok((resumed, retry))
}
