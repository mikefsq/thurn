//! SQLite owns the handoff. Before commit the online account is intact. After
//! commit, finish publication from the journal without repeating the conversion.
use crate::config::edit;
use crate::oauth::credentials;
use super::{profile_lock, sha_hex, utf8};
use crate::{
    Paths,
    store::{SCHEMA_VERSION, Store, deletion, local},
};
use crate::platform::filesystem;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) struct Pending {
    id: String,
    key: String,
    source: PathBuf,
    pub(super) target: PathBuf,
    root: filesystem::RecordedId,
    parent: filesystem::RecordedId,
    original: String,
    updated: String,
    published: bool,
}

// Keep credentials out of SQLite. Rebuild the same settings from the verified
// input, including the original display name and the already committed UUID.
fn settings(text: &str, key: &str, id: &str, target: &Path) -> Result<String> {
    let cfg = edit::validate_text(text)?;
    let acct = cfg.account(key)?;
    let mut doc: toml_edit::DocumentMut = edit::without_account_text(text, key)?.parse()?;
    let mut table = toml_edit::Table::new();
    table["id"] = toml_edit::value(id);
    table["display_name"] = toml_edit::value(acct.label());
    table["path"] = toml_edit::value(utf8(target)?);
    doc.entry("local")
        .or_insert_with(|| toml_edit::Item::ArrayOfTables(Default::default()))
        .as_array_of_tables_mut()
        .context("Invalid local mailbox list")?
        .push(table);
    let updated = doc.to_string();
    edit::validate_text(&updated)?;
    Ok(updated)
}

impl Pending {
    pub(super) fn new(
        key: &str,
        id: &str,
        text: &str,
        source: &Path,
        target: &Path,
    ) -> Result<Self> {
        let updated = settings(text, key, id, target)?;
        let parent = source.parent().context("Missing Maildir parent")?;
        Ok(Self {
            id: id.into(),
            key: key.into(),
            source: source.into(),
            target: target.into(),
            root: filesystem::RecordedId::capture(filesystem::file_id(source)?),
            parent: filesystem::RecordedId::capture(filesystem::file_id(parent)?),
            original: sha_hex(text.as_bytes()),
            updated: sha_hex(updated.as_bytes()),
            published: false,
        })
    }

    pub(super) fn record(&self, tx: &rusqlite::Connection) -> Result<()> {
        tx.execute("INSERT INTO pending_conversions
            (archive_id,old_account,source,target,root_inode,parent_inode,original_hash,updated_hash,root_identity,parent_identity)
            VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![self.id,self.key,utf8(&self.source)?,utf8(&self.target)?,
                self.root.inode as i64,self.parent.inode as i64,self.original,self.updated,self.root.identity,self.parent.identity])?;
        Ok(())
    }

    fn load(db: &Connection) -> Result<Vec<Self>> {
        // Startup can recover a schema 7 journal before normal migrations.
        let ids = if db.query_row("SELECT count(*) FROM pragma_table_info('pending_conversions')
            WHERE name IN ('root_identity','parent_identity')", [], |r| r.get::<_, i64>(0))? == 0 {
            "NULL,NULL"
        } else {
            "root_identity,parent_identity"
        };
        let mut stmt = db.prepare(&format!(
            "SELECT archive_id,old_account,source,target,root_inode,parent_inode,
            original_hash,updated_hash,published,{ids} FROM pending_conversions ORDER BY published"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(Self {
                id: r.get(0)?,
                key: r.get(1)?,
                source: PathBuf::from(r.get::<_, String>(2)?),
                target: PathBuf::from(r.get::<_, String>(3)?),
                root: filesystem::RecordedId { inode: r.get::<_, i64>(4)? as u64, identity: r.get(9)? },
                parent: filesystem::RecordedId { inode: r.get::<_, i64>(5)? as u64, identity: r.get(10)? },
                original: r.get(6)?,
                updated: r.get(7)?,
                published: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn publish_maildir(&self) -> Result<()> {
        let parent = self.source.parent().context("Missing Maildir parent")?;
        ensure!(
            self.source.is_absolute()
                && self.target.parent() == Some(parent)
                && parent.canonicalize()? == parent
                && self.parent.matches(filesystem::file_id(parent)?),
            "The archive parent has changed. Check that the original drive is mounted."
        );
        let source_exists = match fs::symlink_metadata(&self.source) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        let dir = if source_exists {
            &self.source
        } else {
            &self.target
        };
        let meta = fs::symlink_metadata(dir)
            .context("Cannot find the verified Maildir. Check the original drive.")?;
        ensure!(
            meta.is_dir() && self.root.matches(filesystem::file_id(dir)?),
            "The verified Maildir was replaced. Check the original drive."
        );
        // Publish a complete marker atomically. Only the original directory
        // may receive a new marker. A moved directory must already have ours.
        let marker = dir.join(local::ARCHIVE_MARKER);
        if source_exists && !marker.try_exists()? {
            filesystem::publish_new(dir, &marker, self.id.as_bytes())?;
        }
        ensure!(
            fs::symlink_metadata(&marker)?.is_file() && fs::read_to_string(&marker)? == self.id,
            "The archive marker does not match the pending conversion."
        );
        filesystem::sync_dir(dir)?;
        #[cfg(any(test, feature = "test-support"))]
        crate::store::checkpoint("marker");
        if dir != &self.target {
            filesystem::rename_new(dir, &self.target)
                .context("Cannot rename Maildir. Check for a conflicting folder.")?;
        }
        filesystem::sync_dir(parent)?;
        #[cfg(any(test, feature = "test-support"))]
        crate::store::checkpoint("rename");
        Ok(())
    }

    pub(super) fn finish(&self, db: &Connection, paths: &Paths, file: &edit::ConfigEdit) -> Result<Option<&'static str>> {
        let mut text = fs::read_to_string(&file.path)?;
        let provider = edit::validate_text(&text)?.account(&self.key).ok().and_then(|a| a.oauth_provider());
        if !self.published {
            let hash = sha_hex(text.as_bytes());
            ensure!(
                hash == self.original || hash == self.updated,
                "Settings changed during archive conversion. Restore the original or converted config.toml and restart Thurn."
            );
            let updated = if hash == self.original {
                settings(&text, &self.key, &self.id, &self.target)?
            } else {
                text.clone()
            };
            ensure!(
                sha_hex(updated.as_bytes()) == self.updated,
                "Archive settings do not match the verified conversion."
            );
            let indexed: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM account_state
                WHERE account=?1 AND key='local.path' AND value=?2)",
                params![self.id, utf8(&self.target)?],
                |r| r.get(0),
            )?;
            ensure!(
                indexed,
                "The archive index does not match the pending conversion."
            );
            self.publish_maildir()?;
            credentials::publish_removal(file, paths, &text, &updated)?;
            text = updated;
            #[cfg(any(test, feature = "test-support"))]
            crate::store::checkpoint("settings");
            // A locked keyring must not block access to a completed archive.
            db.execute(
                "UPDATE pending_conversions SET published=1 WHERE archive_id=?1",
                [&self.id],
            )?;
        }
        let warning = credentials::after_removal(paths, &self.key, &text, provider);
        if warning == Some(credentials::RETRY) { return Ok(warning); }
        #[cfg(any(test, feature = "test-support"))]
        crate::store::checkpoint("credentials");
        db.execute(
            "DELETE FROM pending_conversions WHERE archive_id=?1",
            [&self.id],
        )?;
        Ok(warning)
    }
}

#[test]
fn read_conversion_journal_before_identity_migration() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE pending_conversions AS SELECT
        'archive' AS archive_id, 'account' AS old_account, '/old' AS source, '/new' AS target,
        17 AS root_inode, 29 AS parent_inode, 'a' AS original_hash, 'b' AS updated_hash, 0 AS published")?;
    let record = Pending::load(&db)?.pop().unwrap();
    assert_eq!((record.root.inode, record.parent.inode), (17, 29));
    assert!(record.root.identity.is_none() && record.parent.identity.is_none());
    Ok(())
}

// Both journals are additive. Older profiles may have either or neither.
fn has_table(db: &Connection, table: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [table],
        |r| r.get(0),
    )?)
}

fn pending(db: &Connection, table: &str, unpublished_only: bool) -> Result<bool> {
    let query = match table {
        "pending_deletions" => {
            "SELECT EXISTS(SELECT 1 FROM pending_deletions WHERE phase <> 'published' OR ?1)"
        }
        "pending_conversions" => {
            "SELECT EXISTS(SELECT 1 FROM pending_conversions WHERE published=0 OR ?1)"
        }
        _ => unreachable!(),
    };
    Ok(has_table(db, table)?
        && db.query_row(query, [!unpublished_only], |r| r.get::<_, bool>(0))?)
}

impl Store {
    /// The account may still be in config.toml. Keep settings and workers
    /// paused until the committed removal has finished publishing.
    pub fn removal_pending(&self) -> Result<bool> {
        pending(&self.db, "pending_deletions", true)
    }
}

pub(crate) fn ensure_published(db: &Connection) -> Result<()> {
    ensure!(
        !pending(db, "pending_deletions", true)?,
        "Account removal is pending. Restart Thurn to finish it before syncing."
    );
    ensure!(
        !pending(db, "pending_conversions", true)?,
        "Archive conversion is pending. Restart Thurn to finish it."
    );
    Ok(())
}

pub(crate) fn check_profile(paths: &Paths) -> Result<()> {
    if paths.db().try_exists()? {
        let db = Connection::open_with_flags(paths.db(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        ensure_published(&db)?;
    }
    Ok(())
}

/// Let the desktop show progress only when there is work to finish.
pub fn recovery_needed(paths: &Paths) -> Result<bool> {
    if !paths.db().try_exists()? {
        return Ok(false);
    }
    let db = Connection::open_with_flags(paths.db(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(pending(&db, "pending_deletions", false)? || pending(&db, "pending_conversions", false)?)
}

/// Run before loading configuration. A normal startup takes no exclusive lock.
pub fn recover(paths: &Paths) -> Result<Option<String>> {
    if !recovery_needed(paths)? {
        return Ok(None);
    }
    let lock = profile_lock(paths)?;
    if let Err(e) = lock.try_lock() {
        check_profile(paths)?;
        // Only credential retries remain. The next exclusive startup can retry.
        log::debug!("Deferred account credential cleanup: {e}");
        return Ok(None);
    }
    let db = Connection::open_with_flags(paths.db(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        version == SCHEMA_VERSION,
        "Unexpected database version during account recovery."
    );
    db.pragma_update(None, "synchronous", "FULL")?;
    let store = Store::index_only(paths, db)?;
    let db = &store.db;
    let mut notices = Vec::new();
    let mut retry = None;
    if has_table(db, "pending_deletions")? {
        let (removed, warning) =
            deletion::resume(&store, paths).context("Cannot finish the pending account removal")?;
        if removed {
            notices.push("Finished the interrupted account removal.");
        }
        retry = warning;
    }
    if has_table(db, "pending_conversions")? {
        for item in Pending::load(db)? {
            if !item.published {
                notices.push("Finished the interrupted archive conversion.");
            }
            retry = item
                .finish(db, paths, &edit::ConfigEdit::lock(&paths.config_file)?)
                .context("Cannot finish the pending archive conversion")?
                .or(retry);
        }
    }
    notices.extend(retry);
    Ok((!notices.is_empty()).then(|| notices.join(" ")))
}
