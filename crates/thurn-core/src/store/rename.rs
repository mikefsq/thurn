//! Rename a synced account directory without changing account IDs, folder IDs or message files.
use super::{Store, local, maildir, maildir_lock};
use crate::{
    Paths, accounts,
    config::{Config, account_id},
};
use crate::platform::filesystem;
use anyhow::{Context, Result, ensure};
use rusqlite::{Transaction, TransactionBehavior, params};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

const NAME: &str = "maildir_name";
const OWNER: &str = ".thurn-maildir-id";

// Watch registration and parent relocation must never create the old name
// between the filesystem rename and publication of the new paths.
pub(crate) fn location_lock(paths: &Paths, exclusive: bool) -> Result<fs::File> {
    let lock = filesystem::directory_lock(&paths.data_dir, "mail-location.lock")?;
    if exclusive {
        lock.lock()?;
    } else {
        lock.lock_shared()?;
    }
    Ok(lock)
}

fn owned(path: &Path, key: &str) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(path.join(OWNER)).is_ok_and(|m| m.is_file())
        && fs::read_to_string(path.join(OWNER)).is_ok_and(|id| id == account_id(key).to_string())
}

fn mark_owned(dir: &Path, key: &str) -> Result<()> {
    filesystem::publish_new(dir, &dir.join(OWNER), account_id(key).to_string().as_bytes())?;
    filesystem::sync_dir(dir)?;
    Ok(())
}

// A settings backup carries the account name and ID, but no cache. Only an
// explicit restore may initialize a missing renamed directory. Normal startup
// must still refuse a missing cache, e.g. on an unmounted drive.
pub(crate) fn restore_maildirs(paths: &Paths, cfg: &Config) -> Result<()> {
    let managed: Vec<_> = cfg
        .accounts
        .iter()
        .filter(|a| !a.mail_archived)
        .map(|a| {
            let parent = a
                .mail_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(crate::expand_home)
                .unwrap_or_else(|| paths.mail());
            (a, parent.join(a.maildir_leaf()))
        })
        .collect();
    // The importer already locks the configuration directory. Some profiles
    // put the database and config in the same directory.
    let _location = if managed.iter().any(|(a, _)| a.maildir_name.is_some()) {
        crate::platform::permissions::private_dir().recursive(true).create(&paths.data_dir)?;
        let config_dir = paths
            .config_file
            .parent()
            .context("Missing configuration directory")?;
        if config_dir.canonicalize()? != paths.data_dir.canonicalize()? {
            Some(location_lock(paths, true)?)
        } else {
            None
        }
    } else {
        None
    };
    let mut create = Vec::new();
    for (account, dest) in &managed {
        local::protect_archives(dest, &cfg.local)?;
        let key = &account.name;
        let default = maildir::account_dir(key);
        if account.maildir_leaf() == default {
            continue;
        }
        for (other, dir) in &managed {
            if other.name != *key {
                ensure!(
                    !local::overlaps(dest, dir)?,
                    "Restored Maildirs overlap at {}",
                    dest.display()
                );
            }
        }
        if owned(dest, key) {
            continue;
        }
        ensure!(
            !dest.try_exists()?,
            "Cannot verify ownership of {}",
            dest.display()
        );
        let parent = dest.parent().context("Missing Maildir parent")?;
        // An interrupted rename with an owned source is resumed by move_mail.
        if owned(&parent.join(&default), key) {
            continue;
        }
        for old in [
            parent.join(&default),
            paths.mail().join(&default),
            paths.mail().join(account.maildir_leaf()),
        ] {
            ensure!(
                matches!(fs::symlink_metadata(&old), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
                "Check the existing mail directory at {} before restoring.",
                old.display()
            );
        }
        create.push((key, dest));
    }
    if create.is_empty() {
        return Ok(());
    }
    if paths.db().try_exists()? {
        let store = Store::open_reader(paths)?;
        for (key, _) in &create {
            let cached: bool = store.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM folders WHERE account=?1)
                    OR EXISTS(SELECT 1 FROM account_state WHERE account=?1)",
                [key],
                |r| r.get(0),
            )?;
            ensure!(
                !cached,
                "The Maildir for {key} is missing. Check its location before restoring."
            );
        }
    }
    for (key, dest) in create {
        let parent = dest.parent().context("Missing Maildir parent")?;
        crate::platform::permissions::private_dir().recursive(true).create(parent)?;
        // Publish a complete, private account root without replacing anything.
        // Sync creates the individual Maildirs beneath it as folders arrive.
        let staged = crate::platform::permissions::temp_dir(parent, ".thurn-restore-")?;
        mark_owned(staged.path(), key)?;
        filesystem::rename_new(staged.path(), dest)?;
        filesystem::sync_dir(parent)?;
    }
    Ok(())
}

impl Store {
    // All running connections, including the sync workers, see this update.
    fn leaf(&self, key: &str) -> Result<PathBuf> {
        if let Some(leaf) = self.state(key, NAME)? {
            maildir::validate_name(&leaf)?;
            return Ok(leaf.into());
        }
        Ok(maildir::account_dir(key))
    }

    pub(super) fn folder_path(
        &self,
        key: &str,
        folder: &str,
        delim: Option<&str>,
    ) -> Result<PathBuf> {
        let relative = maildir::folder_dir(key, folder, delim);
        let path = self.leaf(key)?.join(relative.strip_prefix(maildir::account_dir(key))?);
        #[cfg(windows)]
        if let Some(id) = filesystem::existing_id(&self.root(key).join(&path))? {
            let mut query = self.db.prepare_cached("SELECT dir FROM folders WHERE account=?1 AND name<>?2")?;
            let mut rows = query.query(rusqlite::params![key, folder])?;
            while let Some(row) = rows.next()? {
                let stored = PathBuf::from(row.get::<_, String>(0)?);
                if stored != path && filesystem::existing_id(&self.root(key).join(stored))? == Some(id) {
                    let last = delim.filter(|d| !d.is_empty()).and_then(|d| folder.rsplit_once(d)).map_or(folder, |(_, s)| s);
                    return Ok(path.with_file_name(maildir::windows_component(last, true)));
                }
            }
        }
        Ok(path)
    }

    /// Only run when assigning a new path. Distinct server names can map to
    /// identical cleaned paths, or to aliases on a case-insensitive volume.
    pub(super) fn check_folder_destination(
        &self,
        account: &str,
        relative: &Path,
        moving: &std::collections::HashSet<i64>,
    ) -> Result<()> {
        let root = self.root(account);
        let target = filesystem::existing_id(&root.join(relative))?;
        let mut stmt = self.db.prepare_cached("SELECT id,dir,name FROM folders WHERE account=?1")?;
        let mut rows = stmt.query([account])?;
        while let Some(row) = rows.next()? {
            if moving.contains(&row.get::<_, i64>(0)?) { continue; }
            let stored = PathBuf::from(row.get::<_, String>(1)?);
            if stored == relative || (target.is_some() && target == filesystem::existing_id(&root.join(stored))?) {
                anyhow::bail!("Maildir already belongs to folder {}", row.get::<_, String>(2)?);
            }
        }
        Ok(())
    }

    fn set_leaf(&self, key: &str, old: &Path, new: &Path) -> Result<()> {
        ensure!(
            self.state(key, "jmap.mailbox_renames")?.is_none(),
            "A mailbox rename is still in progress."
        );
        let mut q = self
            .db
            .prepare("SELECT id,dir FROM folders WHERE account=?1")?;
        let rows = q
            .query_map([key], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, dir) in rows {
            let rel = Path::new(&dir)
                .strip_prefix(old)
                .context("Unexpected indexed Maildir location")?;
            self.db.execute(
                "UPDATE folders SET dir=?2 WHERE id=?1",
                params![
                    id,
                    new.join(rel).to_str().context("Invalid mail folder name")?
                ],
            )?;
        }
        self.set_state(
            key,
            NAME,
            if new == maildir::account_dir(key) {
                None
            } else {
                new.to_str()
            },
        )
    }

    // The config is written before renameat2. After an interruption, only
    // resume if the directory has the exact account's ownership marker.
    pub(super) fn check_maildir_name(
        &self,
        key: &str,
        parent: &Path,
        name: &OsStr,
        archives: &[crate::config::LocalMailbox],
    ) -> Result<()> {
        let old = self.leaf(key)?;
        let new = Path::new(name);
        let dest = parent.join(new);
        if old == new {
            if new != maildir::account_dir(key) {
                ensure!(
                    owned(&dest, key),
                    "The renamed Maildir is missing or belongs to a different account."
                );
            }
            return Ok(());
        }
        self.transaction(|s| {
            let old = s.leaf(key)?;
            if old == new {
                return Ok(());
            }
            let source = parent.join(&old);
            local::protect_archives(&dest, archives)?;
            if !dest.try_exists()? && owned(&source, key) {
                local::protect_archives(&source, archives)?;
                filesystem::rename_new(&source, &dest)?;
                filesystem::sync_dir(parent)?;
            }
            ensure!(
                owned(&dest, key),
                "Cannot verify the renamed Maildir at {}.",
                dest.display()
            );
            s.set_leaf(key, &old, new)
        })
    }

    /// Reject a conflicting parent before publishing it in the active settings.
    pub fn check_maildir_parent(paths: &Paths, key: &str, parent: &Path) -> Result<()> {
        let (locations, archives) = paths.mail_locations()?;
        let source = locations.get(key).context("Unknown mail account")?;
        let dest = parent.join(source.file_name().context("Missing Maildir name")?);
        if &dest == source {
            return Ok(());
        }
        local::protect_archives(&dest, &archives)?;
        for dir in locations.values() {
            ensure!(
                !local::overlaps(&dest, dir)?,
                "Choose a location outside existing Maildirs."
            );
        }
        ensure!(
            super::absent_or_empty(&dest)?,
            "The folder {} is already in use.",
            dest.display()
        );
        Ok(())
    }

    /// Run on a worker. Refuse stale settings, linked directories and collisions.
    pub fn rename_maildir(paths: &Paths, key: &str, current: &Path, name: &str) -> Result<PathBuf> {
        maildir::validate_name(name)?;
        let s = Self::open_index(paths, false)?;
        let _lock = maildir_lock();
        let _location = location_lock(paths, true)?;
        let text = fs::read_to_string(&paths.config_file)?;
        let cfg = accounts::validate_text(&text)?;
        let account = cfg.account(key)?;
        let old = account.maildir_leaf();
        let parent = s.root(key);
        let source = parent.join(&old);
        let target = parent.join(name);
        ensure!(
            !account.mail_archived && s.leaf(key)? == old
                && (source == current || source.canonicalize()? == current),
            "Maildir settings changed. Reopen Account Settings."
        );
        ensure!(
            s.state(key, "mail_move")?.is_none()
                && s.state(key, "mail_root")?
                    .map(PathBuf::from)
                    .unwrap_or_else(|| paths.mail())
                    == parent,
            "Restart Thurn to finish moving the Maildir first."
        );
        ensure!(
            fs::symlink_metadata(&source)
                .context("Open the current Maildir")?
                .is_dir(),
            "The Maildir must be a directory, not a link."
        );
        if source == target {
            return Ok(source);
        }
        ensure!(!target.try_exists()?, "That name is already in use.");
        local::protect_archives(&source, &cfg.local)?;
        local::protect_archives(&target, &cfg.local)?;
        for (other, dir) in paths.mail_locations()?.0 {
            if other != key {
                ensure!(
                    !local::overlaps(&source, &dir)? && !local::overlaps(&target, &dir)?,
                    "This would overlap another account’s Maildir."
                );
            }
        }
        let mut doc: toml_edit::DocumentMut = text.parse()?;
        let table = accounts::find_account(&mut doc, key)?;
        if Path::new(name) == maildir::account_dir(key) {
            table.remove(NAME);
        } else {
            table[NAME] = toml_edit::value(name);
        }
        let updated = doc.to_string();
        accounts::validate_text(&updated)?;
        let tx = Transaction::new_unchecked(&s.db, TransactionBehavior::Immediate)?;
        s.set_leaf(key, &old, Path::new(name))?;
        let marker = source.join(OWNER);
        if !marker.try_exists()? && account.maildir_name.is_none() {
            mark_owned(&source, key)?;
        }
        ensure!(
            owned(&source, key),
            "The Maildir belongs to a different account."
        );
        ensure!(
            fs::read_to_string(&paths.config_file)? == text,
            "Settings changed. Try again."
        );
        let config_dir = paths.config_file.parent().context("No configuration directory")?;
        accounts::write_config(&paths.config_file, &updated)?;
        let mut moved = false;
        let result = (|| -> Result<()> {
            filesystem::sync_dir(config_dir)?;
            filesystem::rename_new(&source, &target).context("Rename Maildir")?;
            moved = true;
            filesystem::sync_dir(&parent)?;
            tx.commit()?;
            Ok(())
        })();
        if let Err(e) = result {
            if moved {
                filesystem::rename_new(&target, &source)
                    .context("Could not restore the old Maildir name. Restart Thurn.")?;
                filesystem::sync_dir(&parent)?;
            }
            ensure!(
                fs::read_to_string(&paths.config_file)? == updated,
                "Settings changed during the rename. Restart Thurn."
            );
            accounts::write_config(&paths.config_file, &text)?;
            return Err(e);
        }
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::maildir_tests::fixture;

    #[cfg(windows)]
    #[test]
    fn windows_folder_mappings_survive_reopen() -> Result<()> {
        let (_dir, ctx, store, _, _, _) = fixture();
        let mut folders = Vec::new();
        for name in ["CON.txt", "A?B", "A*B", "Sales", "sales", "Résumé", "trailing. "] {
            let id = store.upsert_folder("a", name, None, None, true)?;
            let dir = store.dir(id)?;
            fs::write(dir.join("new/original"), name)?;
            folders.push((name, id, dir));
        }
        drop(store);
        let store = Store::open(&ctx.paths)?;
        for (name, id, dir) in folders {
            assert_eq!(store.upsert_folder("a", name, None, None, true)?, id);
            assert_eq!(store.dir(id)?, dir);
            assert_eq!(fs::read(dir.join("new/original"))?, name.as_bytes());
        }
        Ok(())
    }

    #[test]
    fn server_folders_cannot_share_a_maildir() -> Result<()> {
        let (_dir, _, store, _, _, _) = fixture();
        let add = |name| store.upsert_folder("a", name, None, None, true);
        let original = add("Work/Travel")?;
        let dir = store.dir(original)?;
        fs::write(dir.join("new/original"), b"keep")?;
        #[cfg(windows)]
        assert_ne!(add("Work_Travel")?, original);
        #[cfg(unix)]
        {
            assert!(add("Work_Travel").is_err());
            assert!(store.folder_named("a", "Work_Travel")?.is_none());

            // Exercise the alias check on both case-sensitive and insensitive hosts.
            let alias = dir.with_file_name("WORK_TRAVEL");
            if !alias.try_exists()? {
                crate::platform::filesystem::test_link_dir(&dir, &alias)?;
            }
            assert!(add("WORK_TRAVEL").is_err());
        }
        assert_eq!(add("Work/Travel")?, original);
        assert_eq!(fs::read(dir.join("new/original"))?, b"keep");
        Ok(())
    }

    #[test]
    fn case_variants_are_distinct_only_on_case_sensitive_volumes() -> Result<()> {
        let (_dir, _, store, _, _, _) = fixture();
        let id = store.upsert_folder("a", "Projects", None, None, true)?;
        let path = store.dir(id)?;
        let aliases = path.with_file_name("projects").try_exists()?;
        let second = store.upsert_folder("a", "projects", None, None, true);
        if aliases && !cfg!(windows) {
            assert!(second.is_err());
        } else {
            assert_ne!(filesystem::existing_id(&path)?, filesystem::existing_id(&store.dir(second?)?)?);
        }
        Ok(())
    }
}
