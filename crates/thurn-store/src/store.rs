//! Messages reside in Maildir. SQLite stores the index and sync state, which can be
//! rebuilt from Maildir and the server.

pub mod outbox;
mod vip;
pub use crate::ids::digest;
pub use crate::ids::{hash_string, sha_hex};
pub use vip::{Vip, VipAlerts};
mod marks;
pub use marks::{FlagColor, Mark};

use crate::search::FLAG_COLOR_SQL;
macro_rules! effective_priority {
    () => { concat!("coalesce(", $crate::search::local_mark!("priority"), ",m.priority)") };
}
macro_rules! mark_columns {
    () => { concat!(", ", effective_priority!(), ", ", $crate::search::local_mark!("color")) };
}
pub mod browse;
pub mod local;
pub mod local_pim;
pub mod verify;
pub mod maintenance;
#[cfg(unix)]
pub mod privacy;
pub mod rename;
pub mod deletion;
mod scan;
mod locks;
use locks::{lock, maildir_lock};
pub use locks::{AccountLock, lock_account};
mod downloads;
pub use downloads::Incoming;
mod sent_actions;
mod header_backfill;
mod event_index;
mod task_ops;

macro_rules! action_bits {
    () => { "(EXISTS(SELECT 1 FROM sent_actions a WHERE a.source_account=f.account AND a.source_id=m.message_id AND a.kind=1)
        + 2*EXISTS(SELECT 1 FROM sent_actions a WHERE a.source_account=f.account AND a.source_id=m.message_id AND a.kind=2))" };
}
// The historical jmap_body_retries table now tracks downloads for every protocol.
macro_rules! body_window {
    (join) => { "FROM messages m LEFT JOIN jmap_body_retries r ON r.message=m.id WHERE " };
    (missing) => { "m.folder_id=?1 AND m.body_state=0 AND m.received>=?2 AND m.size<=?3" };
    (partial) => { concat!(body_window!(join), "m.folder_id=?1 AND m.body_state=3 AND m.received>=?2 AND m.size<=?3") };
}
macro_rules! message_digest {
    () => { "coalesce(m.sha256,m.partial_sha256)" };
}
macro_rules! row_select {
    () => { row_select!("(SELECT level FROM checks c WHERE c.message = m.id),
                         (SELECT new_sender FROM checks c WHERE c.message = m.id)") };
    ($checks:literal) => { concat!("SELECT m.id, m.folder_id, m.date, m.sender, m.subject, m.flags, m.body_state IN (1, 3), m.message_id, m.refs,
", $checks, ",
                        EXISTS (SELECT 1 FROM attachments a WHERE a.message = m.id), m.keywords, m.recipients, m.size,
                        CASE WHEN f.special = 'drafts' AND m.body_state IN (1, 3) THEN m.file END, f.dir, f.account, m.sha256,", action_bits!(), mark_columns!(),
                        ", coalesce(f.special,'') NOT IN ('sent','drafts') AND EXISTS(SELECT 1 FROM vip_senders v WHERE v.address=m.sender_addr)") };
}
mod remote_ids;
mod verdicts;
mod bodies;
mod snippets;
mod sync_state;
pub mod mail_move;
use mail_move::*;
mod headers;
pub use headers::*;
mod rows;
pub use rows::*;
mod schema;
use schema::*;
#[cfg(any(test, feature = "test-support"))]
pub mod test_util;

mod remote_folders;
mod imap_ids;
pub mod address_books;
pub mod calendar_rows;
mod contact_index;
mod cache;

use crate::Paths;
use crate::model::mail::{DraftSchedule, Priority, draft_schedule};
use crate::maildir::{self, Entry};
use crate::platform::{filesystem, permissions};
use anyhow::{Context, Result};
use mail_parser::MessageParser;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const MAX_BODY_ATTEMPTS: i64 = 6;

pub use crate::maildir::{SEEN, ANSWERED, FLAGGED, DELETED, DRAFT, FORWARDED};

fn changes_cover(db: &Connection, since: i64) -> Result<bool> {
    let first: Option<i64> = db.query_row("SELECT min(seq) FROM changes", [], |r| r.get(0))?;
    Ok(first.is_some_and(|first| first <= since.saturating_add(1)))
}

fn is_local_dir(dir: &str) -> bool {
    matches!(dir.as_bytes(), [b'/' | b'\\', ..] | [b'A'..=b'Z' | b'a'..=b'z', b':', b'/' | b'\\', ..])
}

fn register_functions(db: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags as F;
    db.create_scalar_function("is_local_dir", 1, F::SQLITE_UTF8 | F::SQLITE_DETERMINISTIC,
        |ctx| Ok(is_local_dir(ctx.get_raw(0).as_str()?)))?;
    Ok(())
}

/// Cap indexed body text per message to bound storage for very large messages.
const INDEX_TEXT_LIMIT: usize = 256 * 1024;

/// A folder missing more than this many files at once (and >10% of it) is
/// assumed broken (unmounted disk, wiped dir), not deleted by the user.
const MASS_DELETE_MIN: usize = 50;

/// The local filters' verdict: spam (S/H/U), spamicity, virus name.
pub type FilterRow = (Option<String>, Option<f64>, Option<String>);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DavState {
    pub listing_gen: i64,
    pub listing: bool,
    pub cont: String,
    pub ctag: String,
    pub token: String,
}

pub struct BookRow {
    pub id: i64,
    pub account: String,
    pub url: String,
    pub name: String,
    pub ctag: String,
    pub token: String,
}

pub struct CalendarRow {
    pub id: i64,
    pub account: String,
    pub url: String,
    pub name: String,
    pub color: String,
    pub ctag: String,
    pub token: String,
    pub readonly: bool,
    pub delegated: bool,
    pub components: String,
    pub details: crate::model::calendar::Details,
    pub visible: bool,
    pub sync_enabled: bool,
}

pub struct ObjectRow {
    pub graph_versions: Option<String>,
    pub id: i64,
    pub collection: i64,
    pub url: String,
    pub etag: String,
    pub data: String,
}

impl ObjectRow {
    pub fn versions(&self) -> crate::model::calendar::Versions {
        self.graph_versions.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default()
    }

    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self { graph_versions: row.get(5)?, id: row.get(0)?, collection: row.get(1)?, url: row.get(2)?, etag: row.get(3)?, data: row.get(4)? })
    }
}
/// The message an invitation came in: id, account, folder, its special use, date.
pub type CalendarMail = (i64, String, String, Option<String>, i64);
/// Where a queued invitation file came from (`invite_sources`).
#[derive(Clone, Debug, PartialEq)]
pub struct InviteSource {
    /// The account that received the message.
    pub account: String,
    /// Use the exact Message-ID recorded on receipt.
    pub message_id: String,
    /// Which of the message's parts the file is a copy of.
    pub part: usize,
    /// SHA-256 of that part's decoded bytes, in hex.
    pub sha256: String,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static KEYWORD_PAUSE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
}
#[cfg(any(test, feature = "test-support"))]
fn keyword_rmw_pause() {
    if let Some(f) = KEYWORD_PAUSE.take() { f(); }
}

mod target;
pub use target::{CapturedTarget, IdentityKind, RemoteIdentity};
pub use target::{EditDelta, KeywordEdit};

pub struct Store {
    downloads: downloads::Shared,
    incoming: RefCell<Vec<i64>>,
    /// Old mail files, unlinked only after commit. Row that names a deleted file reads as user deletion.
    unlink: RefCell<Vec<PathBuf>>,
    pub db: Connection,
    write_depth: std::cell::Cell<u32>,
    calendar_changed: std::cell::Cell<bool>,
    scan_changed: std::cell::Cell<bool>,
    /// Parsed draft headers by content hash, shared by list and search refreshes.
    draft_schedules: RefCell<HashMap<String, Option<DraftSchedule>>>,
    /// Default mail root under the data directory.
    mail: PathBuf,
    /// Per-account mail roots that override the default.
    roots: RefCell<HashMap<String, PathBuf>>,
    invites: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Folder {
    pub id: i64,
    pub account: String,
    pub name: String,
    pub delim: Option<String>,
    pub special: Option<String>,
    pub selectable: bool,
    pub total: i64,
    pub unread: i64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FolderState {
    pub uidvalidity: u32,
    pub highestmodseq: u64,
    pub server_exists: u32,
}

pub struct SelectionMeta {
    pub folder: i64,
    pub flags: u8,
    pub complete: bool,
    pub tagged: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: i64,
    pub folder_id: i64,
    pub date: i64,
    pub sender: String,
    pub subject: String,
    pub draft_schedule: Option<DraftSchedule>,
    pub sent_actions: u8,
    /// Newest linked reply or forward by sent date. Server flags alone are undated.
    pub latest_sent_action: Option<crate::model::mail::SentAction>,
    pub flags: u8,
    pub has_body: bool,
    pub message_id: Option<String>,
    /// Referenced Message-IDs in ancestor order, oldest first.
    pub refs: String,
    /// Worst message-check level (0 none/fine … 3 dangerous), see `checks`.
    pub check: u8,
    /// First message from this sender (or anyone at their domain).
    pub new_sender: bool,
    /// Membership is an address preference, never proof of authenticity.
    pub vip: bool,
    /// Has attachments (from the structure; known before download).
    pub attachment: bool,
    pub flag_color: FlagColor,
    pub priority: Priority,
    /// Keywords (tags), space separated.
    pub keywords: String,
    /// To and Cc as written ("Ann <ann@x>, bob@y").
    pub recipients: String,
    pub size: i64,
}

impl Row {
    pub fn display_subject(&self) -> std::borrow::Cow<'_, str> {
        let label = match self.draft_schedule {
            Some(DraftSchedule::NeedsReview | DraftSchedule::Uncertain) => "Needs review",
            Some(DraftSchedule::Submitting) => "Sending",
            Some(DraftSchedule::Accepted) => "Sent",
            _ => return self.subject.as_str().into(),
        };
        format!("{label} — {}", self.subject).into()
    }
}

/// Attachment metadata from either the server's MIME structure or the downloaded message.
#[derive(Clone, Debug, PartialEq)]
pub struct AttInfo {
    pub name: String,
    pub content_type: String,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct Header {
    pub uid: u32,
    /// From the Date: header (see `list_date`).
    pub date: i64,
    /// When the server received it.
    pub received: i64,
    pub sender: String,
    pub sender_addr: String,
    pub attachments: Vec<AttInfo>,
    pub priority: Priority,
    pub recipients: String,
    pub subject: String,
    pub message_id: Option<String>,
    /// References + In-Reply-To, space separated, oldest first.
    pub in_reply_to: Option<String>,
    pub refs: String,
    pub size: u32,
    pub flags: u8,
    /// Keywords (tags) the server has on it, space separated.
    pub keywords: String,
}

pub struct Location {
    pub account: String,
    pub folder: String,
    pub uid: u32,
}

/// External Maildir changes awaiting reconciliation with the server.
#[derive(Debug, Default)]
pub struct LocalChanges {
    /// (folder id, folder name, uid, message id): file deleted locally.
    pub deleted: Vec<(i64, String, u32, i64)>,
    /// (from folder id, from name, uid, to folder name): file moved locally.
    pub moved: Vec<(i64, String, u32, String)>,
    /// Folder ids whose flags changed locally (pushed by the folder sync).
    pub flagged: Vec<i64>,
    pub warnings: Vec<String>,
}

/// A local file to upload.
pub struct Upload {
    pub id: i64,
    pub folder: String,
    pub path: PathBuf,
    pub flags: u8,
    pub date: i64,
}

// Only the unit test subprocess sets this variable. Exit without running
// destructors, including SQLite rollback or any error-handling code.
#[cfg(any(test, feature = "test-support"))]
fn checkpoint(step: &str) {
    if std::env::var("THURN_TEST_CRASH_AT").as_deref() == Ok(step) {
        std::process::exit(86);
    }
}

impl Store {
    /// Read an initialized index on a worker without rerunning migrations or taking a writer lock.
    pub fn open_reader(paths: &Paths) -> Result<Self> {
        let db = Connection::open_with_flags(paths.db(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        check_schema(&db, false)?;
        register_functions(&db)?;
        let roots = paths.mail_roots();
        Ok(Self { db, downloads: downloads::shared(paths), incoming: Default::default(), unlink: Default::default(), write_depth: Default::default(), calendar_changed: Default::default(), scan_changed: Default::default(), draft_schedules: RefCell::default(), mail: paths.mail(), roots: RefCell::new(roots), invites: paths.invites() })
    }

    /// A list worker may publish reusable thread membership. Ordinary readers
    /// remain read-only, and a read-only index can still display mail.
    pub fn open_browser(paths: &Paths) -> Result<Self> {
        let Ok(db) = Connection::open_with_flags(paths.db(), rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE) else {
            return Self::open_reader(paths);
        };
        check_schema(&db, false)?;
        register_functions(&db)?;
        db.busy_timeout(std::time::Duration::from_millis(100))?;
        db.pragma_update(None, "foreign_keys", true)?;
        Ok(Self { db, downloads: downloads::shared(paths), incoming: Default::default(), unlink: Default::default(), write_depth: Default::default(), calendar_changed: Default::default(), scan_changed: Default::default(), draft_schedules: Default::default(), mail: paths.mail(),
            roots: RefCell::new(paths.mail_roots()), invites: paths.invites() })
    }

    pub fn cancel_reads_when(&mut self, cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<()> {
        self.db.progress_handler(2048, Some(move || cancelled.load(std::sync::atomic::Ordering::Relaxed)))?;
        Ok(())
    }

    #[cfg(all(test, target_os = "linux", target_env = "gnu"))]
    pub(crate) fn memory_test_connection(&self) -> &Connection { &self.db }

    pub fn open(paths: &Paths) -> Result<Self> {
        Self::open_index(paths, true)
    }

    /// Use an existing index without touching any Maildirs or starting migrations.
    fn index_only(paths: &Paths, db: Connection) -> Result<Self> {
        register_functions(&db)?;
        db.pragma_update(None, "foreign_keys", true)?;
        Ok(Self { db, downloads: downloads::shared(paths), incoming: Default::default(), unlink: Default::default(), write_depth: Default::default(), calendar_changed: Default::default(), scan_changed: Default::default(), draft_schedules: Default::default(), mail: paths.mail(),
            roots: Default::default(), invites: paths.invites() })
    }

    /// Detaching an account needs only its index, even if its mail paths conflict.
    pub fn open_index(paths: &Paths, maintain_mail: bool) -> Result<Self> {
        permissions::private_dir().recursive(true).create(&paths.data_dir)?;
        #[cfg(unix)]
        privacy::protect_index(paths)?;
        if !paths.db().exists() {
            // Leftover WAL/SHM of a deleted database must not be replayed into a new one.
            for ext in ["db-wal", "db-shm"] {
                let _ = std::fs::remove_file(paths.db().with_extension(ext));
            }
        }
        // Serialize database initialization because concurrent table creation and WAL setup can
        // conflict.
        static SETUP: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = lock(&SETUP);
        #[cfg(unix)]
        if !paths.db().try_exists()? {
            // SQLite inherits the database mode for its WAL and SHM files.
            match permissions::private_file().create_new(true).open(paths.db()) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let mut db = Connection::open(paths.db())?;
        db.busy_timeout(std::time::Duration::from_secs(30))?;
        // Reject unsupported files before changing their journal mode. Keep
        // version and emptiness checks on the same snapshot during first launch.
        let tx = db.transaction()?;
        check_schema(&tx, true)?;
        tx.commit()?;
        // Another process may still be initializing the database.
        let mut tries = 0;
        loop {
            match db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;") {
                Ok(()) => break,
                Err(e) if tries < 100 && e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(e) => return Err(e.into()),
            }
        }
        // A statement journal that outgrows its memory buffer becomes a file for the rest of
        // the transaction, and each later page write in a batch is then a system call.
        db.pragma_update(None, "temp_store", "MEMORY")?;
        initialize_schema(&mut db)?;
        let roots = if maintain_mail { Default::default() } else { paths.mail_roots() };
        let s = Self { db, downloads: downloads::shared(paths), incoming: Default::default(), unlink: Default::default(), write_depth: Default::default(), calendar_changed: Default::default(), scan_changed: Default::default(), draft_schedules: RefCell::default(), mail: paths.mail(), roots: RefCell::new(roots), invites: paths.invites() };
        if maintain_mail {
            s.move_mail(paths)?;
            s.resume_remote_renames()?;
        }
        Ok(s)
    }


    pub fn upsert_folder(
        &self,
        account: &str,
        name: &str,
        delim: Option<&str>,
        special: Option<&str>,
        selectable: bool,
    ) -> Result<i64> {
        self.transaction(|_| {
            let existing = self.db.query_row(
                "SELECT id,dir FROM folders WHERE account=?1 AND name=?2",
                params![account, name],
                |r| Ok((r.get::<_, i64>(0)?, PathBuf::from(r.get::<_, String>(1)?))),
            ).optional()?;
            let (id, relative) = if let Some((id, relative)) = existing {
                // Preserve the original path even if the server's delimiter changes.
                self.db.execute(
                    "UPDATE folders SET delim=?2,special=?3,selectable=?4 WHERE id=?1",
                    params![id, delim, special, selectable],
                )?;
                (id, relative)
            } else {
                let relative = self.folder_path(account, name, delim)?;
                self.check_folder_destination(account, &relative, &HashSet::new())?;
                let id = self.db.query_row(
                    "INSERT INTO folders (account, name, delim, special, selectable, dir)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
                    params![account, name, delim, special, selectable, relative.to_string_lossy()],
                    |r| r.get(0),
                )?;
                (id, relative)
            };
            if selectable {
                let dir = self.root(account).join(relative);
                // An empty replacement Maildir could turn missing storage into apparent message
                // deletions.
                let indexed: bool = self.db.query_row(
                    "SELECT EXISTS (SELECT 1 FROM messages WHERE folder_id = ?1 AND file IS NOT NULL)",
                    [id],
                    |r| r.get(0),
                )?;
                if !indexed || maildir::intact(&dir) {
                    maildir::create(&dir)?;
                } else {
                    log::warn!(
                        account, folder = name, path:% = dir.display();
                        "Maildir or its cur/new is missing. Restore it (or create empty cur/, new/ and tmp/ to delete its mail on the server)."
                    );
                }
            }
            Ok(id)
        })
    }

    pub fn dir(&self, folder: i64) -> Result<PathBuf> {
        let (account, rel): (String, String) = self.db.query_row("SELECT account, dir FROM folders WHERE id = ?1", [folder], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(self.root(&account).join(rel))
    }

    /// Parent directory containing the account's Maildir.
    pub fn root(&self, account: &str) -> PathBuf {
        self.roots.borrow().get(account).unwrap_or(&self.mail).clone()
    }

    pub fn refresh_roots(&self, paths: &Paths) -> Result<()> {
        self.roots.replace(paths.read_mail_roots()?.into_iter().filter(|(_, root)| *root != self.mail).collect());
        Ok(())
    }

    /// Remove downloads for deleted server folders. Preserve files for unsubscribed folders so a
    /// later listing can relink them.
    pub fn retain_folders(&self, account: &str, keep: &[i64], set_aside: &HashSet<&str>) -> Result<()> {
        let folders: Vec<(i64, String)> = self
            .db
            .prepare("SELECT id, name FROM folders WHERE account = ?1")?
            .query_map([account], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, name) in folders.into_iter().filter(|(id, _)| !keep.contains(id)) {
            if !set_aside.contains(name.as_str()) {
                self.reset_folder(id)?;
            }
            self.db.execute("DELETE FROM folders WHERE id = ?1", [id])?;
        }
        Ok(())
    }

    /// Settings pickers need names for one account, independent of message counts.
    pub fn selectable_folder_names(&self, account: &str) -> Result<Vec<String>> {
        let mut stmt = self.db.prepare_cached("SELECT name FROM folders WHERE account = ?1 AND selectable = 1 ORDER BY name")?;
        Ok(stmt.query_map([account], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Old profiles may contain indexes for accounts removed by earlier builds.
    /// Scope client views without deleting data on startup or when mail is disabled.
    pub fn configured_folders(&self, cfg: &crate::config::Config) -> Result<Vec<Folder>> {
        let enabled: std::collections::HashSet<_> = cfg.mailbox_names().collect();
        let mut folders = self.folders()?;
        folders.retain(|f| enabled.contains(f.account.as_str()));
        Ok(folders)
    }

    pub fn folders(&self) -> Result<Vec<Folder>> {
        let mut stmt = self.db.prepare(
            "SELECT f.id, f.account, f.name, f.delim, f.special, f.selectable, c.total, c.unread
             FROM folders f JOIN folder_counts c ON c.folder=f.id ORDER BY f.account, f.name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Folder {
                id: r.get(0)?,
                account: r.get(1)?,
                name: r.get(2)?,
                delim: r.get(3)?,
                special: r.get(4)?,
                selectable: r.get(5)?,
                total: r.get(6)?,
                unread: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn folder_name(&self, folder: i64) -> Result<String> {
        Ok(self.db.query_row("SELECT name FROM folders WHERE id = ?1", [folder], |r| r.get(0))?)
    }

    pub fn folder_state(&self, folder: i64) -> Result<FolderState> {
        Ok(self.db.query_row(
            "SELECT uidvalidity, highestmodseq, server_exists FROM folders WHERE id = ?1",
            [folder],
            |r| {
                Ok(FolderState {
                    uidvalidity: r.get(0)?,
                    highestmodseq: r.get::<_, i64>(1)? as u64,
                    server_exists: r.get(2)?,
                })
            },
        )?)
    }

    pub fn set_folder_state(&self, folder: i64, s: FolderState) -> Result<()> {
        self.db.execute(
            "UPDATE folders SET uidvalidity = ?2, highestmodseq = ?3, server_exists = ?4 WHERE id = ?1",
            params![folder, s.uidvalidity, s.highestmodseq as i64, s.server_exists],
        )?;
        Ok(())
    }

    /// Forget stale rows after UIDVALIDITY changes or folder deletion. Preserve external files as
    /// pending uploads. Drop inbox rule progress: same mail returns with new row ids, rules must
    /// treat it as existing mail.
    pub fn reset_folder(&self, folder: i64) -> Result<()> {
        let _lock = maildir_lock();
        let dir = self.dir(folder)?;
        let files = maildir::list(&dir)?;
        // Detach downloads before unlinking them. If the reset is interrupted,
        // a later scan must not propagate their removal to the server.
        self.transaction(|s| {
            s.db.execute(
                "UPDATE messages SET file = NULL WHERE folder_id = ?1 AND instr(file, ?2) > 0",
                params![folder, maildir::OWN_MARKER],
            )?;
            // Match adopted files without a Message-ID by content in the new epoch.
            s.db.execute(
                "INSERT OR IGNORE INTO pending (folder_id, file, sha256, date, flags, uploaded)
                 SELECT folder_id, file, sha256, date, flags, 2 FROM messages
                 WHERE folder_id = ?1 AND file IS NOT NULL AND message_id IS NULL AND sha256 IS NOT NULL",
                [folder],
            )?;
            Ok(())
        })?;
        let pending = self.db.prepare("SELECT file FROM pending WHERE folder_id = ?1")?
            .query_map([folder], |r| r.get(0))?.collect::<rusqlite::Result<HashSet<String>>>()?;
        for e in files.iter().filter(|e| maildir::is_own_file(e) && !pending.contains(&e.rel())) {
            match std::fs::remove_file(dir.join(e.rel())) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
        }
        self.transaction(|s| {
            s.db.execute("DELETE FROM messages WHERE folder_id = ?1", [folder])?;
            s.db.execute(
                "DELETE FROM account_state WHERE key IN ('rules_mark', 'rules_deferred')
                 AND account = (SELECT account FROM folders WHERE id = ?1 AND special = 'inbox')",
                [folder],
            )?;
            s.finish_graph_baseline(folder)?;
            s.db.execute(
                "UPDATE folders SET imap_mailbox_id = NULL, uidvalidity = 0, highestmodseq = 0, server_exists = 0, scan_mtime = 0 WHERE id = ?1",
                [folder],
            )?;
            Ok(())
        })
    }


    pub fn max_uid(&self, folder: i64) -> Result<u32> {
        Ok(self.db.query_row(
            "SELECT COALESCE(MAX(uid), 0) FROM messages WHERE folder_id = ?1",
            [folder],
            |r| r.get(0),
        )?)
    }

    pub fn uids(&self, folder: i64) -> Result<Vec<u32>> {
        let mut stmt = self.db.prepare("SELECT uid FROM messages WHERE folder_id = ?1")?;
        let rows = stmt.query_map([folder], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Queue each calendar MIME part separately by receiving account and message. Record its
    /// provenance for later verification. Legacy queue files retain their names and lack
    /// provenance.
    fn queue_invites(&self, id: i64, msg: &mail_parser::Message) -> Result<()> {
        let message_id = msg.message_id().filter(|m| !m.trim().is_empty());
        let key: String = message_id
            .unwrap_or("no-id")
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
            .take(100)
            .collect();
        let mut account = None;
        for (i, part) in msg.root().parts().enumerate() {
            let is_cal = part.is_content_type("text", "calendar")
                || part.is_content_type("application", "ics")
                || part.attachment_name().is_some_and(|n| n.to_ascii_lowercase().ends_with(".ics"));
            if !is_cal {
                continue;
            }
            let data = thurn_render::mime::contents(&part);
            if account.is_none() { account = self.account_of(id)?; }
            permissions::private_dir().recursive(true).create(&self.invites)?;
            let legacy = self.invites.join(format!("{key}-{i}.ics"));
            // Keep legacy queue entries in place. A second file would trigger a duplicate new-mail
            // notification.
            let (Some(account), Some(message_id), false) = (&account, message_id, legacy.exists()) else {
                if !legacy.exists() {
                    filesystem::replace_private(&legacy, &data)?;  // Further lookup requires a Message-ID.
                }
                continue;
            };
            let tag = &sha_hex(format!("{account}\0{message_id}\0{i}").as_bytes())[..12];
            let name = format!("{key}-{i}.{tag}.ics");
            let path = self.invites.join(&name);
            if !path.exists() {
                filesystem::replace_private(&path, &data)?;
            }
            self.db.execute(
                "INSERT OR IGNORE INTO invite_sources (file, account, message_id, part, sha256) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![name, account, message_id, i as i64, sha_hex(&data)],
            )?;
        }
        Ok(())
    }

    pub fn invite_source(&self, file: &str) -> Result<Option<InviteSource>> {
        Ok(self
            .db
            .query_row("SELECT account, message_id, part, sha256 FROM invite_sources WHERE file = ?1", [file], |r| {
                Ok(InviteSource { account: r.get(0)?, message_id: r.get(1)?, part: r.get::<_, i64>(2)? as usize, sha256: r.get(3)? })
            })
            .optional()?)
    }

    /// The messages with exactly this Message-ID in one account: (id, the
    /// role of the folder each is in).
    pub fn messages_with_id(&self, account: &str, message_id: &str) -> Result<Vec<(i64, Option<String>)>> {
        let mut stmt = self.db.prepare(
            "SELECT m.id, f.special FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE f.account = ?1 AND m.message_id = ?2 ORDER BY (f.special = 'inbox') DESC, m.date DESC",
        )?;
        let rows = stmt.query_map(params![account, message_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Locate the source by its recorded identity. For legacy queue files, approximate the
    /// Message-ID from the filename for display only.
    pub fn invite_mail(&self, file: &str) -> Result<Option<CalendarMail>> {
        if let Some(src) = self.invite_source(file)? {
            return Ok(self
                .db
                .query_row(
                    "SELECT m.id, f.account, f.name, f.special, m.date FROM messages m JOIN folders f ON f.id = m.folder_id
                     WHERE f.account = ?1 AND m.message_id = ?2 ORDER BY (f.special = 'inbox') DESC, m.date DESC LIMIT 1",
                    params![src.account, src.message_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?);
        }
        self.calendar_mail(file.rsplit_once('-').map(|(k, _)| k).unwrap_or(file))
    }

    // These empty files carry no message or account information. They only
    // wake listeners (including other processes), which recheck SQLite.
    pub const SCAN_SIGNAL: &str = ".scan-changed";
    pub const CALENDAR_SIGNAL: &str = ".calendar-changed";
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_db(&self) -> &Connection { &self.db }

    pub const OUTBOX_SIGNAL: &str = ".outbox-changed";

    pub fn signal(&self, name: &str) {
        let path = self.mail.with_file_name(name);
        if let Err(e) = permissions::signal_file(&path).and_then(|file| file.set_modified(std::time::SystemTime::now())) {
            log::warn!("Could not signal {name}: {e}");
        }
    }

    fn events_changed(&self) {
        if self.db.is_autocommit() {
            self.signal(Self::CALENDAR_SIGNAL);
        } else {
            self.calendar_changed.set(true);
        }
    }

    /// Join the caller's transaction. Only the outer owner commits, flushes
    /// the calendar index and dispatches effects. Propagate nested errors.
    /// A deferred scanner snapshot owns its own commit and cannot dispatch these effects.
    pub fn transaction<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        struct Depth<'a>(&'a std::cell::Cell<u32>);
        impl Drop for Depth<'_> {
            fn drop(&mut self) { self.0.set(self.0.get() - 1); }
        }
        let depth = self.write_depth.get();
        self.write_depth.set(depth + 1);
        let _guard = Depth(&self.write_depth);
        if depth > 0 { return f(self); }
        anyhow::ensure!(self.db.is_autocommit(), "Cannot join an independent SQLite snapshot");
        let tx = rusqlite::Transaction::new_unchecked(&self.db, rusqlite::TransactionBehavior::Immediate)?;
        self.scan_changed.set(false);
        self.calendar_changed.set(false);
        self.incoming.borrow_mut().clear();
        self.unlink.borrow_mut().clear();
        let value = f(self)?;
        if self.calendar_changed.get() {
            event_index::flush(&tx)?;
        }
        tx.commit()?;
        for old in self.unlink.borrow_mut().drain(..) {
            let _ = std::fs::remove_file(old);
        }
        if !self.incoming.borrow().is_empty() {
            let mut ids = self.incoming.borrow_mut();
            if let Some(tx) = &lock(&self.downloads).incoming {
                for id in ids.drain(..) { let _ = tx.send(id); }
            }
            ids.clear();
        }
        if self.scan_changed.replace(false) { self.signal(Self::SCAN_SIGNAL); }
        if self.calendar_changed.replace(false) {
            self.signal(Self::CALENDAR_SIGNAL);
        }
        Ok(value)
    }

    /// A deferred snapshot takes no writer lock until a scanner applies edits.
    fn snapshot(&self) -> Result<rusqlite::Transaction<'_>> {
        Ok(self.db.unchecked_transaction()?)
    }

    /// Make all Maildir writes so far durable (call once per batch).
    pub fn flush(&self) -> Result<()> {
        // A syncfs call covers the entire filesystem containing the mail root.
        for root in std::iter::once(&self.mail).chain(self.roots.borrow().values()) {
            if root.is_dir() {
                maildir::flush(root)?;
            }
        }
        Ok(())
    }

    pub fn location(&self, id: i64) -> Result<Option<Location>> {
        Ok(self
            .db
            .query_row(
                "SELECT f.account, f.name, m.uid FROM messages m JOIN folders f ON f.id = m.folder_id
                 WHERE m.id = ?1",
                [id],
                |r| Ok(Location { account: r.get(0)?, folder: r.get(1)?, uid: r.get(2)? }),
            )
            .optional()?)
    }

    /// The newest entry in the change log (0: none yet).
    pub fn change_seq(&self) -> Result<i64> {
        Ok(self.db.query_row("SELECT COALESCE(MAX(seq), 0) FROM changes", [], |r| r.get(0))?)
    }

    /// Return changes and the new cursor. An expired cursor or oversized result requires a full
    /// reload.
    pub fn changes_since(&self, seq: i64, limit: usize) -> Result<Option<(i64, Vec<i64>)>> {
        let newest = self.change_seq()?;
        if newest == seq {
            return Ok(Some((seq, vec![])));
        }
        if !crate::store::changes_cover(&self.db, seq)? || newest - seq > limit as i64 * 4 {
            return Ok(None);
        }
        let mut st = self.db.prepare("SELECT DISTINCT message FROM changes WHERE seq > ?1 AND seq <= ?2")?;
        let ids: Vec<i64> = st.query_map([seq, newest], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok((ids.len() <= limit).then_some((newest, ids)))
    }

    pub fn prune_changes(&self, keep: i64) -> Result<()> {
        self.db.execute("DELETE FROM changes WHERE seq <= (SELECT MAX(seq) FROM changes) - ?1", [keep])?;
        Ok(())
    }

    /// The newest message id (0: none).
    pub fn max_message_id(&self) -> Result<i64> {
        Ok(self.db.query_row("SELECT COALESCE(MAX(id), 0) FROM messages", [], |r| r.get(0))?)
    }

    pub fn synced_inbox_ids(&self) -> Result<Vec<i64>> {
        let mut stmt = self.db.prepare("SELECT id FROM folders WHERE special = 'inbox' AND uidvalidity <> 0")?;
        Ok(stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// New arrivals within one snapshot. For an initial download, ignore mail received before launch.
    pub fn new_inbox_mail(&self, after: i64, upto: i64, since: i64, launched: i64, synced: &[i64]) -> Result<Vec<(i64, String, String)>> {
        let mut st = self.db.prepare(
            "SELECT m.id, m.sender, m.subject FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE m.id > ?1 AND m.id <= ?2 AND f.special = 'inbox' AND m.flags & 1 = 0
             AND COALESCE(NULLIF(m.received, 0), m.date) >= CASE WHEN f.id IN (SELECT value FROM json_each(?5))
                 THEN ?3 ELSE max(?3, ?4) END ORDER BY m.id DESC LIMIT 51",
        )?;
        Ok(st.query_map(params![after, upto, since, launched, serde_json::to_string(synced)?],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    /// A message in a folder by its Message-ID (after a move it has a new id).
    pub fn find_in_folder(&self, folder: i64, message_id: &str) -> Result<Option<i64>> {
        Ok(self
            .db
            .query_row("SELECT id FROM messages WHERE folder_id = ?1 AND message_id = ?2 LIMIT 1", params![folder, message_id], |r| r.get(0))
            .optional()?)
    }

    /// Every message in a folder: (id, uid).
    pub fn uids_in(&self, folder: i64) -> Result<Vec<(i64, u32)>> {
        let mut st = self.db.prepare("SELECT id, uid FROM messages WHERE folder_id = ?1")?;
        Ok(st.query_map([folder], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Snapshot only the attributes needed to plan an action, without loading
    /// subjects, recipients, draft data or attachment metadata.
    pub fn selection_meta(&self, ids: &[i64], keyword: Option<&str>) -> Result<Vec<SelectionMeta>> {
        anyhow::ensure!(ids.len() <= 128, "Selection batch too large");
        let marks = std::iter::repeat_n("?", ids.len()).collect::<Vec<_>>().join(",");
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT id,folder_id,flags,body_state,keywords FROM messages WHERE id IN ({marks})"))?;
        let mut by_id = stmt.query_map(rusqlite::params_from_iter(ids), |r| {
            let tagged = match keyword {
                Some(k) => r.get::<_,String>(4)?.split_whitespace().any(|x| x == k),
                None => false,
            };
            Ok((r.get::<_,i64>(0)?, SelectionMeta {folder: r.get(1)?, flags: r.get(2)?, complete: r.get::<_,i64>(3)? == 1, tagged}))
        })?.collect::<rusqlite::Result<std::collections::HashMap<_,_>>>()?;
        ids.iter().map(|id| by_id.remove(id).context("A selected message is no longer available")).collect()
    }

    /// A bounded header lookup preserving the caller's selection order.
    pub fn selected_rows(&self, ids: &[i64]) -> Result<Vec<Row>> {
        anyhow::ensure!(ids.len() <= 256, "Selection batch too large");
        let slots: Vec<_> = ids.iter().map(|&id| browse::Slot { id, depth: 0, count: 1, unread: false }).collect();
        let mut by_id = self.browse_rows(&slots)?;
        ids.iter().map(|id| by_id.remove(id).context("A selected message is no longer available")).collect()
    }

    pub fn folder_of(&self, id: i64) -> Result<Option<i64>> {
        Ok(self.db.query_row("SELECT folder_id FROM messages WHERE id = ?1", [id], |r| r.get(0)).optional()?)
    }


    /// Local files waiting to be uploaded.
    pub fn uploads(&self, account: &str) -> Result<Vec<Upload>> {
        let mut stmt = self.db.prepare(
            "SELECT p.id, f.name, f.dir, p.file, p.flags, p.date FROM pending p JOIN folders f ON f.id = p.folder_id
             WHERE f.account = ?1 AND p.uploaded = 0 AND p.moved_from IS NULL AND p.upload_failures < 3",
        )?;
        let rows = stmt.query_map([account], |r| {
            let dir: String = r.get(2)?;
            let file: String = r.get(3)?;
            Ok(Upload { id: r.get(0)?, folder: r.get(1)?, path: self.root(account).join(dir).join(file), flags: r.get(4)?, date: r.get(5)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn hold_upload(&self, id: i64) -> Result<bool> {
        Ok(self.db.execute("UPDATE pending SET upload_failures = 3 WHERE id = ?1 AND upload_failures < 3", [id])? == 1)
    }

    pub fn upload_failed(&self, id: i64) -> Result<u32> {
        Ok(self.db.query_row(
            "UPDATE pending SET upload_failures = min(upload_failures + 1, 3) WHERE id = ?1 RETURNING upload_failures",
            [id], |r| r.get(0),
        )?)
    }

    pub fn move_source(&self, folder: i64, uid: u32, to: &str) -> Result<Option<i64>> {
        let row = self.db.query_row(
            "SELECT m.id, m.file, p.folder_id, p.file FROM messages m JOIN pending p ON p.moved_from = m.id
             JOIN folders f ON f.id = p.folder_id WHERE m.folder_id = ?1 AND m.uid = ?2 AND f.name = ?3 AND m.file IS NOT NULL",
            params![folder, uid, to], |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get::<_, String>(3)?)),
        ).optional()?;
        let Some((source, old_file, dest, new_file)) = row else { return Ok(None) };
        let moved = !self.dir(folder)?.join(old_file).try_exists()? && self.dir(dest)?.join(new_file).try_exists()?;
        Ok(moved.then_some(source))
    }

    pub fn finish_move(&self, source: i64) -> Result<()> {
        self.transaction(|s| {
            if s.db.execute("UPDATE pending SET moved_from = NULL, uploaded = 1 WHERE moved_from = ?1", [source])? == 1 {
                // A UID reset during the request may already have removed the old source.
                let (fid, uid) = s.db.query_row("DELETE FROM messages WHERE id = ?1 RETURNING folder_id, uid", [source],
                    |r| Ok((r.get(0)?, r.get(1)?)))?;
                s.drop_rid(fid, uid)?;
            }
            Ok(())
        })
    }

    pub fn mark_uploaded(&self, pending: i64) -> Result<()> {
        self.db.execute("UPDATE pending SET uploaded = 1 WHERE id = ?1", [pending])?;
        Ok(())
    }

    /// The server applied a local deletion or move: drop the old row.
    pub fn forget(&self, folder: i64, uid: u32) -> Result<()> {
        self.db.execute("DELETE FROM messages WHERE folder_id = ?1 AND uid = ?2", params![folder, uid])?;
        Ok(())
    }

    /// Local deletion we won't propagate: stop tracking the file and don't
    /// download it again.
    pub fn detach(&self, folder: i64, uid: u32) -> Result<()> {
        self.db.execute(
            "UPDATE messages SET file = NULL, body_state = 2 WHERE folder_id = ?1 AND uid = ?2",
            params![folder, uid],
        )?;
        Ok(())
    }

    /// Write outgoing messages to the local special folder for upload on the next sync.
    pub fn deliver_local(&self, account: &str, special: &str, raw: &[u8], flags: u8) -> Result<Option<PathBuf>> {
        let fid: Option<i64> = self
            .db
            .query_row(
                "SELECT id FROM folders WHERE account = ?1 AND special = ?2 AND selectable = 1 LIMIT 1",
                params![account, special],
                |r| r.get(0),
            )
            .optional()?;
        fid.map(|fid| self.deliver_new(fid, raw, flags)).transpose()
    }

    /// Create a local copy in the named folder and let sync upload it.
    pub fn copy_local(&self, account: &str, folder: &str, raw: &[u8], flags: u8) -> Result<PathBuf> {
        let fid: i64 = self
            .db
            .query_row("SELECT id FROM folders WHERE account = ?1 AND name = ?2 AND selectable = 1", params![account, folder], |r| r.get(0))
            .optional()?
            .with_context(|| format!("no folder {folder} in {account}"))?;
        self.deliver_new(fid, raw, flags)
    }

    fn deliver_new(&self, fid: i64, raw: &[u8], flags: u8) -> Result<PathBuf> {
        let dir = self.dir(fid)?;
        let base = format!("{}.{}.local", jiff::Timestamp::now().as_second(), crate::ids::random_hex(8)?);
        let e = Entry { sub: "new", suffix: "", base, info: String::new() }.with_flags(flags);
        let path = maildir::deliver(&dir, &e, raw, None)?;
        self.flush()?;
        Ok(path)
    }

    /// Reindex downloaded bodies and attachment names. Use headers alone for uncached messages and
    /// return the indexed count.
    pub fn reindex_folder(&self, fid: i64) -> Result<usize> {
        let ids: Vec<i64> = {
            let mut stmt = self.db.prepare("SELECT id FROM messages WHERE folder_id = ?1")?;
            stmt.query_map([fid], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        self.transaction(|s| {
            for id in &ids {
                match s.load_body(*id)? {
                    Some(raw) => s.index_body(*id, &raw)?,
                    None => reset_text_index(&s.db, *id)?,
                }
            }
            Ok(())
        })?;
        Ok(ids.len())
    }

    /// Forget the exact storage key. A display name can be reused, and a
    /// disabled account still owns its data. Never infer removal from absence.
    pub fn forget_account(&self, account: &str) -> Result<()> {
        self.transaction(|_| {
            anyhow::ensure!(!matches!(account, crate::config::LOCAL_PIM | crate::model::calendar::SUBSCRIPTIONS),
                "Cannot remove shared local collections as an account");
            // Preserve other accounts' drafts, even when replying to this account.
            self.db.execute("DELETE FROM outbox WHERE account=?1", [account])?;
            self.db.execute("UPDATE outbox SET parent_account=NULL,parent_digest=NULL WHERE parent_account=?1", [account])?;
            self.db.execute("UPDATE outbox SET answer_account=NULL,answer_folder=NULL,answer_id=NULL WHERE answer_account=?1", [account])?;
            self.db.execute("DELETE FROM message_marks WHERE account=?1", [account])?;
            self.db.execute("DELETE FROM sent_actions WHERE source_account=?1 OR sent_account=?1", [account])?;
            self.db.execute("DELETE FROM spam_training WHERE account=?1", [account])?;
            self.db.execute("DELETE FROM spam_feedback WHERE account=?1", [account])?;
            self.db.execute("DELETE FROM applied WHERE file IN (SELECT file FROM invite_sources WHERE account=?1)", [account])?;
            self.db.execute("DELETE FROM invite_sources WHERE account=?1", [account])?;
            self.db.execute("DELETE FROM calendar_log WHERE account=?1", [account])?;
            self.db.execute("DELETE FROM task_history WHERE account=?1", [account])?;
            self.db.execute("DELETE FROM task_bindings WHERE account=?1", [account])?;
            self.drop_books(account, &[])?;
            self.drop_calendars(account, &[])?;
            // Foreign keys remove messages, checks, attachments, pending work and
            // remote IDs. The messages_fts_delete trigger clears both search indexes.
            self.db.execute("DELETE FROM folders WHERE account=?1", [account])?;
            self.db.execute("DELETE FROM account_state WHERE account=?1", [account])?;
            Ok(())
        })
    }

    /// A Graph cursor and its local UIDs belong to one mailbox transport.
    pub fn check_graph_cache(&self, acct: &crate::config::Account) -> Result<()> {
        anyhow::ensure!(self.state(&acct.name, "local.path")?.is_none(), "Detach the local mailbox before reusing its name");
        let key = "mail.graph_receive";
        let name = &acct.name;
        if !acct.receives_graph() {
            anyhow::ensure!(self.state(name, key)?.is_none(), "{name} has a Graph mail cache. Choose a new account name for another receive protocol.");
            return Ok(());
        }
        if self.state(name, key)?.is_some() { return Ok(()); }
        self.transaction(|s| {
            if s.state(name, key)?.is_none() {
                let existing: bool = s.db.query_row("SELECT EXISTS(SELECT 1 FROM folders WHERE account=?1)", [name], |r| r.get(0))?;
                anyhow::ensure!(!existing, "{name} already has a mail cache from another receive protocol. Choose a new account name for Graph.");
                s.set_state(name, key, Some("true"))?;
            }
            Ok(())
        })
    }

    /// Avoid parsing every task on calendar refresh when no deadlines follow events.
    pub fn has_linked_deadlines(&self) -> Result<bool> {
        Ok(self.db.query_row(
            r#"SELECT EXISTS(SELECT 1 FROM account_state WHERE key GLOB 'task.workflow.v1.*' AND instr(value, '"meeting":{') > 0)"#,
            [], |r| r.get(0),
        )?)
    }

    /// Small per-area clocks, independent of mail index churn and WAL checkpoints.
    pub fn private_revisions(&self) -> Result<std::collections::BTreeMap<String, i64>> {
        let mut q = self.db.prepare_cached("SELECT substr(key,18),value FROM meta WHERE key GLOB 'private.revision.*'")?;
        Ok(q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn private_state_bytes(&self) -> Result<i64> {
        Ok(self.db.query_row("SELECT coalesce(sum(length(cast(value AS blob))),0) FROM account_state
            WHERE account='' AND key GLOB 'private.sync.v1*'", [], |r| r.get(0))?)
    }

    pub fn state(&self, account: &str, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT value FROM account_state WHERE account = ?1 AND key = ?2", params![account, key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_state(&self, account: &str, key: &str, value: Option<&str>) -> Result<()> {
        match value {
            Some(v) => self.db.execute(
                "INSERT INTO account_state (account, key, value) VALUES (?1, ?2, ?3)
                 ON CONFLICT (account, key) DO UPDATE SET value = ?3",
                params![account, key, v],
            )?,
            None => self.db.execute("DELETE FROM account_state WHERE account = ?1 AND key = ?2", params![account, key])?,
        };
        Ok(())
    }

    pub fn set_folder_remote(&self, folder: i64, rid: &str) -> Result<()> {
        self.db.execute("UPDATE folders SET remote_id = ?2 WHERE id = ?1", params![folder, rid])?;
        Ok(())
    }

    pub fn graph_baseline(&self, folder: i64) -> Result<Option<(String, String, String)>> {
        Ok(self.db.query_row("SELECT remote_id, policy, next_url FROM graph_baselines WHERE folder_id=?1",
            [folder], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?)
    }

    pub fn begin_graph_baseline(&self, folder: i64, remote_id: &str, policy: &str, first: &str) -> Result<()> {
        self.transaction(|s| {
            s.finish_graph_baseline(folder)?;
            s.db.execute("INSERT INTO graph_baselines(folder_id,remote_id,policy,next_url) VALUES (?1,?2,?3,?4)",
                params![folder, remote_id, policy, first])?;
            s.db.execute("INSERT INTO graph_baseline_unseen SELECT folder_id,uid FROM messages WHERE folder_id=?1 AND uid>0", [folder])?;
            Ok(())
        })
    }

    // Save the continuation and reconciliation progress together, after the page's writes.
    pub fn checkpoint_graph_baseline(&self, folder: i64, seen: &[u32], next: Option<&str>) -> Result<()> {
        self.transaction(|s| {
            let mut del = s.db.prepare_cached("DELETE FROM graph_baseline_unseen WHERE folder_id=?1 AND uid=?2")?;
            for uid in seen {
                del.execute(params![folder, uid])?;
            }
            if let Some(next) = next {
                s.db.execute("UPDATE graph_baselines SET next_url=?2 WHERE folder_id=?1", params![folder, next])?;
            }
            Ok(())
        })
    }

    pub fn graph_unseen_uids(&self, folder: i64) -> Result<Vec<u32>> {
        let mut stmt = self.db.prepare("SELECT uid FROM graph_baseline_unseen WHERE folder_id=?1")?;
        Ok(stmt.query_map([folder], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn finish_graph_baseline(&self, folder: i64) -> Result<()> {
        self.db.execute("DELETE FROM graph_baselines WHERE folder_id=?1", [folder])?;
        Ok(())
    }

    pub fn matches_remote_folder(&self, account: &str, fid: i64, name: &str, rid: &str) -> Result<bool> {
        Ok(self.db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM folders WHERE id=?1 AND account=?2 AND name=?3 AND remote_id=?4)",
        )?.query_row(params![fid, account, name, rid], |r| r.get(0))?)
    }

    /// (folder id, folder name, mailbox id) of an account's folders with a remote id.
    pub fn remote_folders(&self, account: &str) -> Result<Vec<(i64, String, String)>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT id, name, remote_id FROM folders WHERE account = ?1 AND remote_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// (folder id, name) of the account's folder with this special role.
    pub fn special_folder(&self, account: &str, special: &str) -> Result<Option<(i64, String)>> {
        Ok(self
            .db
            .query_row(
                "SELECT id, name FROM folders WHERE account = ?1 AND special = ?2 AND selectable = 1 LIMIT 1",
                params![account, special],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn folder_named(&self, account: &str, name: &str) -> Result<Option<i64>> {
        Ok(self
            .db
            .query_row(
                "SELECT id FROM folders WHERE account = ?1 AND name = ?2 AND selectable = 1",
                params![account, name],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Local message by Message-ID (without angle brackets): (id, account).
    pub fn find_message_id(&self, message_id: &str) -> Result<Option<(i64, String)>> {
        let id = message_id.trim().trim_start_matches('<').trim_end_matches('>');
        Ok(self
            .db
            .query_row(
                "SELECT m.id, f.account FROM messages m JOIN folders f ON f.id = m.folder_id
                 WHERE m.message_id = ?1 ORDER BY m.body_state = 1 DESC LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Mutating commands must identify the exact copy when an archive and a server share a Message-ID.
    pub fn message_for_action(&self, message_id: &str) -> Result<(i64, String)> {
        let mid = message_id.trim().trim_start_matches('<').trim_end_matches('>');
        let mut query = self.db.prepare("SELECT m.id, f.account FROM messages m JOIN folders f ON f.id=m.folder_id WHERE m.message_id=?1 LIMIT 2")?;
        let mut rows = query.query([mid])?;
        let row = rows.next()?.with_context(|| format!("no message with Message-ID {message_id}"))?;
        let found = (row.get(0)?, row.get(1)?);
        anyhow::ensure!(rows.next()?.is_none(), "Multiple messages share this Message-ID. Use search --ids and select a copy with --local-id.");
        Ok(found)
    }

    pub fn account_of(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row(
                "SELECT f.account FROM messages m JOIN folders f ON f.id = m.folder_id WHERE m.id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?)
    }


    /// The first three columns are account key, folder directory and relative filename.
    fn message_path(&self, row: &rusqlite::Row<'_>) -> rusqlite::Result<(PathBuf, String)> {
        let account: String = row.get(0)?;
        let file: String = row.get(2)?;
        Ok((self.root(&account).join(row.get::<_, String>(1)?).join(&file), file))
    }

    /// Return the local Maildir file when the message body is available.
    pub fn file_path(&self, id: i64) -> Result<Option<PathBuf>> {
        Ok(self.db.query_row(
            "SELECT f.account, f.dir, m.file FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE m.id = ?1 AND m.file IS NOT NULL",
            [id], |r| self.message_path(r).map(|(path, _)| path),
        ).optional()?)
    }

    pub fn sender_addr(&self, id: i64) -> Result<Option<String>> {
        Ok(self.db.query_row("SELECT sender_addr FROM messages WHERE id = ?1", [id], |r| r.get(0)).optional()?)
    }

    pub fn folder_special(&self, folder: i64) -> Result<Option<String>> {
        Ok(self.db.query_row("SELECT special FROM folders WHERE id = ?1", [folder], |r| r.get(0)).optional()?.flatten())
    }

    /// Identify muted threads by their member Message-IDs.
    pub fn set_muted(&self, message_ids: &[String], on: bool) -> Result<()> {
        for m in message_ids {
            if on {
                self.db.execute("INSERT OR IGNORE INTO muted (message_id) VALUES (?1)", [m])?;
            } else {
                self.db.execute("DELETE FROM muted WHERE message_id = ?1", [m])?;
            }
        }
        Ok(())
    }

    pub fn is_muted(&self, message_id: &str) -> Result<bool> {
        Ok(self.db.query_row("SELECT EXISTS (SELECT 1 FROM muted WHERE message_id = ?1)", [message_id], |r| r.get(0))?)
    }

    /// Block (or unblock) a sender address.
    pub fn set_blocked(&self, address: &str, on: bool) -> Result<()> {
        if on {
            self.db.execute(
                "INSERT OR IGNORE INTO blocked (address, since) VALUES (?1, ?2)",
                params![address.trim(), jiff::Timestamp::now().as_second()],
            )?;
        } else {
            self.db.execute("DELETE FROM blocked WHERE address = ?1", [address.trim()])?;
        }
        Ok(())
    }

    pub fn is_blocked(&self, address: &str) -> Result<bool> {
        Ok(self.db.query_row("SELECT EXISTS (SELECT 1 FROM blocked WHERE address = ?1)", [address.trim()], |r| r.get(0))?)
    }

    /// Return inbox rows newer than the supplied local ID, oldest first.
    pub fn inbox_ids_after(&self, account: &str, after: i64) -> Result<Vec<i64>> {
        let mut stmt = self.db.prepare(
            "SELECT m.id FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE f.account = ?1 AND f.special = 'inbox' AND m.id > ?2 ORDER BY m.id",
        )?;
        let rows = stmt.query_map(params![account, after], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Inbox rows above a local ID that server received before `before`. Zero means time unknown.
    pub fn inbox_ids_received_before(&self, account: &str, after: i64, before: i64) -> Result<HashSet<i64>> {
        let mut stmt = self.db.prepare(
            "SELECT m.id FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE f.account = ?1 AND f.special = 'inbox' AND m.id > ?2 AND m.received > 0 AND m.received < ?3",
        )?;
        let rows = stmt.query_map(params![account, after, before], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Deferred mail may have been moved or deleted since the last sync.
    pub fn pending_inbox_ids(&self, account: &str, pending: &[i64]) -> Result<Vec<i64>> {
        let mut stmt = self.db.prepare(
            "SELECT m.id FROM messages m JOIN folders f ON f.id=m.folder_id
             WHERE m.id IN (SELECT value FROM json_each(?1))
               AND f.account=?2 AND f.special='inbox' ORDER BY m.id",
        )?;
        let rows = stmt.query_map(params![serde_json::to_string(pending)?, account], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // Read-only clients can open a v7 index before a writer adds fts_body.
    fn has_body_index(&self, q: &crate::search::Query) -> Result<bool> {
        Ok(!q.words.is_empty() && self.db.table_exists(Some(rusqlite::MAIN_DB), c"fts_body")?)
    }

    /// Which of these messages match a search (oldest first).
    pub fn matching(&self, query: &str, ids: &[i64]) -> Result<Vec<i64>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let q = crate::search::parse(query)?;
        if q.is_empty() {
            return Ok(vec![]);
        }
        let mut out = vec![];
        let split_bodies = self.has_body_index(&q)?;
        for chunk in ids.chunks(500) {
            let (sql, mut params) = q.sql("SELECT m.id", Some(chunk.len()), split_bodies);
            params.extend(chunk.iter().map(i64::to_string));
            let mut stmt = self.db.prepare(&sql)?;
            for r in stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| r.get::<_, i64>(0))? {
                out.push(r?);
            }
        }
        out.sort_unstable();
        Ok(out)
    }

    pub fn blocked_in_inbox(&self, account: &str) -> Result<Vec<i64>> {
        let mut stmt = self.db.prepare(
            "SELECT m.id FROM messages m JOIN folders f ON f.id = m.folder_id
             JOIN blocked b ON b.address = m.sender_addr COLLATE NOCASE
             WHERE f.account = ?1 AND f.special = 'inbox' AND m.received >= b.since",
        )?;
        let rows = stmt.query_map([account], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Messages from anyone at this domain before `date` (any folder).
    pub fn count_from_domain(&self, domain: &str, before: i64) -> Result<u64> {
        Ok(self.db.query_row(
            "SELECT count(*) FROM messages WHERE sender_domain = lower(?1) AND date < ?2",
            params![domain, before],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    /// Messages from this address before `date` (any folder).
    pub fn count_from(&self, addr: &str, before: i64) -> Result<u64> {
        Ok(self.db.query_row(
            "SELECT count(*) FROM messages WHERE sender_addr = ?1 COLLATE NOCASE AND date < ?2",
            params![addr, before],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    pub fn dav_etags(&self, kind: thurn_base::dav::Kind, id: i64) -> Result<HashMap<String, String>> {
        let sql = match kind {
            thurn_base::dav::Kind::Contacts => "SELECT url, etag FROM cards WHERE book = ?1",
            thurn_base::dav::Kind::Calendars => "SELECT url, etag FROM events WHERE calendar = ?1",
        };
        Ok(self.db.prepare(sql)?.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    fn dav_tables(kind: thurn_base::dav::Kind) -> (&'static str, &'static str, &'static str) {
        match kind {
            thurn_base::dav::Kind::Contacts => ("books", "cards", "book"),
            thurn_base::dav::Kind::Calendars => ("calendars", "events", "calendar"),
        }
    }

    pub fn dav_state(&self, kind: thurn_base::dav::Kind, id: i64) -> Result<DavState> {
        let (table, _, _) = Self::dav_tables(kind);
        let sql = format!("SELECT ctag, token, listing_gen, listing, cont FROM {table} WHERE id = ?1");
        Ok(self.db.query_row(&sql, [id], |r| Ok(DavState {
            ctag: r.get(0)?, token: r.get(1)?, listing_gen: r.get(2)?, listing: r.get(3)?, cont: r.get(4)?,
        }))?)
    }

    pub fn set_dav_progress(&self, kind: thurn_base::dav::Kind, id: i64, state: &DavState) -> Result<()> {
        let (table, _, _) = Self::dav_tables(kind);
        self.db.execute(&format!("UPDATE {table} SET ctag=?2, token=?3, listing_gen=?4, listing=?5, cont=?6 WHERE id=?1"),
            params![id, state.ctag, state.token, state.listing_gen, state.listing, state.cont])?;
        Ok(())
    }

    pub fn mark_listing(&self, kind: thurn_base::dav::Kind, id: i64, generation: i64,
        listed: &[(String, String)], prune: bool) -> Result<usize> {
        let (_, table, parent) = Self::dav_tables(kind);
        let mut stmt = self.db.prepare(&format!("UPDATE {table} SET seen=?1 WHERE {parent}=?2 AND url=?3 AND seen<?1"))?;
        for (url, _) in listed { stmt.execute(params![generation, id, url])?; }
        if !prune { return Ok(0); }
        let n = self.db.execute(&format!("DELETE FROM {table} WHERE {parent}=?1 AND seen<?2"), params![id, generation])?;
        if n > 0 && kind == thurn_base::dav::Kind::Calendars { self.events_changed(); }
        Ok(n)
    }

    pub fn books(&self) -> Result<Vec<BookRow>> {
        let mut stmt = self.db.prepare("SELECT id, account, url, name, ctag, token FROM books ORDER BY account, name")?;
        let rows = stmt.query_map([], |r| Ok(BookRow { id: r.get(0)?, account: r.get(1)?, url: r.get(2)?,
            name: r.get(3)?, ctag: r.get(4)?, token: r.get(5)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds or renames an address book; its id.
    pub fn upsert_book(&self, account: &str, url: &str, name: &str) -> Result<i64> {
        Ok(self.db.query_row(
            "INSERT INTO books (account, url, name) VALUES (?1, ?2, ?3)
             ON CONFLICT (account, url) DO UPDATE SET name = excluded.name RETURNING id",
            params![account, url, name],
            |r| r.get(0),
        )?)
    }

    pub fn set_book_state(&self, id: i64, ctag: &str, token: &str) -> Result<()> {
        self.db.execute("UPDATE books SET ctag = ?2, token = ?3 WHERE id = ?1", params![id, ctag, token])?;
        Ok(())
    }

    /// Forgets the account's address books other than `keep` (with their cards).
    pub fn drop_books(&self, account: &str, keep: &[i64]) -> Result<()> {
        let keep: Vec<String> = keep.iter().map(i64::to_string).collect();
        self.db.execute(&format!("DELETE FROM books WHERE account = ?1 AND id NOT IN ({})", keep.join(",")), [account])?;
        Ok(())
    }

    /// Cached cards, optionally filtered by address book.
    pub fn cards(&self, book: Option<i64>) -> Result<Vec<ObjectRow>> {
        let mut stmt = self.db.prepare("SELECT id, book, url, etag, data, NULL FROM cards WHERE ?1 IS NULL OR book = ?1")?;
        let rows = stmt.query_map([book], ObjectRow::read)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn put_card(&self, book: i64, url: &str, etag: &str, data: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO cards (book, url, etag, data, seen) VALUES (?1, ?2, ?3, ?4, (SELECT listing_gen FROM books WHERE id=?1))
             ON CONFLICT (book, url) DO UPDATE SET seen=excluded.seen, etag = excluded.etag, data = excluded.data",
            params![book, url, etag, data],
        )?;
        Ok(())
    }

    /// Report whether the card existed before removal.
    pub fn delete_card(&self, book: i64, url: &str) -> Result<bool> {
        Ok(self.db.execute("DELETE FROM cards WHERE book = ?1 AND url = ?2", params![book, url])? > 0)
    }

    pub fn calendars(&self) -> Result<Vec<CalendarRow>> {
        let mut stmt = self.db.prepare("SELECT id, account, url, name, color, ctag, token, readonly, components, delegated, details, visible, sync_enabled FROM calendars ORDER BY account, name")?;
        let rows = stmt.query_map([], |r| Ok(CalendarRow { id: r.get(0)?, account: r.get(1)?, url: r.get(2)?,
            name: r.get(3)?, color: r.get(4)?, ctag: r.get(5)?, token: r.get(6)?, readonly: r.get(7)?, components: r.get(8)?, delegated: r.get(9)?,
            details: serde_json::from_str(&r.get::<_, String>(10)?).map_err(|e| rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(e)))?,
            visible: r.get(11)?, sync_enabled: r.get(12)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_calendar_visible(&self, id: i64, visible: bool) -> Result<()> {
        self.db.execute("UPDATE calendars SET visible=?2 WHERE id=?1", params![id, visible])?;
        Ok(())
    }

    // A session may temporarily omit the entire owner account. Keep device
    // preferences and the reminder cutoff independent of transient row IDs.
    fn collection_key(url: &str, field: &str) -> String {
        format!("calendar.{field}.{}", digest(url.as_bytes()))
    }

    pub fn calendar_reminders_since(&self, cal: &crate::model::calendar::Calendar) -> Result<i64> {
        Ok(self.state(&cal.account, &Self::collection_key(&cal.url, "since"))?
            .map_or(i64::MIN, |s| s.parse().unwrap_or(i64::MAX)))
    }

    pub fn set_calendar_sync(&self, cal: &crate::model::calendar::Calendar, enabled: bool) -> Result<()> {
        anyhow::ensure!(!cal.is_subscription() && !cal.is_local(), "Choose a server calendar or task list");
        self.transaction(|s| {
            let n = s.db.execute("UPDATE calendars SET sync_enabled=?4 WHERE id=?1 AND account=?2 AND url=?3 AND sync_enabled=?5",
                params![cal.id,cal.account,cal.url,enabled,cal.sync_enabled])?;
            anyhow::ensure!(n == 1, "Calendar changed. Refresh and try again.");
            if enabled == cal.sync_enabled { return Ok(()); }
            s.set_state(&cal.account, &Self::collection_key(&cal.url, "paused"), (!enabled).then_some("1"))?;
            if enabled {
                s.set_state(&cal.account, &Self::collection_key(&cal.url, "since"), Some(&jiff::Timestamp::now().as_second().to_string()))?;
            }
            // JMAP advances one cursor per owner even when just one list is paused.
            if let Some(owner) = &cal.details.remote_account {
                s.set_state(&cal.account, &format!("jmap.calendar.snapshot:{owner}"), None)?;
            }
            s.events_changed();
            Ok(())
        })
    }

    pub fn discover_calendar(&self, account: &str, cal: &crate::model::calendar::AvailableCalendar, color: &str) -> Result<(i64, bool)> {
        self.transaction(|s| {
            let id = s.upsert_calendar(account, &cal.url, &cal.name, color, cal.readonly, cal.delegated)?;
            let hidden = Self::collection_key(&cal.url, "hidden");
            if s.state(account, &hidden)?.is_some() {
                s.set_calendar_visible(id, false)?;
                s.set_state(account, &hidden, None)?;
            }
            let enabled = s.state(account, &Self::collection_key(&cal.url, "paused"))?.is_none();
            s.db.execute("UPDATE calendars SET components=?2, details=?3, sync_enabled=?4 WHERE id=?1",
                params![id, cal.components.join(","), serde_json::to_string(&cal.details)?, enabled])?;
            let key = Self::collection_key(&cal.url, "since");
            let inactive = !cal.subscribed || cal.details.rights.read == Some(false)
                || (cal.details.service == crate::model::calendar::Service::Jmap && cal.details.rights.read != Some(true));
            if inactive {
                // Never leave a continuation or a "current" ctag pointing at an empty cache.
                s.set_dav_progress(thurn_base::dav::Kind::Calendars, id, &DavState::default())?;
                if s.db.execute("DELETE FROM events WHERE calendar=?1", [id])? > 0 { s.events_changed(); }
            }
            if inactive != (s.state(account, &key)?.as_deref() == Some("inactive")) {
                let cutoff = if inactive { "inactive".into() } else { jiff::Timestamp::now().as_second().to_string() };
                s.set_state(account, &key, Some(&cutoff))?;
                s.events_changed();
            }
            Ok((id, enabled))
        })
    }

    pub fn set_calendar_components(&self, id: i64, components: &str) -> Result<()> {
        self.db.execute("UPDATE calendars SET components = ?2 WHERE id = ?1", params![id, components])?;
        Ok(())
    }

    pub fn upsert_calendar(&self, account: &str, url: &str, name: &str, color: &str, readonly: bool, delegated: bool) -> Result<i64> {
        Ok(self.db.query_row(
            "INSERT INTO calendars (account, url, name, color, readonly, delegated) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (account, url) DO UPDATE SET name = excluded.name, color = excluded.color, readonly = excluded.readonly, delegated = excluded.delegated RETURNING id",
            params![account, url, name, color, readonly, delegated],
            |r| r.get(0),
        )?)
    }

    pub fn set_calendar_state(&self, id: i64, ctag: &str, token: &str) -> Result<()> {
        self.db.execute("UPDATE calendars SET ctag = ?2, token = ?3 WHERE id = ?1", params![id, ctag, token])?;
        Ok(())
    }

    /// Forgets the account's calendars other than `keep` (with their events).
    pub fn prune_service(&self, account:&str, service:crate::model::calendar::Service, mut keep:Vec<i64>) -> Result<()> {
        self.transaction(|s| {
            keep.extend(s.calendars()?.into_iter().filter(|c| c.account == account && c.details.service != service).map(|c| c.id));
            s.drop_calendars(account,&keep)
        })
    }

    pub fn drop_calendars(&self, account: &str, keep: &[i64]) -> Result<()> {
        let keep: Vec<String> = keep.iter().map(i64::to_string).collect();
        self.transaction(|s| {
            let condition = format!("account = ?1 AND id NOT IN ({})", keep.join(","));
            let mut stmt = s.db.prepare(&format!("SELECT url,visible FROM calendars WHERE {condition}"))?;
            for row in stmt.query_map([account], |r| Ok((r.get::<_,String>(0)?, r.get::<_,bool>(1)?)))? {
                let (url, visible) = row?;
                if account != crate::config::LOCAL_PIM && account != crate::model::calendar::SUBSCRIPTIONS {
                    // A background sync can discover a successful create after
                    // its own refresh failed. Don't reuse that URL after removal.
                    s.db.execute("DELETE FROM account_state WHERE account=?1 AND key GLOB 'calendar.created.*'
                        AND rtrim(value,'/')=rtrim(?2,'/')", params![account, url])?;
                    s.set_state(account, &Self::collection_key(&url, "since"), Some("inactive"))?;
                    s.set_state(account, &Self::collection_key(&url, "hidden"), (!visible).then_some("1"))?;
                }
            }
            if s.db.execute(&format!("DELETE FROM calendars WHERE {condition}"), [account])? > 0 {
                s.events_changed();
            }
            Ok(())
        })
    }

    /// Cached events and tasks, optionally filtered by calendar.
    pub fn events(&self, calendar: Option<i64>) -> Result<Vec<ObjectRow>> {
        let mut events = Vec::new();
        self.visit_events(calendar, |row| { events.push(row); Ok(()) })?;
        Ok(events)
    }

    pub fn visit_events(&self, calendar: Option<i64>, mut visit: impl FnMut(ObjectRow) -> Result<()>) -> Result<()> {
        let sql = if calendar.is_some() {
            "SELECT id, calendar, url, etag, data, graph_versions FROM events WHERE calendar = ?1"
        } else {
            "SELECT id, calendar, url, etag, data, graph_versions FROM events"
        };
        let mut stmt = self.db.prepare(sql)?;
        for row in stmt.query_map(rusqlite::params_from_iter(calendar), ObjectRow::read)? {
            visit(row?)?;
        }
        Ok(())
    }

    pub fn put_event(&self, calendar: i64, url: &str, etag: &str, data: &str) -> Result<()> {
        self.put_versioned_event(calendar, url, etag, data, None)
    }

    pub fn put_versioned_event(&self, calendar: i64, url: &str, etag: &str, data: &str, versions: Option<&str>) -> Result<()> {
        self.transaction(|_| {
            self.db.execute(
                "INSERT INTO events (calendar, url, etag, data, graph_versions, seen) VALUES (?1, ?2, ?3, ?4, ?5, (SELECT listing_gen FROM calendars WHERE id=?1))
                 ON CONFLICT (calendar, url) DO UPDATE SET etag=excluded.etag, data=excluded.data, graph_versions=excluded.graph_versions, seen=excluded.seen",
                params![calendar, url, etag, data, versions],
            )?;
            self.events_changed();
            Ok(())
        })
    }

    /// Scope legacy primary URLs using the account ID from the matching
    /// snapshot, never the current primary (which may have changed).
    pub fn scope_calendar_urls(&self, account: &str, state: &str) -> Result<()> {
        self.transaction(|s| {
            if let Some(stamp) = s.state(account, state)? {
                let old: serde_json::Value = serde_json::from_str(&stamp)?;
                let id = old[0].as_str().filter(|id| !id.is_empty() && !id.contains(':')).context("Invalid JMAP calendar checkpoint")?;
                s.db.execute("UPDATE calendars SET url=?2 || substr(url, length('jmap-calendar:')+1)
                    WHERE account=?1 AND url GLOB 'jmap-calendar:*'", params![account, format!("jmap-account:{id}:")])?;
                s.set_state(account, &format!("{state}:{id}"), Some(&stamp))?;
                s.set_state(account, state, None)?;
            }
            s.db.execute("UPDATE calendars SET url='jmap-account:' || substr(url, length('jmap-shared:')+1)
                WHERE account=?1 AND url GLOB 'jmap-shared:*'", [account])?;
            Ok(())
        })
    }

    /// Stream the cached originals and projections for one JMAP account.
    pub fn visit_jmap_events(
        &self,
        account: &str,
        prefix: &str,
        mut visit: impl FnMut(i64, &str, &str, Option<&str>, &str),
    ) -> Result<()> {
        let mut stmt = self.db.prepare(
            "SELECT e.id, e.url, e.etag, e.jmap_json, e.data FROM calendars c JOIN events e ON e.calendar=c.id
             WHERE c.account=?1 AND substr(c.url,1,length(?2))=?2",
        )?;
        let mut rows = stmt.query([account, prefix])?;
        while let Some(row) = rows.next()? {
            visit(
                row.get(0)?,
                row.get_ref(1)?.as_str()?,
                row.get_ref(2)?.as_str()?,
                row.get_ref(3)?.as_str_or_null()?,
                row.get_ref(4)?.as_str()?,
            );
        }
        Ok(())
    }

    pub fn update_jmap_projections(&self, projections: &[(i64, String, String)]) -> Result<usize> {
        self.transaction(|_| {
            if projections.is_empty() {
                return Ok(0);
            }
            let mut update = self.db.prepare("UPDATE events SET data=?3 WHERE id=?1 AND etag=?2")?;
            for (id, etag, data) in projections {
                anyhow::ensure!(update.execute(params![id, etag, data])? == 1, "Calendar event changed during refresh; retry");
            }
            self.events_changed();
            Ok(projections.len())
        })
    }

    pub fn put_jmap_event(&self, calendar: i64, url: &str, etag: &str, data: &str, raw: &str) -> Result<usize> {
        self.transaction(|_| {
            let changed = self.db.execute(
                "INSERT INTO events (calendar, url, etag, data, jmap_json) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (calendar, url) DO UPDATE SET etag=excluded.etag, data=excluded.data, jmap_json=excluded.jmap_json
                 WHERE events.etag != excluded.etag OR events.jmap_json IS NOT excluded.jmap_json OR events.data != excluded.data",
                params![calendar, url, etag, data, raw],
            )?;
            if changed > 0 { self.events_changed(); }
            Ok(changed)
        })
    }

    /// Report whether the event existed before removal.
    pub fn delete_event(&self, calendar: i64, url: &str) -> Result<bool> {
        let changed = self.db.execute("DELETE FROM events WHERE calendar = ?1 AND url = ?2", params![calendar, url])? > 0;
        if changed { self.events_changed(); }
        Ok(changed)
    }

    /// Removes addresses from the collected ones (completion).
    pub fn forget_addresses(&self, addresses: &[String]) -> Result<()> {
        let now = jiff::Timestamp::now().as_second();
        for a in addresses {
            self.db.execute("INSERT OR REPLACE INTO forgotten (address, at) VALUES (?1, ?2)", params![a.trim(), now])?;
        }
        Ok(())
    }

    /// Record participation by UID, recurrence slot and receiving identity so separate invited
    /// addresses retain independent responses.
    pub fn set_answered(&self, uid: &str, instance: i64, email: &str, partstat: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO answers (uid, instance, email, partstat) VALUES (?1, ?2, lower(?3), ?4)",
            params![uid, instance, email, partstat],
        )?;
        Ok(())
    }

    /// Recorded answers: (uid, instance, address in lower case) → answer.
    pub fn answered(&self) -> Result<std::collections::HashMap<(String, i64, String), String>> {
        let mut stmt = self.db.prepare("SELECT uid, instance, lower(email), partstat FROM answers")?;
        let rows = stmt.query_map([], |r| Ok(((r.get(0)?, r.get(1)?, r.get(2)?), r.get(3)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Invitation files already applied (or set aside) automatically.
    pub fn applied(&self) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self.db.prepare("SELECT file FROM applied WHERE outcome != 'retry'")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn dismiss_invitation(&self, file: &str) -> Result<()> {
        self.db.execute("INSERT INTO applied (file, outcome) VALUES (?1, 'dismissed')
                         ON CONFLICT(file) DO UPDATE SET outcome='dismissed', reason=''", [file])?;
        Ok(())
    }

    pub fn finish_invitation(&self, file: &str, outcome: &str, reason: &str) -> Result<()> {
        self.db.execute("INSERT INTO applied (file, outcome, reason) VALUES (?1, ?2, ?3)
                         ON CONFLICT(file) DO UPDATE SET outcome=excluded.outcome, reason=excluded.reason
                         WHERE applied.outcome='retry'", params![file, outcome, reason])?;
        Ok(())
    }

    pub fn invitation_failure(&self, file: &str, reason: &str) -> Result<()> {
        self.db.execute("INSERT INTO applied (file, outcome, tries, reason) VALUES (?1, 'retry', 1, ?2)
                         ON CONFLICT(file) DO UPDATE SET tries=tries+1, reason=excluded.reason,
                             outcome=CASE WHEN tries+1 >= 5 THEN 'failed' ELSE 'retry' END
                         WHERE applied.outcome='retry'", params![file, reason])?;
        let tries: i64 = self.db.query_row("SELECT tries FROM applied WHERE file=?1", [file], |r| r.get(0))?;
        if tries == 5 { log::warn!(path = file, detail = reason; "Invitation needs manual review after five failed attempts"); }
        else { log::info!(path = file, detail = reason; "Invitation attempt {tries}"); }
        Ok(())
    }

    pub fn add_calendar_log(&self, r: &crate::model::invite::Record) -> Result<()> {
        self.db.execute(
            "INSERT INTO calendar_log (at, direction, outcome, method, account, uid, instance, summary, people, detail, message_id, file)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![r.at, r.direction, r.outcome, r.method, r.account, r.uid, r.instance, r.summary, r.people, r.detail, r.message_id, r.file],
        )?;
        Ok(())
    }

    /// The calendar log, newest first.
    pub fn calendar_log(&self, limit: usize) -> Result<Vec<crate::model::invite::Record>> {
        let mut stmt = self.db.prepare(
            "SELECT at, direction, outcome, method, account, uid, instance, summary, people, detail, message_id, file
             FROM calendar_log ORDER BY at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(crate::model::invite::Record {
                at: r.get(0)?,
                direction: r.get(1)?,
                outcome: r.get(2)?,
                method: r.get(3)?,
                account: r.get(4)?,
                uid: r.get(5)?,
                instance: r.get(6)?,
                summary: r.get(7)?,
                people: r.get(8)?,
                detail: r.get(9)?,
                message_id: r.get(10)?,
                file: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Invitation files the calendar log has an entry for.
    pub fn calendar_log_files(&self) -> Result<std::collections::HashSet<String>> {
        let mut stmt = self.db.prepare("SELECT DISTINCT file FROM calendar_log WHERE file != ''")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Locate the source message by the queue filename derived from its Message-ID. Return its row
    /// and folder metadata.
    pub fn calendar_mail(&self, key: &str) -> Result<Option<CalendarMail>> {
        if key.is_empty() || key == "no-id" {
            return Ok(None);
        }
        let pattern = if key.chars().count() >= 100 { format!("{key}%") } else { key.to_string() };
        Ok(self
            .db
            .query_row(
                "SELECT m.id, f.account, f.name, f.special, m.date FROM messages m JOIN folders f ON f.id = m.folder_id
                 WHERE m.message_id LIKE ?1 ORDER BY (f.special = 'inbox') DESC, m.date DESC LIMIT 1",
                [pattern],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?)
    }

    pub fn forgotten(&self) -> Result<std::collections::HashMap<String, i64>> {
        let mut stmt = self.db.prepare("SELECT lower(address), at FROM forgotten")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    const SENDERS_SQL: &'static str = "SELECT max(sender), sender_addr, count(*), max(date) FROM messages
             WHERE sender_addr != '' GROUP BY lower(sender_addr)";

    /// Everyone who sent mail: (name, address, messages, latest date).
    pub fn senders(&self) -> Result<Vec<(String, String, u32, i64)>> {
        let mut stmt = self.db.prepare(Self::SENDERS_SQL)?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Local message ids for server search hits: (folder, uid) for IMAP.
    pub fn ids_for_uids(&self, folder: i64, uids: &[u32]) -> Result<Vec<i64>> {
        let mut stmt = self.db.prepare_cached("SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2")?;
        let mut out = vec![];
        for u in uids {
            if let Some(id) = stmt.query_row(params![folder, u], |r| r.get(0)).optional()? {
                out.push(id);
            }
        }
        Ok(out)
    }

}

fn attachment_names(db: &Connection, id: i64) -> Result<String> {
    let names: Vec<String> = db
        .prepare_cached("SELECT name FROM attachments WHERE message = ?1")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(names.join(" "))
}

#[derive(PartialEq)]
enum TextIndex {
    Headers,
    ReplaceBody,
    Rebuild,
}

fn reset_text_index(db: &Connection, id: i64) -> Result<()> {
    db.execute("DELETE FROM fts_body WHERE rowid = ?1", [id])?;
    db.execute("DELETE FROM message_snippets WHERE message = ?1", [id])?;
    index_headers(db, id, &attachment_names(db, id)?, true)
}

fn index_headers(db: &Connection, id: i64, names: &str, update_substrings: bool) -> Result<()> {
    let (subject, sender, addr, recipients): (String, String, String, String) = db.prepare_cached(
        "SELECT subject, sender, sender_addr, recipients FROM messages WHERE id = ?1"
    )?.query_row([id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let sender = if addr.is_empty() || sender == addr { sender } else { format!("{sender} {addr}") };
    let fields = params![id, subject, sender, recipients, names];
    db.prepare_cached(
        "INSERT OR REPLACE INTO fts (rowid, subject, sender, recipients, attachments) VALUES (?1, ?2, ?3, ?4, ?5)"
    )?.execute(fields)?;
    if update_substrings {
        db.prepare_cached(
            "INSERT OR REPLACE INTO fts_sub (rowid, subject, sender, recipients, attachments) VALUES (?1, ?2, ?3, ?4, ?5)"
        )?.execute(fields)?;
    }
    Ok(())
}

/// A signature or the encrypted body of a signed/encrypted message: part of
/// the message's protection, not something attached to it.
pub(crate) fn protection_part(name: &str, content_type: &str) -> bool {
    const TYPES: [&str; 6] = [
        "application/pgp-signature",
        "application/pgp-encrypted",
        "application/pkcs7-signature",
        "application/x-pkcs7-signature",
        "application/pkcs7-mime",
        "application/x-pkcs7-mime",
    ];
    const NAMES: [&str; 5] = ["signature.asc", "encrypted.asc", "msg.asc", "smime.p7s", "smime.p7m"];
    TYPES.contains(&content_type.to_ascii_lowercase().as_str()) || NAMES.contains(&name.to_ascii_lowercase().as_str())
}

fn truncate_utf8(s: &mut String, max: usize) {
    if s.len() > max {
        let mut cut = max;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod change_tests {
    use super::*;

    #[test]
    fn change_log_follows_real_changes_only() {
        let dir = std::env::temp_dir().join(format!("thurn-changes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let s = Store::open(&paths).unwrap();
        let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let start = s.change_seq().unwrap();
        let raw = b"From: a@x\r\nSubject: hi\r\nMessage-ID: <c1@x>\r\n\r\nbody\r\n";
        let h = parse_header(1, raw, None, raw.len() as u32, 0);
        s.insert_headers(f, &[h]).unwrap();
        let id = s.list(&[f]).unwrap()[0].id;
        let (seq, ids) = s.changes_since(start, 100).unwrap().unwrap();
        assert_eq!(ids, vec![id], "a new message is logged");
        s.set_flag(id, SEEN, true).unwrap();
        s.db.execute("UPDATE messages SET flags = flags, synced_flags = flags WHERE id = ?1", [id]).unwrap();
        let (seq2, ids) = s.changes_since(seq, 100).unwrap().unwrap();
        assert_eq!(ids, vec![id], "the flag change, once (rewriting the same flags isn't a change)");
        assert_eq!(seq2, seq + 1);
        assert_eq!(s.changes_since(seq2, 100).unwrap(), Some((seq2, vec![])));
        s.discard(id).unwrap();
        assert_eq!(s.changes_since(seq2, 100).unwrap().unwrap().1, vec![id], "removal is logged");
        s.prune_changes(1).unwrap();
        assert_eq!(s.changes_since(start, 100).unwrap(), None, "too old: reload everything");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn keywords_merge_three_ways() {
        let dir = std::env::temp_dir().join(format!("thurn-kw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let s = Store::open(&paths).unwrap();
        let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let raw = b"From: a@x\r\nSubject: hi\r\n\r\nbody\r\n";
        let mut h = parse_header(1, raw, None, raw.len() as u32, 0);
        h.keywords = "$label1".into();
        s.insert_headers(f, &[h]).unwrap();
        let id = s.list(&[f]).unwrap()[0].id;
        assert_eq!(s.row(id).unwrap().unwrap().keywords, "$label1", "from the server at first sync");
        // Apply disjoint local and remote keyword edits together.
        s.set_keyword(id, "$label2", true).unwrap();
        let pushes = s.merge_keywords(f, &[(1, "$label5".into())], IdentityKind::Imap, |_| true).unwrap();
        assert_eq!(s.row(id).unwrap().unwrap().keywords, "$label2 $label5");
        let target = s.capture(id, IdentityKind::Imap).unwrap().unwrap();
        assert_eq!(pushes, vec![(target.clone(), vec!["$label2".to_string()], vec![])], "only our change goes up");
        s.ack(std::slice::from_ref(&target), &EditDelta::Keywords(vec!["$label2".into()], vec![])).unwrap();
        assert!(s.merge_keywords(f, &[(1, "$label2 $label5".into())], IdentityKind::Imap, |_| true).unwrap().is_empty(), "in agreement");
        // Preserve a pending local removal despite stale server flags.
        s.set_keyword(id, "$label5", false).unwrap();
        let pushes = s.merge_keywords(f, &[], IdentityKind::Imap, |_| true).unwrap();
        assert_eq!(pushes, vec![(target, vec![], vec!["$label5".to_string()])]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn new_inbox_mail_only() {
        let dir = std::env::temp_dir().join(format!("thurn-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let s = Store::open(&paths).unwrap();
        let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let other = s.upsert_folder("a", "Lists", Some("/"), None, true).unwrap();
        let now = jiff::Timestamp::now().as_second();
        let mk = |uid: u32, subject: &str, date: i64, flags: u8| {
            let raw = format!("From: Ann <ann@x.example>\r\nSubject: {subject}\r\n\r\nx\r\n");
            parse_header(uid, raw.as_bytes(), Some(date), raw.len() as u32, flags)
        };
        let before = s.max_message_id().unwrap();
        s.insert_headers(inbox, &[mk(1, "fresh", now, 0), mk(2, "read", now, SEEN), mk(3, "old", now - 5 * 86_400, 0)]).unwrap();
        s.insert_headers(other, &[mk(1, "list", now, 0)]).unwrap();
        let new = s.new_inbox_mail(before, s.max_message_id().unwrap(), now - 86_400, now, &[]).unwrap();
        assert_eq!(new.iter().map(|n| n.2.as_str()).collect::<Vec<_>>(), ["fresh"], "unread, new, in an inbox");
        let end = s.max_message_id().unwrap();
        assert!(s.new_inbox_mail(before, end, now - 86_400, now + 1, &[]).unwrap().is_empty());
        assert_eq!(s.new_inbox_mail(before, end, now - 86_400, now + 1, &[inbox]).unwrap().len(), 1);
        assert!(s.new_inbox_mail(before, before, 0, 0, &[]).unwrap().is_empty());
        assert!(s.new_inbox_mail(end, end, 0, 0, &[]).unwrap().is_empty(), "nothing after the newest");
        let _ = std::fs::remove_dir_all(dir);
    }
}
