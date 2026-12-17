//! Explicit database and credential maintenance. Never initialize a profile, relocate mail,
//! resume a file operation or run schema migrations from these commands.
use super::{SCHEMA_VERSION, Store, verify::profile_lock};
use crate::{
    Paths, accounts,
    calendar::SUBSCRIPTIONS,
    config::{Config, LOCAL_PIM},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use std::{collections::HashSet, fs};

pub struct Space {
    pub bytes: i64,
    pub reusable: i64,
}

pub struct Orphan {
    pub account: String,
    pub folders: i64,
    pub messages: i64,
    pub pending: i64,
    pub outbox: i64,
    pub books: i64,
    pub cards: i64,
    pub calendars: i64,
    pub events: i64,
}

pub struct Report {
    pub space: Space,
    pub orphans: Vec<Orphan>,
    pub credentials: accounts::credentials::Cleanup,
}

pub(super) fn open(paths: &Paths, flags: OpenFlags) -> Result<Store> {
    let db = Connection::open_with_flags(paths.db(), flags)
        .with_context(|| format!("Opening existing database {}", paths.db().display()))?;
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        version == SCHEMA_VERSION,
        "Expected Thurn database version {SCHEMA_VERSION}, found {version}"
    );
    super::verify::ensure_published(&db)?;
    Store::index_only(paths, db)
}

fn exclusive(paths: &Paths) -> Result<fs::File> {
    let lock = profile_lock(paths)?;
    lock.try_lock()
        .context("Close Thurn and stop syncing before database maintenance")?;
    Ok(lock)
}

fn space(db: &Connection) -> Result<Space> {
    let page_size: i64 = db.pragma_query_value(None, "page_size", |r| r.get(0))?;
    let pages: i64 = db.pragma_query_value(None, "page_count", |r| r.get(0))?;
    let free: i64 = db.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
    Ok(Space {
        bytes: pages * page_size,
        reusable: free * page_size,
    })
}

fn config_text(paths: &Paths) -> Result<String> {
    fs::read_to_string(&paths.config_file).with_context(|| {
        format!(
            "Reading existing configuration {}",
            paths.config_file.display()
        )
    })
}

fn report(db: &Connection, cfg: &Config) -> Result<Report> {
    // Include disabled services. Display names and the list of active mailboxes
    // can both change independently of the keys that own the cached data.
    let configured: HashSet<_> = cfg
        .accounts
        .iter()
        .map(|a| a.name.as_str())
        .chain(cfg.dav.iter().map(|a| a.name.as_str()))
        .chain(cfg.local.iter().map(|a| a.name.as_str()))
        .chain(["", LOCAL_PIM, SUBSCRIPTIONS])
        .collect();

    // Even a detached archive may have local-only flags and tags. Leave recovery
    // journals intact until the corresponding file operation can complete.
    let mut keys = db.prepare(
        "SELECT account FROM folders
         UNION SELECT account FROM account_state
         UNION SELECT account FROM books
         UNION SELECT account FROM calendars
         UNION SELECT account FROM calendar_log
         UNION SELECT account FROM invite_sources
         UNION SELECT account FROM spam_feedback
         UNION SELECT account FROM outbox
         UNION SELECT parent_account FROM outbox WHERE parent_account IS NOT NULL
         UNION SELECT answer_account FROM outbox WHERE answer_account IS NOT NULL
         UNION SELECT source_account FROM sent_actions
         UNION SELECT sent_account FROM sent_actions
         EXCEPT SELECT account FROM account_state WHERE key IN ('local.path','mail_move','jmap.mailbox_renames')
         EXCEPT SELECT account FROM folders WHERE substr(dir,1,1)='/' OR substr(dir,1,1)='\\' OR dir GLOB '[A-Za-z]:[\\/]*'
         ORDER BY 1")?;
    let mut counts = db.prepare(
        "SELECT
         (SELECT count(*) FROM folders WHERE account=?1),
         (SELECT count(*) FROM folders f JOIN messages m ON m.folder_id=f.id WHERE f.account=?1),
         (SELECT count(*) FROM folders f JOIN pending p ON p.folder_id=f.id WHERE f.account=?1),
         (SELECT count(*) FROM outbox WHERE account=?1),
         (SELECT count(*) FROM books WHERE account=?1),
         (SELECT count(*) FROM books b JOIN cards c ON c.book=b.id WHERE b.account=?1),
         (SELECT count(*) FROM calendars WHERE account=?1),
         (SELECT count(*) FROM calendars c JOIN events e ON e.calendar=c.id WHERE c.account=?1)",
    )?;
    let mut orphans = Vec::new();
    for key in keys.query_map([], |r| r.get::<_, String>(0))? {
        let key = key?;
        if configured.contains(key.as_str()) {
            continue;
        }
        orphans.push(counts.query_row([&key], |r| {
            Ok(Orphan {
                account: key.clone(),
                folders: r.get(0)?,
                messages: r.get(1)?,
                pending: r.get(2)?,
                outbox: r.get(3)?,
                books: r.get(4)?,
                cards: r.get(5)?,
                calendars: r.get(6)?,
                events: r.get(7)?,
            })
        })?);
    }
    Ok(Report {
        space: space(db)?,
        credentials: Default::default(),
        orphans,
    })
}

pub fn check(paths: &Paths) -> Result<Report> {
    let store = open(paths, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = store.db.unchecked_transaction()?;
    let result: String = tx.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    ensure!(
        result == "ok",
        "SQLite integrity check failed. First issue: {result}"
    );
    let violations: i64 =
        tx.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })?;
    ensure!(
        violations == 0,
        "SQLite found {violations} foreign key violations"
    );
    let cfg = accounts::validate_text(&config_text(paths)?)?;
    let mut preview = report(&tx, &cfg)?;
    drop(tx);
    preview.credentials = credentials(paths, &cfg, &preview);
    Ok(preview)
}

fn credentials(paths: &Paths, cfg: &Config, report: &Report) -> accounts::credentials::Cleanup {
    accounts::credentials::plan(
        paths,
        cfg,
        report.orphans.iter().map(|o| o.account.as_str()),
        true,
    )
}

/// Keep the profile lock across confirmation but never wait for input with a
/// SQLite transaction open. Detect writes by other connections on this handle.
pub fn clean(
    paths: &Paths,
    confirm: impl FnOnce(&Report) -> Result<bool>,
) -> Result<(usize, usize)> {
    let _lock = exclusive(paths)?;
    let text = config_text(paths)?;
    let cfg = accounts::validate_text(&text)?;
    let store = open(paths, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let version = || {
        store
            .db
            .pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
    };
    let before = version()?;
    let mut preview = {
        let tx = store.db.unchecked_transaction()?;
        report(&tx, &cfg)?
    };
    preview.credentials = credentials(paths, &cfg, &preview);
    if !confirm(&preview)? || (preview.orphans.is_empty() && preview.credentials.is_empty()) {
        return Ok((0, 0));
    }
    ensure!(
        credentials(paths, &cfg, &preview) == preview.credentials,
        "Saved sign-ins changed. Run db clean again."
    );
    store.transaction(|s| {
        ensure!(
            version()? == before && config_text(paths)? == text,
            "Profile changed. Run db clean again."
        );
        for item in &preview.orphans {
            s.forget_account(&item.account)?;
        }
        ensure!(
            config_text(paths)? == text,
            "Configuration changed. Cleanup rolled back."
        );
        Ok(())
    })?;
    preview
        .credentials
        .remove(paths, &text)
        .context("Database cleanup completed. Credential cleanup was incomplete")?;
    Ok((preview.orphans.len(), preview.credentials.len()))
}

pub fn vacuum(paths: &Paths) -> Result<(Space, Space)> {
    let _lock = exclusive(paths)?;
    let store = open(paths, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let db = &store.db;
    let before = space(db)?;
    db.execute_batch("VACUUM")?;
    let busy: bool = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    ensure!(
        !busy,
        "Vacuum completed, but another connection prevented the WAL checkpoint"
    );
    Ok((before, space(db)?))
}
