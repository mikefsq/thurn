//! Messages reside in Maildir. SQLite stores the index and sync state, which can be
//! rebuilt from Maildir and the server.

pub mod outbox;
mod marks;
pub use marks::{FlagColor, Mark};

// Both search and folder queries alias the message and its folder as m and f.
macro_rules! local_mark {
    ($field:literal) => {
        concat!("(SELECT ", $field, " FROM message_marks WHERE account=f.account
            AND message_key=coalesce(nullif(m.message_id,''),m.id))")
    };
}
macro_rules! effective_priority {
    () => { concat!("coalesce(", local_mark!("priority"), ",m.priority)") };
}
macro_rules! mark_columns {
    () => { concat!(", ", effective_priority!(), ", ", local_mark!("color")) };
}
pub mod browse;
pub mod local;
pub mod local_pim;
pub mod verify;
pub mod maintenance;
#[cfg(unix)]
pub mod privacy;
pub(crate) mod rename;
pub(crate) mod deletion;
mod scan;
mod locks;
use locks::{lock, maildir_lock};
pub(crate) use locks::lock_account;
mod downloads;
pub(crate) use downloads::Incoming;
mod sent_actions;
mod header_backfill;
mod event_index;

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
                        CASE WHEN f.special = 'drafts' AND m.body_state IN (1, 3) THEN m.file END, f.dir, f.account, m.sha256,", action_bits!(), mark_columns!()) };
}
mod remote_folders;
mod imap_ids;
mod history;
pub(crate) use history::MailHistory;

use crate::Paths;
use crate::compose::{DraftSchedule, Priority, draft_schedule};
use crate::maildir::{self, Entry};
use crate::platform::{filesystem, permissions};
use anyhow::{Context, Result};
use mail_parser::{MessageParser, MimeHeaders};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(crate) const MAX_BODY_ATTEMPTS: i64 = 6;

pub const SEEN: u8 = 1;
pub const ANSWERED: u8 = 2;
pub const FLAGGED: u8 = 4;
pub const DELETED: u8 = 8;
pub const DRAFT: u8 = 16;
pub const FORWARDED: u8 = 32;

/// The first supported database format. Only empty databases start at version zero.
const SCHEMA_VERSION: i64 = 7;
// Bump for additive changes to the schema or data migrations within this version.
const SCHEMA_REVISION: i64 = 1;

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

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value) WITHOUT ROWID;
-- One row per committed archive waiting for local publication or credential cleanup.
CREATE TABLE IF NOT EXISTS pending_conversions (
    archive_id TEXT PRIMARY KEY,
    old_account TEXT NOT NULL,
    source TEXT NOT NULL,
    target TEXT NOT NULL,
    root_inode INTEGER NOT NULL,
    parent_inode INTEGER NOT NULL,
    root_identity BLOB,
    parent_identity BLOB,
    original_hash TEXT NOT NULL,
    updated_hash TEXT NOT NULL,
    published INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
-- An unpublished row is a durable tombstone, even while config.toml still lists the account.
CREATE TABLE IF NOT EXISTS pending_deletions (
    id TEXT PRIMARY KEY,
    account TEXT NOT NULL,
    plan TEXT NOT NULL,
    phase TEXT NOT NULL DEFAULT 'marked'
        CHECK(phase IN ('marked','detached','cleared','published'))
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS folders (
    id INTEGER PRIMARY KEY,
    account TEXT NOT NULL,
    name TEXT NOT NULL,
    delim TEXT,
    special TEXT,
    selectable INTEGER NOT NULL DEFAULT 1,
    dir TEXT NOT NULL,
    uidvalidity INTEGER NOT NULL DEFAULT 0,
    highestmodseq INTEGER NOT NULL DEFAULT 0,
    server_exists INTEGER NOT NULL DEFAULT 0,
    scan_mtime INTEGER NOT NULL DEFAULT 0,
    remote_id TEXT,                          -- JMAP/Graph mailbox id
    UNIQUE (account, name)
);
-- The source row owns its receipt. Retiring that exact row clears it atomically.
CREATE TABLE IF NOT EXISTS imap_moves (
    message INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    source TEXT NOT NULL, epoch INTEGER NOT NULL, uid INTEGER NOT NULL, destination TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('copying','copied','held')),
    dest_epoch INTEGER, dest_uid INTEGER
);
-- JMAP/Graph identify messages by strings; the rest of the store uses a
-- small per-folder number (the IMAP UID, or one assigned here).
CREATE TABLE IF NOT EXISTS remote_ids (
    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    uid INTEGER NOT NULL,
    rid TEXT NOT NULL,
    PRIMARY KEY (folder_id, uid),
    UNIQUE (folder_id, rid)
);
CREATE INDEX IF NOT EXISTS remote_ids_by_rid ON remote_ids (rid);
CREATE TABLE IF NOT EXISTS graph_baselines (
    folder_id INTEGER PRIMARY KEY REFERENCES folders(id) ON DELETE CASCADE,
    remote_id TEXT NOT NULL,
    policy TEXT NOT NULL,
    next_url TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS graph_baseline_unseen (
    folder_id INTEGER NOT NULL REFERENCES graph_baselines(folder_id) ON DELETE CASCADE,
    uid INTEGER NOT NULL,
    PRIMARY KEY (folder_id, uid)
) WITHOUT ROWID;
-- Per-account sync state (JMAP state strings, Graph delta links).
CREATE TABLE IF NOT EXISTS account_state (
    account TEXT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (account, key)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    uid INTEGER NOT NULL,
    date INTEGER NOT NULL,                   -- Date: header (see list_date); what the list shows
    received INTEGER NOT NULL DEFAULT 0,     -- when the server got it (IMAP INTERNALDATE, JMAP receivedAt)
    sender TEXT NOT NULL,                    -- display name, else address (for the list)
    sender_addr TEXT NOT NULL DEFAULT '',
    recipients TEXT NOT NULL,
    subject TEXT NOT NULL,
    message_id TEXT,
    refs TEXT NOT NULL DEFAULT '',           -- References + In-Reply-To, oldest first
    size INTEGER NOT NULL,
    priority INTEGER NOT NULL DEFAULT 0,
    flags INTEGER NOT NULL DEFAULT 0,        -- current local flags
    synced_flags INTEGER NOT NULL DEFAULT 0, -- flags as last agreed with the server
    file TEXT,                               -- Maildir path relative to the folder dir
    sha256 TEXT,
    body_state INTEGER NOT NULL DEFAULT 0,   -- 0 not local, 1 local, 2 server won't give it, 3 local without attachments
    UNIQUE (folder_id, uid)
);
CREATE INDEX IF NOT EXISTS messages_by_date ON messages (folder_id, date DESC, id DESC);
CREATE INDEX IF NOT EXISTS messages_by_sha ON messages (sha256);
CREATE INDEX IF NOT EXISTS messages_by_msgid ON messages (message_id);
CREATE INDEX IF NOT EXISTS messages_with_refs ON messages(folder_id) WHERE refs != '';
CREATE INDEX IF NOT EXISTS messages_by_sender ON messages (sender_addr COLLATE NOCASE, date);
-- The sender history groups by lower(sender_addr). Cover its aggregates
-- in group order so SQLite can stream the result without a temporary sort.
CREATE INDEX IF NOT EXISTS messages_sender_history
    ON messages (lower(sender_addr), sender, sender_addr, date) WHERE sender_addr != '';
-- Message checks (see checks.rs): worst level and the findings, one per line
-- as level, tab, text. Recomputed whenever the message is shown.
-- Local filters (filters.rs): spam verdict S/H/U with spamicity, virus
-- signature, and how the message was used to train the spam filter
-- (NULL not, 0 as ham, 1 as spam).
CREATE TABLE IF NOT EXISTS jmap_body_retries (
    message INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    attempts INTEGER NOT NULL,
    retry_at INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS jmap_body_received AFTER UPDATE OF body_state ON messages
WHEN OLD.body_state = 0 AND NEW.body_state != 0 BEGIN
    DELETE FROM jmap_body_retries WHERE message = NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS partial_body_replaced AFTER UPDATE OF body_state ON messages
WHEN OLD.body_state = 3 AND NEW.body_state != 3 BEGIN
    DELETE FROM jmap_body_retries WHERE message = NEW.id;
END;
CREATE TABLE IF NOT EXISTS malware_scans (
    digest TEXT PRIMARY KEY,
    signature TEXT,
    detections TEXT
);
CREATE TABLE IF NOT EXISTS spam_training (
    account TEXT NOT NULL, digest TEXT NOT NULL, owner TEXT, claimed INTEGER,
    failures INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(account,digest)
);
CREATE TABLE IF NOT EXISTS spam_feedback (
    account TEXT NOT NULL, digest TEXT NOT NULL, spam INTEGER NOT NULL, trained INTEGER,
    PRIMARY KEY(account,digest)
);
CREATE TABLE IF NOT EXISTS filters (
    message INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    spam TEXT,
    spamicity REAL,
    virus TEXT,
    scanned INTEGER NOT NULL DEFAULT 0,
    trained INTEGER
);
-- Muted threads: any of these Message-IDs in a new message's References
-- (or as its own id) means it arrives read. Replies join the thread.
CREATE TABLE IF NOT EXISTS muted (message_id TEXT PRIMARY KEY);
-- addresses removed from Collected Addresses (back when you write to them again)
CREATE TABLE IF NOT EXISTS forgotten (address TEXT PRIMARY KEY COLLATE NOCASE, at INTEGER NOT NULL);
-- CardDAV address books and their cards (including device-only data)
CREATE TABLE IF NOT EXISTS books (
    id INTEGER PRIMARY KEY,
    account TEXT NOT NULL,
    url TEXT NOT NULL,
    name TEXT NOT NULL,
    ctag TEXT NOT NULL DEFAULT '',
    token TEXT NOT NULL DEFAULT '',
    UNIQUE (account, url)
);
-- CalDAV calendars and their objects (including device-only data)
CREATE TABLE IF NOT EXISTS calendars (
    id INTEGER PRIMARY KEY,
    account TEXT NOT NULL,
    url TEXT NOT NULL,
    name TEXT NOT NULL,
    color TEXT NOT NULL DEFAULT '',
    ctag TEXT NOT NULL DEFAULT '',
    token TEXT NOT NULL DEFAULT '',
    readonly INTEGER NOT NULL DEFAULT 0,
    components TEXT NOT NULL DEFAULT '',
    UNIQUE (account, url)
);
-- Blocked senders: their new mail goes to the account's Spam folder.
-- Your answers to invitations as thurn last sent (or first saw) them, per
-- event time (instance 0: the whole series): a different one in the
-- calendar was given on another device.
CREATE TABLE IF NOT EXISTS answers (uid TEXT NOT NULL, instance INTEGER NOT NULL, email TEXT NOT NULL COLLATE NOCASE, partstat TEXT NOT NULL, PRIMARY KEY (uid, instance, email));
-- invitation files (in invites/) already applied automatically
CREATE TABLE IF NOT EXISTS applied (file TEXT PRIMARY KEY);
-- Where each invitation file (in invites/) came from: the account that
-- received it, the message, which of its parts, and that part's digest.
-- Kept when the index is rebuilt. Nothing is applied automatically from a
-- file that has no row here, or that this row doesn't bear out (invite.rs).
CREATE TABLE IF NOT EXISTS invite_sources (
    file TEXT PRIMARY KEY,
    account TEXT NOT NULL,
    message_id TEXT NOT NULL,
    part INTEGER NOT NULL,
    sha256 TEXT NOT NULL
) WITHOUT ROWID;
-- Everything thurn did with calendar mail (see calendar_activity.rs):
-- answers and invitations sent (or that failed), ones you chose not to
-- send, what arrived and was applied or dismissed. Kept; never pruned.
CREATE TABLE IF NOT EXISTS calendar_log (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    direction TEXT NOT NULL,                 -- out, in
    outcome TEXT NOT NULL,
    method TEXT NOT NULL,
    account TEXT NOT NULL,
    uid TEXT NOT NULL,
    instance INTEGER NOT NULL DEFAULT 0,
    summary TEXT NOT NULL,
    people TEXT NOT NULL,
    detail TEXT NOT NULL,
    message_id TEXT NOT NULL DEFAULT '',
    file TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS blocked (address TEXT PRIMARY KEY COLLATE NOCASE, since INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS checks (
    message INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    level INTEGER NOT NULL,
    findings TEXT NOT NULL
);
-- Files other clients put in the Maildir that the server doesn't have yet
-- (new drafts, copies, moves). Matched to a UID once the server lists them.
CREATE TABLE IF NOT EXISTS pending (
    id INTEGER PRIMARY KEY,
    folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    file TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    message_id TEXT,
    date INTEGER NOT NULL,
    flags INTEGER NOT NULL,
    uploaded INTEGER NOT NULL DEFAULT 0,     -- 0 queued, 1 acknowledged, 2 awaiting a move or content match, 4 legacy acknowledgement
    UNIQUE (folder_id, file)
);
-- Any number per message; known from the MIME structure even before the
-- body is downloaded. on_server = not in the local copy.
CREATE TABLE IF NOT EXISTS attachments (
    message INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    type TEXT NOT NULL,
    size INTEGER NOT NULL,
    on_server INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS attachments_by_message ON attachments (message);
-- Keep existing combined rows searchable. New bodies have their own word
-- index so downloading mail doesn't tombstone every previously indexed header.
CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5 (
    subject, sender, recipients, attachments, body,
    content = '', contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 2'
);
CREATE VIRTUAL TABLE IF NOT EXISTS fts_body USING fts5 (
    body, content = '', contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS messages_fts_body_delete AFTER DELETE ON messages BEGIN
    DELETE FROM fts_body WHERE rowid = old.id;
END;
CREATE VIRTUAL TABLE IF NOT EXISTS fts_sub USING fts5 (
    subject, sender, recipients, attachments,
    content = '', contentless_delete = 1,
    tokenize = 'trigram'
);
CREATE TRIGGER IF NOT EXISTS messages_fts_delete AFTER DELETE ON messages BEGIN
    DELETE FROM fts WHERE rowid = old.id;
    DELETE FROM fts_sub WHERE rowid = old.id;
END;
";

/// The local filters' verdict: spam (S/H/U), spamicity, virus name.
pub type FilterRow = (Option<String>, Option<f64>, Option<String>);

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DavState {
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
}

pub struct ObjectRow {
    pub(crate) graph_versions: Option<String>,
    pub id: i64,
    pub collection: i64,
    pub url: String,
    pub etag: String,
    pub data: String,
}

impl ObjectRow {
    pub(crate) fn versions(&self) -> crate::graph_calendar::Versions {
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

/// SHA-256 of some bytes, in hex (as `invite_sources` and the index keep it).
pub fn digest(bytes: &[u8]) -> String {
    sha_hex(bytes)
}

#[cfg(test)]
thread_local! {
    static KEYWORD_PAUSE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
}
#[cfg(test)]
fn keyword_rmw_pause() {
    if let Some(f) = KEYWORD_PAUSE.take() { f(); }
}

mod target;
pub use target::{CapturedTarget, IdentityKind, RemoteIdentity};
pub(crate) use target::{EditDelta, KeywordEdit};

/// Return false across filesystems so the caller can switch to resumable copy.
fn rename_tree(from: &Path, to: &Path) -> Result<bool> {
    if let Some(parent) = to.parent() {
        permissions::private_dir().recursive(true).create(parent)?;
    }
    if to.is_dir() {
        std::fs::remove_dir(to)?;
    }
    match filesystem::rename_new(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Copies a folder tree, checking the length of every file.
fn copy_tree(from: &Path, to: &Path) -> Result<u64> {
    permissions::private_dir().recursive(true).create(to)?;
    let mut n = 0;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        #[cfg(windows)]
        permissions::check_path(&src)?;
        if e.file_type()?.is_dir() {
            n += copy_tree(&src, &dst)?;
        } else {
            let len = {
                let mut source = permissions::open_regular(&src)?;
                let mut target = permissions::private_file().create(true).truncate(true).open(&dst)?;
                let count = std::io::copy(&mut source, &mut target)?;
                #[cfg(windows)]
                target.sync_all()?;
                count
            };
            anyhow::ensure!(len == e.metadata()?.len(), "{}: copied short", src.display());
            n += len;
        }
    }
    Ok(n)
}

/// Remove source files only after verifying matching destination bytes. Reconcile new deliveries
/// before removing the original tree.
fn retire_tree(from: &Path, to: &Path) -> Result<usize> {
    let mut left = 0;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        #[cfg(windows)]
        {
            permissions::check_path(&src)?;
            permissions::check_path(&dst)?;
        }
        if e.file_type()?.is_dir() {
            let here = retire_tree(&src, &dst)?;
            left += here;
            if here == 0 {
                match std::fs::remove_dir(&src) {
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => left += 1,
                    r => r?,
                }
            }
        } else if same_file(&src, &dst)? || carry_over(&src, &dst)? {
            std::fs::remove_file(&src)?;
        } else {
            log::warn!("{}: differs from {} or is already there under another name; left in place", src.display(), dst.display());
            left += 1;
        }
    }
    Ok(left)
}

fn same_file(a: &Path, b: &Path) -> Result<bool> {
    match std::fs::metadata(b) {
        Ok(m) if m.is_file() && m.len() == std::fs::metadata(a)?.len() => Ok(std::fs::read(a)? == std::fs::read(b)?),
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Carry over completed deliveries made after copying began. Skip temporary and already copied
/// files.
fn carry_over(src: &Path, dst: &Path) -> Result<bool> {
    let (Some(name), Some(sub), Some(dir)) = (
        src.file_name().and_then(|n| n.to_str()),
        src.parent().and_then(Path::file_name).and_then(|n| n.to_str()),
        dst.parent(),
    ) else {
        return Ok(false);
    };
    let Some(folder) = dir.parent() else { return Ok(false) };
    if !matches!(sub, "cur" | "new") || name.starts_with('.') || dst.try_exists()? {
        return Ok(false);
    }
    let base = Entry::parse("cur", name).base;
    if maildir::list(folder)?.iter().any(|e| e.base == base) {
        return Ok(false);
    }
    permissions::private_dir().recursive(true).create(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let mut source = permissions::open_regular(src)?;
    let len = std::io::copy(&mut source, &mut tmp)?;
    anyhow::ensure!(len == source.metadata()?.len(), "{}: copied short", src.display());
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dst)?;
    filesystem::sync_dir(dir)?;
    log::info!("{}: arrived after the copy; carried over to {}", src.display(), dst.display());
    Ok(true)
}

/// Nothing is there (no such folder, or an empty one).
fn absent_or_empty(dir: &Path) -> Result<bool> {
    match std::fs::read_dir(dir) {
        Ok(mut d) => Ok(d.next().is_none()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(_) if dir.exists() && !dir.is_dir() => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Write the move ID last so the destination can prove its staged copy was complete.
const MOVE_MARKER: &str = ".thurn-move";

fn move_marker(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(MOVE_MARKER)).ok().map(|s| s.trim().to_string())
}

/// A move of an account's mail to another drive, remembered from before the
/// first file is copied until the original is gone (the `mail_move` entry in `account_state`).
#[derive(Clone, Debug, PartialEq)]
struct MailMove {
    /// Names this move: its staging folder and its completion marker carry it.
    id: String,
    /// The account's mail folder, where it was and where it goes.
    from: PathBuf,
    to: PathBuf,
    /// The new `mail_root` (what `to` is inside).
    root: PathBuf,
    /// Once placement is recorded, recovery can finish deleting verified source copies.
    placed: bool,
}

impl MailMove {
    fn text(&self) -> String {
        serde_json::json!({
            "id": self.id,
            "from": self.from.to_string_lossy(),
            "to": self.to.to_string_lossy(),
            "root": self.root.to_string_lossy(),
            "phase": if self.placed { "placed" } else { "copying" },
        })
        .to_string()
    }

    fn parse(text: &str) -> Result<Self> {
        let v: serde_json::Value = serde_json::from_str(text).context("the record of a mail move can't be read")?;
        let field = |k: &str| v[k].as_str().map(str::to_string).with_context(|| format!("the record of a mail move has no {k}"));
        Ok(Self {
            id: field("id")?,
            from: field("from")?.into(),
            to: field("to")?.into(),
            root: field("root")?.into(),
            placed: field("phase")? == "placed",
        })
    }

    /// Stage beside the destination so the final rename stays on one filesystem.
    fn staging(&self) -> PathBuf {
        let name = self.to.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        self.to.with_file_name(format!("{name}.thurn-moving-{}", self.id))
    }
}

pub struct Store {
    downloads: downloads::Shared,
    incoming: RefCell<Vec<i64>>,
    db: Connection,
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
    pub latest_sent_action: Option<crate::compose::SentAction>,
    pub flags: u8,
    pub has_body: bool,
    pub message_id: Option<String>,
    /// Referenced Message-IDs in ancestor order, oldest first.
    pub refs: String,
    /// Worst message-check level (0 none/fine … 3 dangerous), see `checks`.
    pub check: u8,
    /// First message from this sender (or anyone at their domain).
    pub new_sender: bool,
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
#[cfg(test)]
fn checkpoint(step: &str) {
    if std::env::var("THURN_TEST_CRASH_AT").as_deref() == Ok(step) {
        std::process::exit(86);
    }
}

pub(crate) fn sha_hex(raw: &[u8]) -> String {
    hash_string(&Sha256::digest(raw))
}

fn hash_string(hash: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(hash.len() * 2);
    for byte in hash {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

impl Store {
    /// Read an initialized index on a worker without rerunning migrations or taking a writer lock.
    pub fn open_reader(paths: &Paths) -> Result<Self> {
        let db = Connection::open_with_flags(paths.db(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        check_schema(&db, false)?;
        register_functions(&db)?;
        let roots = paths.mail_roots();
        Ok(Self { db, downloads: downloads::shared(paths), incoming: Default::default(), write_depth: Default::default(), calendar_changed: Default::default(), scan_changed: Default::default(), draft_schedules: RefCell::default(), mail: paths.mail(), roots: RefCell::new(roots), invites: paths.invites() })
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
        Ok(Self { db, downloads: downloads::shared(paths), incoming: Default::default(), write_depth: Default::default(), calendar_changed: Default::default(), scan_changed: Default::default(), draft_schedules: Default::default(), mail: paths.mail(),
            roots: RefCell::new(paths.mail_roots()), invites: paths.invites() })
    }

    pub fn cancel_reads_when(&mut self, cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<()> {
        self.db.progress_handler(2048, Some(move || cancelled.load(std::sync::atomic::Ordering::Relaxed)))?;
        Ok(())
    }

    pub fn open(paths: &Paths) -> Result<Self> {
        Self::open_index(paths, true)
    }

    /// Use an existing index without touching any Maildirs or starting migrations.
    fn index_only(paths: &Paths, db: Connection) -> Result<Self> {
        register_functions(&db)?;
        db.pragma_update(None, "foreign_keys", true)?;
        Ok(Self { db, downloads: downloads::shared(paths), incoming: Default::default(), write_depth: Default::default(), calendar_changed: Default::default(), scan_changed: Default::default(), draft_schedules: Default::default(), mail: paths.mail(),
            roots: Default::default(), invites: paths.invites() })
    }

    /// Detaching an account needs only its index, even if its mail paths conflict.
    pub(crate) fn open_index(paths: &Paths, maintain_mail: bool) -> Result<Self> {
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
        initialize_schema(&mut db)?;
        let roots = if maintain_mail { Default::default() } else { paths.mail_roots() };
        let s = Self { db, downloads: downloads::shared(paths), incoming: Default::default(), write_depth: Default::default(), calendar_changed: Default::default(), scan_changed: Default::default(), draft_schedules: RefCell::default(), mail: paths.mail(), roots: RefCell::new(roots), invites: paths.invites() };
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
                        "{account}: {name}: {} or its cur/new is missing; not recreated. Restore it (or create empty cur/, new/ and tmp/ to delete its mail on the server)",
                        dir.display()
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

    /// Relocate the Maildir before opening it when the account's configured root changes. Use a
    /// rename on the same filesystem and resumable copying across filesystems.
    fn move_mail(&self, paths: &Paths) -> Result<()> {
        // Resume an interrupted cross-device move before starting another one.
        // More than one background job can open the store after a settings
        // change. Serialize relocation and snapshot paths under the same lock.
        let _guard = rename::location_lock(paths, true)?;
        // Another process may have marked an account while we waited for this lock.
        verify::ensure_published(&self.db)?;
        let pending = self.mail_moves()?;
        let (accounts, archives) = if paths.config_file.try_exists()? {
            paths.mail_locations()?
        } else {
            Default::default()
        };
        self.roots.replace(accounts.iter().filter_map(|(key, path)| {
            let parent = path.parent()?;
            (parent != self.mail).then(|| (key.clone(), parent.to_owned()))
        }).collect());
        for (account, m) in pending {
            local::protect_archives(&m.from, &archives)?;
            local::protect_archives(&m.to, &archives)?;
            self.finish_mail_move(&account, m)?;
        }
        for (account, location) in accounts {
            let now = self.root(&account).to_path_buf();
            let own = location.file_name().context("Missing Maildir name")?;
            let was = self.state(&account, "mail_root")?.map(PathBuf::from).unwrap_or_else(|| {
                // On an index rebuild a custom directory already lives under its configured parent.
                if own != maildir::account_dir(&account).as_os_str() && location.is_dir() { now.clone() } else { self.mail.clone() }
            });
            self.check_maildir_name(&account, &was, own, &archives)?;
            let (from, to) = (was.join(own), now.join(own));
            local::protect_archives(&to, &archives)?;
            if was == now {
                #[cfg(unix)]
                privacy::protect_account(&to)?;
                if now != self.mail && self.state(&account, "mail_root")?.is_none() {
                    self.set_state(&account, "mail_root", Some(&now.to_string_lossy()))?;
                }
                continue;
            }
            if from.is_dir() {
                local::protect_archives(&from, &archives)?;
                #[cfg(unix)]
                privacy::protect_account(&from)?;
                if !absent_or_empty(&to)? {
                    anyhow::bail!("{account}: can't move its mail to {}: there's already a folder with mail there", to.display());
                }
                log::info!(account = account.as_str(); "moving its mail from {} to {}", from.display(), to.display());
                eprintln!("thurn: moving {}'s mail to {} …", crate::terminal_text(&account, false), crate::terminal_text(&now.to_string_lossy(), false));
                if !rename_tree(&from, &to).with_context(|| format!("{account}: moving its mail to {}", now.display()))? {
                    // Record the cross-device copy before writing so recovery can finish updating
                    // mail_root.
                    let m = MailMove { id: crate::compose::random_hex(8)?, from, to, root: now.clone(), placed: false };
                    self.set_mail_move(&account, Some(&m))?;
                    self.finish_mail_move(&account, m)?;
                    continue;
                }
            }
            self.set_state(&account, "mail_root", Some(&now.to_string_lossy()))?;
        }
        Ok(())
    }

    /// Cross-filesystem moves awaiting recovery, grouped by account.
    fn mail_moves(&self) -> Result<Vec<(String, MailMove)>> {
        let rows: Vec<(String, String)> = self
            .db
            .prepare("SELECT account, value FROM account_state WHERE key = 'mail_move' ORDER BY account")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter().map(|(account, text)| Ok((account, MailMove::parse(&text)?))).collect()
    }

    fn set_mail_move(&self, account: &str, m: Option<&MailMove>) -> Result<()> {
        self.set_state(account, "mail_move", m.map(MailMove::text).as_deref())
    }

    /// Resume from the recorded phase. Only a durable destination marker for this move authorizes
    /// switching mail_root and cleaning up the original. Preserve unrelated destination contents.
    fn finish_mail_move(&self, account: &str, m: MailMove) -> Result<()> {
        let complete = |m: &MailMove| move_marker(&m.to).as_deref() == Some(m.id.as_str());
        if !m.placed {
            if !complete(&m) {
                // The source is intact, so an incomplete destination can be copied again.
                if move_marker(&m.to).is_some() || !absent_or_empty(&m.to)? {
                    anyhow::bail!(
                        "{account}: its mail was being moved from {} to {}, but there is other mail at the destination. \
                         Both are left as they are: move one of them away, then start thurn again",
                        m.from.display(),
                        m.to.display()
                    );
                }
                anyhow::ensure!(
                    m.from.is_dir(),
                    "{account}: its mail was being moved from {} to {}, but the first isn't there (a drive that isn't mounted?). Nothing was changed",
                    m.from.display(),
                    m.to.display()
                );
                self.copy_into_place(&m, maildir::flush).with_context(|| format!("{account}: moving its mail to {}", m.root.display()))?;
                anyhow::ensure!(complete(&m), "{account}: the copy at {} isn't marked complete", m.to.display());
            }
            // Promote the completed destination copy to the active mail folder.
            let placed = MailMove { placed: true, ..m.clone() };
            self.transaction(|s| {
                s.set_state(account, "mail_root", Some(&m.root.to_string_lossy()))?;
                s.set_mail_move(account, Some(&placed))
            })?;
        }
        if m.from.exists() {
            anyhow::ensure!(
                complete(&m),
                "{account}: its mail was moved to {}, but that folder no longer says the move finished, and the original is still at {}. \
                 Nothing was removed. If your mail is all in the first, delete the second, then start thurn again",
                m.to.display(),
                m.from.display()
            );
            // Remove only confirmed copies. Another client may have delivered new mail during the
            // move.
            let mut left = retire_tree(&m.from, &m.to).with_context(|| format!("{account}: removing its old mail folder {}", m.from.display()))?;
            if left == 0 {
                match std::fs::remove_dir(&m.from) {
                    Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => left = 1,
                    r => r.with_context(|| format!("{account}: removing its old mail folder {}", m.from.display()))?,
                }
            }
            if left > 0 {
                log::warn!(
                    "{account}: its mail is now at {}. {left} file(s) in the old folder {} differ from the copy and were left there: check them, then delete that folder",
                    m.to.display(),
                    m.from.display()
                );
                eprintln!("thurn: {left} file(s) left in {}; see the log", crate::terminal_text(&m.from.to_string_lossy(), false));
            }
        }
        // Remove recovery metadata once the source is gone.
        if complete(&m) {
            match std::fs::remove_file(m.to.join(MOVE_MARKER)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        self.set_mail_move(account, None)
    }

    /// Mark the staged copy complete before renaming it into an absent or empty destination.
    fn copy_into_place(&self, m: &MailMove, flush: impl FnOnce(&Path) -> std::io::Result<()>) -> Result<()> {
        use std::io::Write;
        let stage = m.staging();
        if stage.exists() {
            std::fs::remove_dir_all(&stage)?;
        }
        if let Some(parent) = m.to.parent() {
            permissions::private_dir().recursive(true).create(parent)?;
        }
        copy_tree(&m.from, &stage)?;
        flush(&stage)?;
        // Mark the copy complete only after flushing it to disk.
        let mut marker = permissions::private_file().create(true).truncate(true).open(stage.join(MOVE_MARKER))?;
        marker.write_all(m.id.as_bytes())?;
        marker.sync_all()?;
        drop(marker);
        filesystem::sync_dir(&stage)?;
        if m.to.is_dir() {
            std::fs::remove_dir(&m.to)?;
        }
        filesystem::rename_new(&stage, &m.to)?;
        if let Some(parent) = m.to.parent() {
            filesystem::sync_dir(parent)?;
        }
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
    /// pending uploads.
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

    /// Exchange draft edits and changed envelope fields retain their message ID.
    pub(crate) fn refresh_graph_headers(&self, folder: i64, headers: &[Header]) -> Result<()> {
        self.transaction(|s| {
            let mut update = s.db.prepare_cached(
                "UPDATE messages SET subject=?3, sender=?4, sender_addr=?5, recipients=?6, date=?7,
                    received=?8, message_id=?9, refs=?10, size=coalesce(nullif(?11,0),size), priority=?12
                 WHERE folder_id=?1 AND uid=?2 AND (subject,sender,sender_addr,recipients,date,received,message_id,refs,size,priority)
                    IS NOT (?3,?4,?5,?6,?7,?8,?9,?10,coalesce(nullif(?11,0),size),?12) RETURNING id",
            )?;
            for h in headers {
                let fields = params![folder, h.uid, h.subject, h.sender, h.sender_addr, h.recipients,
                    h.date, h.received, h.message_id, h.refs, h.size, h.priority as i8];
                if let Some(id) = update.query_row(fields, |r| r.get(0)).optional()? {
                    if let Some(raw) = s.load_body(id)? {
                        s.index_body(id, &raw)?;
                    } else {
                        reset_text_index(&s.db, id)?;
                    }
                }
            }
            Ok(())
        })
    }

    pub fn insert_headers(&self, folder: i64, headers: &[Header]) -> Result<usize> {
        // New replies inherit the muted thread's read state.
        let added = self.transaction(|_| {
            let sent_account: Option<String> = self.db.query_row("SELECT account FROM folders WHERE id=?1 AND special='sent'", [folder], |r| r.get(0)).optional()?;
            let mut muted: HashSet<String> = self.db.prepare("SELECT message_id FROM muted")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let mut added = Vec::new();
            {
                let mut ins = self.db.prepare_cached(
                    "INSERT OR IGNORE INTO messages
                       (folder_id, uid, date, sender, sender_addr, recipients, subject, message_id, size, flags, synced_flags, refs, received,
                        keywords, synced_keywords, priority)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14, ?15)",
                )?;
                let mut att = self.db.prepare_cached("INSERT INTO attachments (message, name, type, size) VALUES (?1, ?2, ?3, ?4)")?;
                for h in headers {
                    if let Some(account) = &sent_account {
                        sent_actions::index_sent_header(&self.db, account, h.message_id.as_deref(), h.in_reply_to.as_deref(), &h.subject)?;
                    }
                    let mut flags = h.flags;
                    if !muted.is_empty() && (h.message_id.as_ref().is_some_and(|m| muted.contains(m)) || h.refs.split_whitespace().any(|r| muted.contains(r))) {
                        flags |= SEEN;
                        if let Some(m) = &h.message_id && muted.insert(m.clone()) {
                            self.db.execute("INSERT INTO muted (message_id) VALUES (?1)", [m])?;
                        }
                    }
                    if ins.execute(params![
                        folder, h.uid, h.date, h.sender, h.sender_addr, h.recipients, h.subject, h.message_id, h.size, flags, h.flags,
                        h.refs, h.received, h.keywords, h.priority as i8
                    ])? == 1
                    {
                        let id = self.db.last_insert_rowid();
                        for a in h.attachments.iter().filter(|a| !protection_part(&a.name, &a.content_type)) {
                            att.execute(params![id, a.name, a.content_type, a.size as i64])?;
                        }
                        index_headers(&self.db, id, &attachment_names(&self.db, id)?, true)?;
                        added.push((id, h.uid, h.message_id.clone()));
                    }
                }
            }
            Ok(added)
        })?;
        // Adopt another client's local copy when its server membership becomes known.
        if !added.is_empty() {
            self.transaction(|s| {
                let mut pending = s.db.prepare_cached(
                    "SELECT p.id, p.file FROM pending p JOIN messages m ON m.folder_id = p.folder_id AND m.message_id = p.message_id
                     WHERE m.id = ?1 AND m.file IS NULL AND p.moved_from IS NULL LIMIT 1",
                )?;
                for (id, uid, msgid) in &added {
                    if msgid.is_some()
                        && let Some((pid, file)) = pending.query_row([id], |r| Ok((r.get(0)?, r.get::<_, String>(1)?))).optional()?
                    {
                        s.adopt(folder, *id, *uid, pid, &file)?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(added.len())
    }

    /// Give a pending local file its UID: rename it and link it to the row.
    fn adopt(&self, folder: i64, id: i64, uid: u32, pending: i64, file: &str) -> Result<()> {
        let dir = self.dir(folder)?;
        anyhow::ensure!(file.contains('/'), "bad pending path");
        let from = Entry::from_rel(file);
        let (local, synced, reset): (u8, u8, bool) = self.db.query_row(
            "SELECT m.flags, m.synced_flags, p.uploaded = 2 FROM messages m, pending p WHERE m.id = ?1 AND p.id = ?2",
            params![id, pending], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let dirty = local ^ synced;
        let flags = if reset { local } else { (from.flags() & !dirty) | (local & dirty) };
        let to = from.with_uid(uid).with_flags(flags);
        if let Err(error) = maildir::rename(&dir, &from, &to) {
            if error.kind() != std::io::ErrorKind::NotFound { return Err(error.into()); }
            self.db.execute("DELETE FROM pending WHERE id = ?1", [pending])?;
            return Ok(());
        }
        let raw = std::fs::read(dir.join(to.rel()))?;
        let partial = crate::partial::has_placeholder(&raw);
        let flags = to.flags();
        self.db.execute(
            "UPDATE messages SET file = ?2, sha256 = iif(?5, NULL, ?3), partial_sha256 = iif(?5, ?3, NULL), body_state = iif(?5, 3, 1), flags = ?4 WHERE id = ?1",
            params![id, to.rel(), sha_hex(&raw), flags, partial],
        )?;
        self.index_body(id, &raw)?;
        self.db.execute("DELETE FROM pending WHERE id = ?1", [pending])?;
        Ok(())
    }

    /// Relink cached files by filename UID and Message-ID after rebuild. Fall back to Message-ID
    /// when JMAP or Graph local UIDs have changed.
    pub fn relink(&self, folder: i64) -> Result<usize> {
        self.transaction(|s| s.relink_files(folder, None))
    }

    fn relink_files(&self, folder: i64, candidates: Option<Vec<Entry>>) -> Result<usize> {
        let dir = self.dir(folder)?;
        // Resends and mailing lists can produce distinct messages with identical Message-IDs.
        let mut unlinked: HashMap<String, Vec<(i64, u32, u8)>> = HashMap::new();
        // Use the folder UID when no Message-ID is available.
        let mut no_msgid: HashMap<u32, (i64, u32, u8)> = HashMap::new();
        {
            let mut stmt = self.db.prepare("SELECT message_id, id, uid, flags FROM messages WHERE folder_id = ?1 AND file IS NULL")?;
            for r in stmt.query_map([folder], |r| Ok((r.get::<_, Option<String>>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))? {
                match r? {
                    (Some(m), id, uid, flags) => unlinked.entry(m).or_default().push((id, uid, flags)),
                    (None, id, uid, flags) => {
                        no_msgid.insert(uid, (id, uid, flags));
                    }
                }
            }
        }
        let files = if let Some(entries) = candidates {
            // The scan already excluded files owned by a message or queued
            // delivery. Do not walk the directory again with the writer held.
            entries
        } else {
            let in_use: HashSet<String> = self
                .db
                .prepare("SELECT file FROM messages WHERE folder_id = ?1 AND file IS NOT NULL
                          UNION ALL SELECT file FROM pending WHERE folder_id = ?1")?
                .query_map([folder], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?.into_iter()
                .map(|f| Entry::from_rel(&f).base)
                .collect();
            let mut files = maildir::list(&dir)?;
            files.retain(|e| !in_use.contains(&e.base));
            files
        };
        let mut linked = 0;
        for e in files {
            let Some(_) = e.uid() else { continue };  // External deliveries are indexed by the Maildir scan.
            let path = dir.join(e.rel());
            let raw = match std::fs::read(&path) {
                Ok(raw) => raw,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let msgid = MessageParser::default().parse_headers(&raw[..]).and_then(|m| m.message_id().map(str::to_string));
            let found = match msgid {
                // Prefer an exact UID match before falling back to Message-ID.
                Some(m) => unlinked.get_mut(&m).and_then(|rows| {
                    let i = rows.iter().position(|&(_, u, _)| Some(u) == e.uid()).unwrap_or(0);
                    (!rows.is_empty()).then(|| rows.swap_remove(i))
                }),
                None => e.uid().and_then(|u| no_msgid.remove(&u)),
            };
            match found {
                Some((id, uid, flags)) => {
                    let to = e.with_uid(uid).with_flags(flags);
                    maildir::rename(&dir, &e, &to)?;
                    // Partial downloads retain placeholders for deferred attachments.
                    let partial = crate::partial::has_placeholder(&raw);
                    self.db.execute(
                        "UPDATE messages SET file = ?2, sha256 = iif(?4, NULL, ?3), partial_sha256 = iif(?4, ?3, NULL), body_state = iif(?4, 3, 1) WHERE id = ?1",
                        params![id, to.rel(), sha_hex(&raw), partial],
                    )?;
                    self.index_body(id, &raw)?;
                    self.db.execute("DELETE FROM pending WHERE folder_id = ?1 AND file = ?2 AND uploaded = 0 AND moved_from IS NULL", params![folder, e.rel()])?;
                    linked += 1;
                }
                None => {}
            }
        }
        Ok(linked)
    }


    fn sync_rows<T, R>(&self, folder: i64, reported: &HashMap<u32, T>, select: &str, dirty: &str,
        read: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<(u32, R)>) -> Result<Vec<(u32, R)>> {
        let mut rows = Vec::new();
        let mut one = self.db.prepare_cached(&format!("{select} WHERE folder_id=?1 AND uid=?2"))?;
        for uid in reported.keys() {
            if let Some(row) = one.query_row(params![folder, uid], &read).optional()? { rows.push(row); }
        }
        let mut pending = self.db.prepare_cached(&format!("{select} WHERE folder_id=?1 AND {dirty}"))?;
        for row in pending.query_map([folder], read)? {
            let row = row?;
            if !reported.contains_key(&row.0) { rows.push(row); }
        }
        Ok(rows)
    }

    /// Compare each flag with its last synced value. For UIDs omitted from the server update,
    /// retain pending local edits. Return additions and removals to push per UID.
    pub fn merge_flags(&self, folder: i64, server: &[(u32, u8)], kind: IdentityKind) -> Result<Vec<(CapturedTarget, u8, u8)>> {
        let dir = self.dir(folder)?;
        self.transaction(|_| {
            let reported: HashMap<u32, u8> = server.iter().copied().collect();
            let rows = self.sync_rows(folder, &reported,
                "SELECT uid,id,flags,synced_flags,file FROM messages", "flags != synced_flags",
                |r| Ok((r.get(0)?, (r.get::<_, i64>(1)?, r.get::<_, u8>(2)?, r.get::<_, u8>(3)?, r.get::<_, Option<String>>(4)?))))?;
            let mut pushes = Vec::new();
            for (uid, (id, local, base, file)) in rows {
                let server = *reported.get(&uid).unwrap_or(&base);
                let graph = kind == IdentityKind::Graph;
                let project = |f| if graph { crate::graph_inbox::graph_verb(f) } else { f };
                let dirty = project(local) ^ project(base);
                let mut merged = (local & dirty) | (server & !dirty);
                if graph {
                    let verbs = ANSWERED | FORWARDED;
                    if dirty & verbs != 0 || local & verbs == verbs && server & FORWARDED != 0 {
                        merged = (merged & !verbs) | (local & verbs);
                    }
                }
                if merged != local
                    && let Some(file) = &file
                {
                    let from = Entry::from_rel(file);
                    let to = from.with_flags(merged);
                    lock(&self.downloads).expect_file(&self.db, folder, &dir, id, Some(&from), &to);
                    if maildir::rename(&dir, &from, &to).is_ok() {
                        self.db.execute("UPDATE messages SET file = ?2 WHERE id = ?1", params![id, to.rel()])?;
                    }
                }
                // The Maildir T flag has no JMAP keyword. Graph also treats
                // draft status as read-only. Keep these edits local.
                let writable = match kind {
                    IdentityKind::Imap => u8::MAX,
                    IdentityKind::Remote => !DELETED,
                    IdentityKind::Graph => !(DRAFT | DELETED),
                };
                let desired = (project(merged) & writable) | (server & !writable);
                if desired != server && let Some(t) = Self::capture_from(&self.db, id, kind)? {
                    pushes.push((t, desired & !server, server & !desired));
                }
                if merged != local || server != base {
                    self.db.execute("UPDATE messages SET flags = ?2, synced_flags = ?3 WHERE id = ?1", params![id, merged, server])?;
                }
            }
            Ok(pushes)
        })
    }

    /// Apply the three-way merge per keyword and return the additions and removals to push for
    /// each UID.
    pub(crate) fn merge_keywords(&self, folder: i64, server: &[(u32, String)], kind: IdentityKind,
        syncable: impl Fn(&str) -> bool) -> Result<Vec<KeywordEdit>> {
        self.transaction(|_| {
            let reported: HashMap<u32, &str> = server.iter().map(|(u, k)| (*u, k.as_str())).collect();
            let rows = self.sync_rows(folder, &reported,
                "SELECT uid,id,keywords,synced_keywords FROM messages", "keywords != synced_keywords",
                |r| Ok((r.get(0)?, (r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))))?;
            let set = |s: &str| s.split_whitespace().map(str::to_string).collect::<std::collections::BTreeSet<String>>();
            let mut pushes = Vec::new();
            #[cfg(test)]
            keyword_rmw_pause();
            for (uid, (id, local, base)) in rows {
                let (l, b) = (set(&local), set(&base));
                let mut s = reported.get(&uid).map(|k| set(k)).unwrap_or_else(|| b.clone());
                s.retain(|k| syncable(k));
                // Merge each keyword independently, preferring local edits since the previous sync.
                let all: std::collections::BTreeSet<&String> = l.iter().chain(&b).chain(&s).collect();
                let merged: std::collections::BTreeSet<String> = all
                    .into_iter()
                    .filter(|k| if !syncable(k) || l.contains(*k) != b.contains(*k) { l.contains(*k) } else { s.contains(*k) })
                    .cloned()
                    .collect();
                let joined = merged.iter().cloned().collect::<Vec<_>>().join(" ");
                let server_joined = s.iter().cloned().collect::<Vec<_>>().join(" ");
                let add: Vec<_> = merged.difference(&s).filter(|k| syncable(k)).cloned().collect();
                if (!add.is_empty() || !s.is_subset(&merged)) && let Some(t) = Self::capture_from(&self.db, id, kind)? {
                    pushes.push((t, add, s.difference(&merged).cloned().collect()));
                }
                if joined != local || server_joined != base {
                    self.db.execute("UPDATE messages SET keywords = ?2, synced_keywords = ?3 WHERE id = ?1", params![id, joined, server_joined])?;
                }
            }
            Ok(pushes)
        })
    }

    /// Keep local tag edits pending until acknowledged by the server.
    pub fn set_keyword(&self, id: i64, keyword: &str, on: bool) -> Result<()> {
        self.transaction(|_| {
            let kw: String = self.db.query_row("SELECT keywords FROM messages WHERE id = ?1", [id], |r| r.get(0))?;
            #[cfg(test)]
            keyword_rmw_pause();
            let mut set: std::collections::BTreeSet<&str> = kw.split_whitespace().collect();
            if on {
                set.insert(keyword);
            } else {
                set.remove(keyword);
            }
            let joined = set.into_iter().collect::<Vec<_>>().join(" ");
            self.db.execute("UPDATE messages SET keywords = ?2 WHERE id = ?1", params![id, joined])?;
            Ok(())
        })
    }

    /// The user changed flags in thurn: rename the file, keep it dirty
    /// until the server has it.
    pub fn set_flag(&self, id: i64, flag: u8, on: bool) -> Result<()> {
        self.transaction(|_| {
            let (folder, flags, file, account, folder_dir): (i64, u8, Option<String>, String, String) = self.db.query_row(
                "SELECT m.folder_id, m.flags, m.file, f.account, f.dir FROM messages m JOIN folders f ON f.id=m.folder_id WHERE m.id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
            if is_local_dir(&folder_dir) {
                let root = self.state(&account, "local.path")?.context("Local mailbox is no longer attached")?;
                let local = crate::config::LocalMailbox { name: account, display_name: None, path: root.into() };
                return self.local_flag(&local, id, flag, on);
            }
            let new = if on { flags | flag } else { flags & !flag };
            let mut file = file;
            if let Some(f) = &file {
                let dir = self.dir(folder)?;
                let from = Entry::from_rel(f);
                let to = from.with_flags(new);
                lock(&self.downloads).expect_file(&self.db, folder, &dir, id, Some(&from), &to);
                if let Err(e) = maildir::rename(&dir, &from, &to) {
                    // A previous attempt may have renamed the file before its SQLite commit.
                    if e.kind() != std::io::ErrorKind::NotFound || !dir.join(to.rel()).is_file() { return Err(e.into()); }
                }
                file = Some(to.rel());
            }
            self.db.execute("UPDATE messages SET flags = ?2, file = ?3 WHERE id = ?1", params![id, new, file])?;
            Ok(())
        })
    }

    pub fn delete_uids(&self, folder: i64, uids: &[u32]) -> Result<()> {
        let dir = self.dir(folder)?;
        self.transaction(|_| {
            {
                let mut get = self.db.prepare_cached("SELECT file FROM messages WHERE folder_id = ?1 AND uid = ?2")?;
                let mut del = self.db.prepare_cached("DELETE FROM messages WHERE folder_id = ?1 AND uid = ?2")?;
                for uid in uids {
                    if let Some(Some(file)) = get.query_row(params![folder, uid], |r| r.get::<_, Option<String>>(0)).optional()? {
                        let _ = std::fs::remove_file(dir.join(file));
                    }
                    del.execute(params![folder, uid])?;
                }
            }
            Ok(())
        })
    }


    /// Count retries even during backoff. Exhausted partials retain their readable copy.
    pub(crate) fn body_count(&self, folder: i64, since: Option<i64>, max_size: u64, partial: bool) -> Result<usize> {
        let sql = if partial {
            concat!("SELECT count(*) ", body_window!(partial), " AND coalesce(r.attempts,0)<?4")
        } else {
            concat!("SELECT count(*) FROM messages m WHERE ", body_window!(missing))
        };
        let mut stmt = self.db.prepare_cached(sql)?;
        let values = [folder, since.unwrap_or(i64::MIN), max_size as i64, MAX_BODY_ATTEMPTS as i64];
        let count = stmt.parameter_count();
        Ok(stmt.query_row(rusqlite::params_from_iter(&values[..count]), |r| r.get::<_, i64>(0))?.try_into()?)
    }

    /// Keep literal states so SQLite can select the corresponding partial index.
    pub(crate) fn downloads_due(&self, folder: i64, since: Option<i64>, max_size: u64, limit: usize, partial: bool) -> Result<Vec<(u32, i64, u32)>> {
        let sql = if partial {
            concat!("SELECT m.uid,m.id,m.size ", body_window!(partial),
                " AND (r.retry_at IS NULL OR (r.retry_at<=unixepoch() AND r.attempts<?5)) ORDER BY m.received DESC LIMIT ?4")
        } else {
            concat!("SELECT m.uid,m.id,m.size ", body_window!(join), body_window!(missing),
                " AND (r.retry_at IS NULL OR r.retry_at<=unixepoch()) ORDER BY m.received DESC LIMIT ?4")
        };
        let mut stmt = self.db.prepare_cached(sql)?;
        let values = [folder, since.unwrap_or(i64::MIN), max_size as i64, limit as i64, MAX_BODY_ATTEMPTS as i64];
        let count = stmt.parameter_count();
        Ok(stmt.query_map(rusqlite::params_from_iter(&values[..count]),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    /// A mailbox update may remove an in-flight message and reuse its folder UID.
    /// Check the original row inside the same transaction as the write.
    pub(crate) fn pending_body_attempts(&self, id: i64, folder: i64, uid: u32) -> Result<Option<i64>> {
        let mut query = self.db.prepare_cached(
            "SELECT coalesce(r.attempts, 0) FROM messages m LEFT JOIN jmap_body_retries r ON r.message=m.id
             WHERE m.id=?1 AND m.folder_id=?2 AND m.uid=?3 AND m.body_state IN (0,3)"
        )?;
        Ok(query.query_row(params![id, folder, uid], |row| row.get(0)).optional()?)
    }

    pub(crate) fn defer_body(&self, folder: i64, uid: u32) -> Result<()> {
        self.db.execute("INSERT INTO jmap_body_retries(message, attempts, retry_at)
            SELECT id, 1, unixepoch()+60 FROM messages WHERE folder_id=?1 AND uid=?2 AND body_state IN (0,3)
            ON CONFLICT(message) DO UPDATE SET retry_at=unixepoch()+min(3600, 60 << min(attempts, 6)), attempts=attempts+1",
            params![folder, uid])?;
        Ok(())
    }

    pub(crate) fn body_retry_status(&self, folder: i64, since: Option<i64>, max_size: u64) -> Result<(Option<i64>, i64)> {
        // Start from the few deferred messages even for a very large folder.
        Ok(self.db.query_row("SELECT min(r.retry_at), count(*) FILTER (WHERE r.retry_at>unixepoch()) FROM jmap_body_retries r
            CROSS JOIN messages m ON m.id=r.message
            WHERE m.folder_id=?1 AND m.body_state IN (0,3) AND m.received>=?2 AND m.size<=?3 AND r.attempts<?4",
            params![folder, since.unwrap_or(i64::MIN), max_size as i64, MAX_BODY_ATTEMPTS], |row| Ok((row.get(0)?, row.get(1)?)))?)
    }

    pub(crate) fn graph_body_retry(&self, account: &str, since: Option<i64>, max_size: u64) -> Result<Option<i64>> {
        Ok(self.db.query_row("SELECT min(r.retry_at) FROM jmap_body_retries r
            CROSS JOIN messages m ON m.id=r.message CROSS JOIN folders f ON f.id=m.folder_id
            WHERE f.account=?1 AND m.body_state=0 AND m.received>=?2 AND m.size<=?3",
            params![account, since.unwrap_or(i64::MIN), max_size as i64], |r| r.get(0))?)
    }

    pub(crate) fn retry_deferred_bodies(&self, folder: i64) -> Result<()> {
        self.db.execute("UPDATE messages SET body_state=0 WHERE folder_id=?1 AND body_state=2", [folder])?;
        Ok(())
    }

    /// Backfill gives up on these (body_state = 2); opening them still retries.
    pub fn mark_body_unavailable(&self, folder: i64, uids: &[u32]) -> Result<()> {
        for &uid in uids { self.mark_missing_unavailable(folder, uid)?; }
        Ok(())
    }

    pub(crate) fn mark_missing_unavailable(&self, folder: i64, uid: u32) -> Result<bool> {
        Ok(self.db.execute("UPDATE messages SET body_state = 2 WHERE folder_id = ?1 AND uid = ?2 AND body_state = 0",
            params![folder, uid])? > 0)
    }

    /// Save a downloaded message into the Maildir (hard-linking an identical
    /// copy if one exists), index its text, queue calendar invites.
    pub fn store_body(&self, folder: i64, uid: u32, raw: &[u8]) -> Result<()> {
        self.store_message(folder, uid, raw, false)
    }

    /// A cached message with placeholders for deferred parts.
    pub fn store_partial(&self, folder: i64, uid: u32, raw: &[u8]) -> Result<()> {
        self.store_message(folder, uid, raw, true)
    }

    fn store_message(&self, folder: i64, uid: u32, raw: &[u8], partial: bool) -> Result<()> {
        self.transaction(|_| {
            let Some((id, date, flags, old_file, first_download)) = self
                .db
                .query_row(
                    "SELECT id, date, flags, file,
                            body_state IN (0, 2) AND file IS NULL AND sha256 IS NULL AND partial_sha256 IS NULL
                     FROM messages WHERE folder_id = ?1 AND uid = ?2",
                    params![folder, uid],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, u8>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, bool>(4)?)),
                )
                .optional()?
            else {
                return Ok(());
            };
            let index = if first_download { TextIndex::Headers } else { TextIndex::ReplaceBody };
            if partial {
                let sha = sha_hex(raw);
                let entry = maildir::new_entry(date, &sha, uid, flags);
                let dir = self.dir(folder)?;
                lock(&self.downloads).expect_file(&self.db, folder, &dir, id, None, &entry);
                maildir::deliver_download(&dir, &entry, raw, None)?;
                if let Some(old) = old_file.filter(|o| *o != entry.rel()) {
                    let _ = std::fs::remove_file(dir.join(old));
                }
                self.db.execute(
                    "UPDATE messages SET file = ?2, sha256 = NULL, partial_sha256 = ?3, body_state = 3 WHERE id = ?1",
                    params![id, entry.rel(), sha],
                )?;
                return self.index_download(id, raw, index);
            }
            let sha = sha_hex(raw);
            let dir = self.dir(folder)?;

            // Reuse an identical local delivery if another client already stored it.
            let pending: Option<(i64, String)> = self
                .db
                .query_row(
                    "SELECT id, file FROM pending WHERE folder_id = ?1 AND sha256 = ?2 AND moved_from IS NULL LIMIT 1",
                    params![folder, sha],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((pid, file)) = pending {
                return self.adopt(folder, id, uid, pid, &file);
            }

            let entry = maildir::new_entry(date, &sha, uid, flags);
            let twin = self.same_content(&sha)?;
            lock(&self.downloads).expect_file(&self.db, folder, &dir, id, None, &entry);
            maildir::deliver_download(&dir, &entry, raw, twin.as_deref())?;
            if let Some(old) = old_file.filter(|o| *o != entry.rel()) {
                let _ = std::fs::remove_file(dir.join(old));
            }
            self.db.execute(
                "UPDATE messages SET file = ?2, sha256 = ?3, partial_sha256 = NULL, body_state = 1 WHERE id = ?1",
                params![id, entry.rel(), sha],
            )?;
            self.index_download(id, raw, index)
        })
    }

    /// Path of an existing local file with this content (for hard links).
    fn same_content(&self, sha: &str) -> Result<Option<PathBuf>> {
        Ok(self.db.query_row(
            "SELECT f.account, f.dir, m.file FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE m.sha256 = ?1 AND m.file IS NOT NULL LIMIT 1",
            [sha], |r| self.message_path(r).map(|(path, _)| path),
        ).optional()?.filter(|p| p.exists()))
    }

    fn index_body(&self, id: i64, raw: &[u8]) -> Result<()> {
        self.index_download(id, raw, TextIndex::Rebuild)
    }

    fn index_download(&self, id: i64, raw: &[u8], index: TextIndex) -> Result<()> {
        let previous = (index != TextIndex::Rebuild).then(|| attachment_names(&self.db, id)).transpose()?;
        // Count deferred attachment markers separately from locally available parts.
        self.db.execute("DELETE FROM attachments WHERE message = ?1", [id])?;
        let mime = crate::attachments::PreviewMime::for_index(raw);
        let msg = MessageParser::default().parse(mime.raw());
        let attachments = msg.as_ref().map(|m| mime.attachments(m)).unwrap_or_default();
        // Only complete deliveries, never header sync, deferred files or an
        // index rebuild. Publish IDs after commit so the worker can read them.
        if index != TextIndex::Rebuild && !attachments.is_empty() && !attachments.iter().any(|a| a.on_server) {
            self.incoming.borrow_mut().push(id);
        }
        for a in attachments.into_iter().filter(|a| !protection_part(&a.name, &a.content_type)) {
            self.db.execute(
                "INSERT INTO attachments (message, name, type, size, on_server) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, a.name, a.content_type, a.size as i64, a.on_server],
            )?;
        }
        let mut body = String::new();
        if let Some(msg) = msg {
            let priority = Priority::from_message(&msg);
            if priority != Priority::Normal {
                self.db.prepare_cached("UPDATE messages SET priority=?2 WHERE id=?1 AND priority=0")?
                    .execute(params![id, priority as i8])?;
            }
            for i in 0..msg.text_body_count() {
                if let Some(t) = msg.body_text(i) {
                    body.push_str(&t);
                    body.push('\n');
                }
            }
            truncate_utf8(&mut body, INDEX_TEXT_LIMIT);
            if let Some(parent) = sent_actions::direct_parent(&msg) {
                let account: Option<String> = self.db.prepare_cached("SELECT f.account FROM messages m JOIN folders f ON f.id=m.folder_id
                    WHERE m.id=?1 AND f.special='sent'")?.query_row([id], |r| r.get(0)).optional()?;
                if let Some(account) = account { sent_actions::index_sent_header(&self.db, &account, msg.message_id(), Some(&parent), msg.subject().unwrap_or_default())?; }
            }
            self.queue_invites(id, &msg)?;
        }
        let names = attachment_names(&self.db, id)?;
        let changed = previous.as_deref() != Some(names.as_str());
        // A previous download may still have its body in the original word
        // index. Remove those terms once when replacing a legacy message.
        if changed || (index == TextIndex::ReplaceBody && !self.db.prepare_cached(
            "SELECT 1 FROM fts_body WHERE rowid = ?1"
        )?.exists([id])?) {
            index_headers(&self.db, id, &names, changed)?;
        }
        self.db.prepare_cached("INSERT OR REPLACE INTO fts_body(rowid, body) VALUES (?1, ?2)")?
            .execute(params![id, body])?;
        Ok(())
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
        for (i, part) in msg.parts.iter().enumerate() {
            let is_cal = part.is_content_type("text", "calendar")
                || part.is_content_type("application", "ics")
                || part.attachment_name().is_some_and(|n| n.to_ascii_lowercase().ends_with(".ics"));
            if !is_cal {
                continue;
            }
            if account.is_none() { account = self.account_of(id)?; }
            permissions::private_dir().recursive(true).create(&self.invites)?;
            let legacy = self.invites.join(format!("{key}-{i}.ics"));
            // Keep legacy queue entries in place. A second file would trigger a duplicate new-mail
            // notification.
            let (Some(account), Some(message_id), false) = (&account, message_id, legacy.exists()) else {
                if !legacy.exists() {
                    filesystem::replace_private(&legacy, part.contents())?;  // Further lookup requires a Message-ID.
                }
                continue;
            };
            let tag = &sha_hex(format!("{account}\0{message_id}\0{i}").as_bytes())[..12];
            let name = format!("{key}-{i}.{tag}.ics");
            let path = self.invites.join(&name);
            if !path.exists() {
                filesystem::replace_private(&path, part.contents())?;
            }
            self.db.execute(
                "INSERT OR IGNORE INTO invite_sources (file, account, message_id, part, sha256) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![name, account, message_id, i as i64, sha_hex(part.contents())],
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
    pub(crate) const OUTBOX_SIGNAL: &str = ".outbox-changed";

    pub(crate) fn signal(&self, name: &str) {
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
        let value = f(self)?;
        if self.calendar_changed.get() {
            event_index::flush(&tx)?;
        }
        tx.commit()?;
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

    pub fn load_body(&self, id: i64) -> Result<Option<Vec<u8>>> {
        Ok(self.read_cached_body(id, true, None)?.map(|(raw, _)| raw))
    }

    /// Return the digest computed over the exact bytes read. Some local
    /// messages have no expected hash, so calculate it on demand for those.
    pub(crate) fn load_for_scan(&self, id: i64) -> Result<Option<(Vec<u8>, String)>> {
        Ok(self.read_cached_body(id, false, None)?.map(|(raw, hash)| {
            let hash = if hash.is_empty() { sha_hex(&raw) } else { hash };
            (raw, hash)
        }))
    }

    /// Only full MIME is suitable for exporting outside the managed cache.
    pub fn load_complete_body(&self, id: i64) -> Result<Option<Vec<u8>>> {
        Ok(self.read_cached_body(id, false, None)?.map(|(raw,_)| raw).filter(|raw| !crate::partial::has_placeholder(raw)))
    }

    /// Read incrementally for the preview. The digest returned here covers
    /// the complete bytes read, before any decryption or MIME projection.
    pub fn load_preview_body(&self, id: i64, cancelled: &std::sync::atomic::AtomicBool) -> Result<Option<(Vec<u8>, String)>> {
        self.read_cached_body(id, true, Some(cancelled))
    }

    fn read_cached_body(&self, id: i64, include_partial: bool, cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<Option<(Vec<u8>, String)>> {
        let hit = self.db.query_row(
            "SELECT f.account, f.dir, m.file, m.sha256 FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE m.id = ?1 AND (m.body_state = 1 OR (?2 AND m.body_state = 3)) AND m.file IS NOT NULL",
            params![id, include_partial],
            |r| Ok((self.message_path(r)?, r.get::<_, Option<String>>(3)?)),
        ).optional()?;
        let Some(((path, file), sha)) = hit else { return Ok(None) };
        let read = || -> std::io::Result<(Vec<u8>, String)> {
            use std::io::Read;
            let Some(cancel) = cancel else {
                let raw = std::fs::read(path)?;
                let hash = if sha.is_some() { sha_hex(&raw) } else { String::new() };
                return Ok((raw,hash));
            };
            let mut input = std::fs::File::open(path)?;
            let mut raw = Vec::with_capacity(input.metadata()?.len().min(64 << 20) as usize);
            let mut hash = Sha256::new();
            let mut buf = [0; 64 * 1024];
            loop {
                if cancel.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(std::io::Error::other("preview cancelled"));
                }
                let n = match input.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                hash.update(&buf[..n]);
                raw.extend_from_slice(&buf[..n]);
            }
            Ok((raw, hash_string(&hash.finalize())))
        };
        match read() {
            // Don't invalidate a replacement that arrived while reading.
            Ok((_, hash)) if sha.as_ref().is_some_and(|s| s != &hash) => {
                self.db.execute("UPDATE messages SET body_state=0 WHERE id=?1 AND file=?2 AND sha256=?3", params![id,file,sha])?;
                Ok(None)
            }
            Ok(result) => Ok(Some(result)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Local copy lacks attachments (body_state 3).
    pub fn is_partial(&self, id: i64) -> Result<bool> {
        Ok(self.db.query_row("SELECT body_state = 3 FROM messages WHERE id = ?1", [id], |r| r.get(0)).optional()?.unwrap_or(false))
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

    /// The unread messages in a folder.
    /// Snapshot just the IDs. Message movement during a long operation must
    /// not make it target new arrivals or skip the next page.
    pub fn mark_folder_read(&self, folder: i64) -> Result<usize> {
        self.db.execute_batch("CREATE TEMP TABLE IF NOT EXISTS mark_read_ids(id INTEGER PRIMARY KEY);
                               DELETE FROM temp.mark_read_ids")?;
        self.db.execute("INSERT INTO temp.mark_read_ids SELECT id FROM messages WHERE folder_id=?1 AND flags&1=0", [folder])?;
        let result = (|| {
            let mut after = 0;
            let mut count = 0;
            let mut page = self.db.prepare(
                "SELECT id FROM temp.mark_read_ids WHERE id>?1 ORDER BY id LIMIT 128")?;
            loop {
                let ids = page.query_map([after], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                if ids.is_empty() { break; }
                for id in ids {
                    // Retain the per-file transaction for Maildir renames.
                    count += self.transaction(|s| {
                        if s.folder_of(id)? != Some(folder) { return Ok(0); }
                        s.set_flag(id, SEEN, true)?;
                        Ok(1)
                    })?;
                    after = id;
                }
            }
            Ok(count)
        })();
        self.db.execute_batch("DROP TABLE temp.mark_read_ids")?;
        result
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

    pub(crate) fn hold_upload(&self, id: i64) -> Result<bool> {
        Ok(self.db.execute("UPDATE pending SET upload_failures = 3 WHERE id = ?1 AND upload_failures < 3", [id])? == 1)
    }

    pub(crate) fn upload_failed(&self, id: i64) -> Result<u32> {
        Ok(self.db.query_row(
            "UPDATE pending SET upload_failures = min(upload_failures + 1, 3) WHERE id = ?1 RETURNING upload_failures",
            [id], |r| r.get(0),
        )?)
    }

    pub(crate) fn move_source(&self, folder: i64, uid: u32, to: &str) -> Result<Option<i64>> {
        let row = self.db.query_row(
            "SELECT m.id, m.file, p.folder_id, p.file FROM messages m JOIN pending p ON p.moved_from = m.id
             JOIN folders f ON f.id = p.folder_id WHERE m.folder_id = ?1 AND m.uid = ?2 AND f.name = ?3 AND m.file IS NOT NULL",
            params![folder, uid, to], |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get::<_, String>(3)?)),
        ).optional()?;
        let Some((source, old_file, dest, new_file)) = row else { return Ok(None) };
        let moved = !self.dir(folder)?.join(old_file).try_exists()? && self.dir(dest)?.join(new_file).try_exists()?;
        Ok(moved.then_some(source))
    }

    pub(crate) fn finish_move(&self, source: i64) -> Result<()> {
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
        let base = format!("{}.{}.local", jiff::Timestamp::now().as_second(), crate::compose::random_hex(8)?);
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
    pub(crate) fn forget_account(&self, account: &str) -> Result<()> {
        self.transaction(|_| {
            anyhow::ensure!(!matches!(account, crate::config::LOCAL_PIM | crate::calendar::SUBSCRIPTIONS),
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
    pub(crate) fn check_graph_cache(&self, acct: &crate::config::Account) -> Result<()> {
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

    pub(crate) fn graph_baseline(&self, folder: i64) -> Result<Option<(String, String, String)>> {
        Ok(self.db.query_row("SELECT remote_id, policy, next_url FROM graph_baselines WHERE folder_id=?1",
            [folder], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?)
    }

    pub(crate) fn begin_graph_baseline(&self, folder: i64, remote_id: &str, policy: &str, first: &str) -> Result<()> {
        self.transaction(|s| {
            s.finish_graph_baseline(folder)?;
            s.db.execute("INSERT INTO graph_baselines(folder_id,remote_id,policy,next_url) VALUES (?1,?2,?3,?4)",
                params![folder, remote_id, policy, first])?;
            s.db.execute("INSERT INTO graph_baseline_unseen SELECT folder_id,uid FROM messages WHERE folder_id=?1 AND uid>0", [folder])?;
            Ok(())
        })
    }

    // Save the continuation and reconciliation progress together, after the page's writes.
    pub(crate) fn checkpoint_graph_baseline(&self, folder: i64, seen: &[u32], next: Option<&str>) -> Result<()> {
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

    pub(crate) fn graph_unseen_uids(&self, folder: i64) -> Result<Vec<u32>> {
        let mut stmt = self.db.prepare("SELECT uid FROM graph_baseline_unseen WHERE folder_id=?1")?;
        Ok(stmt.query_map([folder], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn finish_graph_baseline(&self, folder: i64) -> Result<()> {
        self.db.execute("DELETE FROM graph_baselines WHERE folder_id=?1", [folder])?;
        Ok(())
    }

    pub(crate) fn matches_remote_folder(&self, account: &str, fid: i64, name: &str, rid: &str) -> Result<bool> {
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

    pub(crate) fn uid_for_existing(&self, folder: i64, rid: &str) -> Result<Option<u32>> {
        Ok(self.db.query_row(
            "SELECT uid FROM remote_ids WHERE folder_id=?1 AND rid=?2",
            params![folder, rid], |r| r.get(0),
        ).optional()?)
    }

    /// The per-folder number for a remote message id, assigned on first sight.
    pub fn uid_for(&self, folder: i64, rid: &str) -> Result<u32> {
        if let Some(uid) = self.uid_for_existing(folder, rid)? {
            return Ok(uid);
        }
        let next: u32 = self.db.query_row(
            "SELECT COALESCE(MAX(uid), 0) + 1 FROM remote_ids WHERE folder_id = ?1",
            [folder],
            |r| r.get(0),
        )?;
        self.db.execute("INSERT INTO remote_ids (folder_id, uid, rid) VALUES (?1, ?2, ?3)", params![folder, next, rid])?;
        Ok(next)
    }

    pub fn rid_for(&self, folder: i64, uid: u32) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT rid FROM remote_ids WHERE folder_id = ?1 AND uid = ?2", params![folder, uid], |r| r.get(0))
            .optional()?)
    }

    pub(crate) fn remote_email_ids(&self, account: &str) -> Result<HashSet<String>> {
        let mut stmt = self.db.prepare(
            "SELECT DISTINCT r.rid FROM remote_ids r JOIN folders f ON f.id = r.folder_id WHERE f.account = ?1",
        )?;
        Ok(stmt.query_map([account], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Every (folder id, uid) holding this remote message (JMAP mail can sit
    /// in several mailboxes at once).
    pub fn rows_for_rid(&self, account: &str, rid: &str) -> Result<Vec<(i64, u32)>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT r.folder_id, r.uid FROM remote_ids r JOIN folders f ON f.id = r.folder_id
             JOIN messages m ON m.folder_id = r.folder_id AND m.uid = r.uid
             WHERE f.account = ?1 AND r.rid = ?2",
        )?;
        let rows = stmt.query_map(params![account, rid], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn forget_remote_id(&self, account: &str, rid: &str) -> Result<()> {
        self.db.execute(
            "DELETE FROM remote_ids WHERE rid = ?2 AND folder_id IN (SELECT id FROM folders WHERE account = ?1)",
            params![account, rid],
        )?;
        Ok(())
    }

    pub fn drop_rid(&self, folder: i64, uid: u32) -> Result<()> {
        self.db.execute("DELETE FROM remote_ids WHERE folder_id = ?1 AND uid = ?2", params![folder, uid])?;
        Ok(())
    }

    /// Relocate the local file after a server move so the next listing can adopt it.
    pub fn relocate(&self, id: i64, to: i64) -> Result<()> {
        let _lock = maildir_lock();
        self.transaction(|s| s.relocate_locked(id, to))
    }

    fn relocate_locked(&self, id: i64, to: i64) -> Result<()> {
        let (from, uid, file, sha, msgid, date, flags): (i64, u32, Option<String>, Option<String>, Option<String>, i64, u8) =
            self.db.query_row(
                "SELECT folder_id, uid, file, coalesce(sha256, partial_sha256), message_id, date, flags FROM messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )?;
        if let (Some(file), Some(sha)) = (file, sha) {
            let e = Entry::from_rel(&file);
            // The destination folder assigns its own UID.
            let base = match e.base.find(",U=") {
                Some(i) => e.base[..i].to_string(),
                None => e.base.clone(),
            };
            let mut dest = Entry { base: format!("{base}.moved"), ..e.clone() };
            let to_dir = self.dir(to)?;
            while to_dir.join(dest.rel()).exists() {
                dest.base.push('x');
            }
            self.db.execute(
                "INSERT OR IGNORE INTO pending (folder_id, file, sha256, message_id, date, flags, uploaded)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
                params![to, dest.rel(), sha, msgid, date, flags],
            )?;
            filesystem::rename_new(&self.dir(from)?.join(e.rel()), &to_dir.join(dest.rel()))?;
        }
        self.db.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        self.drop_rid(from, uid)?;
        self.flush()
    }

    /// Another connection may already have reconciled the server move during the request.
    pub(crate) fn retire_archive_source(&self, id: i64, folder: i64, uid: u32, trash: Option<i64>) -> Result<()> {
        let _lock = maildir_lock();
        self.transaction(|s| {
            if s.folder_of(id)? != Some(folder) || !s.location(id)?.is_some_and(|l| l.uid == uid) {
                return Ok(());
            }
            match trash {
                Some(dest) => s.relocate_locked(id, dest),
                None => s.discard_locked(id),
            }
        })
    }

    /// Remove the local copy after permanent deletion on the server.
    pub fn discard(&self, id: i64) -> Result<()> {
        let _lock = maildir_lock();
        self.transaction(|s| s.discard_locked(id))
    }

    fn discard_locked(&self, id: i64) -> Result<()> {
        let (folder, uid, file): (i64, u32, Option<String>) = self.db.query_row(
            "SELECT folder_id, uid, file FROM messages WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if let Some(f) = file {
            let dir = self.dir(folder)?;
            match std::fs::remove_file(dir.join(f)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            maildir::flush(&dir)?;
        }
        self.db.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        self.drop_rid(folder, uid)?;
        Ok(())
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

    /// Recent messages not yet run through the filters: (id, has attachments).
    pub fn unfiltered(&self, since: i64, limit: usize) -> Result<Vec<(i64, bool)>> {
        let mut stmt = self.db.prepare(
            "SELECT m.id, EXISTS (SELECT 1 FROM attachments a WHERE a.message = m.id) FROM messages m
             WHERE m.body_state IN (1, 3) AND m.received >= ?1
               AND NOT EXISTS (SELECT 1 FROM filters x WHERE x.message = m.id AND x.spam IS NOT NULL)
             ORDER BY m.received DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Only an explicit scanner verdict for these exact message bytes grants access.
    pub fn malware_scan(&self, digest: &str) -> Result<Option<Option<String>>> {
        Ok(self.db.query_row("SELECT signature FROM malware_scans WHERE digest=?1", [digest], |r| r.get(0)).optional()?)
    }

    /// A failed or interrupted rescan must never clear a known detection or
    /// leave an old clean result authorizing a file that is being rechecked.
    pub(crate) fn begin_malware_rescan(&self, digest: &str) -> Result<()> {
        if self.db.execute("DELETE FROM malware_scans WHERE digest=?1 AND signature IS NULL", [digest])? != 0 {
            self.signal(Self::SCAN_SIGNAL);
        }
        Ok(())
    }

    /// The preview supplies the digest of the displayed bytes (possibly decrypted).
    /// Sender checks use the indexed digest of the original message.
    pub(crate) fn malware_detections(&self, id: i64, digest: Option<&str>) -> Result<Vec<crate::filters::Detection>> {
        let details: Option<String> = self.db.query_row(
            "SELECT detections FROM malware_scans WHERE digest=coalesce(?1,(SELECT sha256 FROM messages WHERE id=?2))",
            params![digest, id], |r| r.get(0)).optional()?.flatten();
        Ok(details.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default())
    }

    pub fn record_malware_scan(&self, id: i64, digest: &str, signature: Option<&str>) -> Result<()> {
        self.save_scan(id, digest, signature, None)
    }

    pub(crate) fn record_detections(&self, id: i64, digest: &str, hits: &[crate::filters::Detection]) -> Result<()> {
        let Some(first) = hits.first() else { return self.record_malware_scan(id, digest, None) };
        self.save_scan(id, digest, Some(&first.signature), Some(&serde_json::to_string(hits)?))
    }

    fn save_scan(&self, id: i64, digest: &str, signature: Option<&str>, details: Option<&str>) -> Result<()> {
        self.transaction(|_| {
            self.db.execute("INSERT OR REPLACE INTO malware_scans(digest,signature,detections) VALUES(?1,?2,?3)", params![digest,signature,details])?;
            if id > 0 {
                self.db.execute("INSERT INTO filters(message,virus) SELECT id,?2 FROM messages WHERE id=?1
                            ON CONFLICT(message) DO UPDATE SET virus=excluded.virus", params![id, signature])?;
            }
            self.db.execute("DELETE FROM checks WHERE message=?1 OR message IN (SELECT id FROM messages WHERE sha256=?2)", params![id, digest])?;
            self.scan_changed.set(true);
            Ok(())
        })
    }

    // The complete-body predicate matches messages_local_received. Keep the
    // date index for scoped pages too, avoiding a full sort per 200 messages.
    const SCAN_CANDIDATES: &str = "
        FROM messages m INDEXED BY messages_local_received
        WHERE m.body_state IN (1,3) AND m.body_state != 3
          AND (?1 IS NULL OR m.folder_id = ?1)
          AND (?2 IS NULL OR m.folder_id IN (SELECT id FROM folders WHERE account=?2))
          AND EXISTS(SELECT 1 FROM attachments a WHERE a.message=m.id)
          AND (?3 OR NOT EXISTS(SELECT 1 FROM malware_scans s WHERE s.digest=m.sha256))";

    pub(crate) fn scan_count(&self, folder: Option<i64>, account: Option<&str>, rescan: bool) -> Result<usize> {
        let sql = format!("SELECT count(*) {}", Self::SCAN_CANDIDATES);
        Ok(self.db.query_row(&sql, params![folder,account,rescan], |row| row.get::<_, i64>(0))? as usize)
    }

    /// Do not hold a SQLite reader open while waiting for the scanner.
    pub(crate) fn scan_candidates(&self, folder: Option<i64>, account: Option<&str>, rescan: bool,
                                  before: (i64, i64)) -> Result<Vec<(i64, i64)>> {
        let sql = format!("SELECT m.received,m.id {} AND (m.received,m.id) < (?4,?5)
                           ORDER BY m.received DESC,m.id DESC LIMIT 200", Self::SCAN_CANDIDATES);
        let mut q = self.db.prepare_cached(&sql)?;
        Ok(q.query_map(params![folder,account,rescan,before.0,before.1],
            |r| Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn save_filtered(&self, id: i64, spam: Option<(&str, f64)>, virus: Option<&str>) -> Result<()> {
        self.transaction(|_| {
            let explicit: Option<bool> = self.db.query_row(concat!("SELECT v.spam FROM messages m JOIN folders f ON f.id=m.folder_id
                JOIN spam_feedback v ON v.account=f.account AND v.digest=", message_digest!(), " WHERE m.id=?1"), [id], |r| r.get(0)).optional()?;
            self.db.execute(
                "INSERT INTO filters (message, spam, spamicity, virus, scanned) VALUES (?1, ?2, ?3, ?4, 1)
                 ON CONFLICT (message) DO UPDATE SET spam = ?2, spamicity = ?3, virus = coalesce(?4, filters.virus), scanned = 1",
                params![id, explicit.map(|v| if v { "S" } else { "H" }).or(spam.map(|s| s.0)), spam.filter(|_| explicit.is_none()).map(|s| s.1), virus],
            )?;
            // Cached message checks incorporate local scan verdicts.
            self.db.execute("DELETE FROM checks WHERE message = ?1", [id])?;
            Ok(())
        })
    }

    /// (spam verdict, spamicity, virus) for a message, if it was filtered.
    pub fn filtered(&self, id: i64) -> Result<Option<FilterRow>> {
        Ok(self
            .db
            .query_row("SELECT x.spam, x.spamicity, CASE WHEN s.digest IS NULL THEN x.virus ELSE s.signature END
                FROM messages m LEFT JOIN filters x ON x.message=m.id LEFT JOIN malware_scans s ON s.digest=m.sha256
                WHERE m.id=?1 AND (x.message IS NOT NULL OR s.digest IS NOT NULL)", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?)
    }

    /// Train on Junk as spam. Use read mail outside Junk and Trash as ham after two days, allowing
    /// time for reclassification.
    pub fn to_train(&self, since: i64, limit: usize) -> Result<Vec<(i64, bool, Option<bool>)>> {
        // Keep the age cutoff indexable. Explicit corrections have no cutoff,
        // so start that branch from the small feedback table and look up copies
        // by digest. Only one branch can select a given message.
        let mut stmt = self.db.prepare(
            concat!("SELECT m.id, f.special IS 'junk', x.trained, m.received
             FROM messages m JOIN folders f ON f.id=m.folder_id
             LEFT JOIN filters x ON x.message=m.id
             LEFT JOIN spam_feedback v ON v.account=f.account AND v.digest=", message_digest!(), "
             WHERE m.body_state IN (1, 3) AND m.received >= ?1
               AND (f.special = 'junk' OR (m.flags & 1 != 0 AND m.received < ?2
                    AND coalesce(f.special, '') NOT IN ('trash', 'drafts', 'sent')))
               AND x.trained IS NOT (f.special IS 'junk')
               AND v.spam IS NULL
               AND NOT EXISTS (SELECT 1 FROM spam_training t WHERE t.account=f.account AND t.digest=", message_digest!(), "
                  AND (t.claimed>unixepoch()-3600 OR t.retry_at>unixepoch()))
             UNION ALL
             SELECT m.id, v.spam, coalesce(v.trained,x.trained), m.received
             FROM spam_feedback v CROSS JOIN messages m
             JOIN folders f ON f.id=m.folder_id AND f.account=v.account
             LEFT JOIN filters x ON x.message=m.id
             WHERE m.body_state IN (1, 3)
               AND (m.sha256=v.digest OR (m.sha256 IS NULL AND m.partial_sha256=v.digest))
               AND coalesce(v.trained,x.trained) IS NOT v.spam
               AND NOT EXISTS (SELECT 1 FROM spam_training t WHERE t.account=v.account AND t.digest=v.digest
                  AND (t.claimed>unixepoch()-3600 OR t.retry_at>unixepoch()))
             ORDER BY received DESC LIMIT ?3"),
        )?;
        let two_days_ago = jiff::Timestamp::now().as_second() - 2 * 86_400;
        let rows = stmt.query_map(params![since, two_days_ago, limit as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<bool>>(1)?.unwrap_or(false), r.get::<_, Option<bool>>(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// True if the verdict was saved but the external trainer failed and must retry.
    pub fn mark_spam_verdict(&self, id: i64, spam: bool, filters: &crate::filters::Filters) -> Result<bool> {
        self.record_spam_verdict(id, spam)?;
        self.train_message(id, spam, filters)
    }

    pub fn record_spam_verdict(&self, id: i64, spam: bool) -> Result<()> {
        self.transaction(|_| {
            self.db.execute("INSERT INTO filters(message,spam,spamicity,scanned) VALUES(?1,?2,NULL,1)
                        ON CONFLICT(message) DO UPDATE SET spam=excluded.spam,spamicity=NULL,scanned=1", params![id, if spam { "S" } else { "H" }])?;
            self.db.execute(concat!("INSERT INTO spam_feedback(account,digest,spam,trained)
                        SELECT f.account,", message_digest!(), ",?2,x.trained FROM messages m
                        JOIN folders f ON f.id=m.folder_id JOIN filters x ON x.message=m.id
                        WHERE m.id=?1 AND ", message_digest!(), " IS NOT NULL
                        ON CONFLICT(account,digest) DO UPDATE SET spam=excluded.spam"), params![id, spam])?;
            self.db.execute("DELETE FROM checks WHERE message=?1", [id])?;
            Ok(())
        })
    }

    // A crashed trainer's lease expires after an hour. Bogofilter can't commit
    // with SQLite, so a crash after training can count a correction twice.
    pub(crate) fn train_message(&self, id: i64, spam: bool, filters: &crate::filters::Filters) -> Result<bool> {
        if !filters.can_train() { return Ok(false); }
        let owner = crate::compose::random_hex(16)?;
        let job = self.transaction(|s| {
            let Some(file) = s.file_path(id)? else { return Ok(None) };
            let claimed = s.db.execute(
                concat!("INSERT INTO spam_training(account,digest,owner,claimed)
                 SELECT f.account,", message_digest!(), ",?3,unixepoch()
                 FROM messages m JOIN folders f ON f.id=m.folder_id
                 LEFT JOIN filters x ON x.message=m.id
                 LEFT JOIN spam_feedback v ON v.account=f.account AND v.digest=", message_digest!(), "
                 WHERE m.id=?1 AND ", message_digest!(), " IS NOT NULL
                   AND coalesce(v.spam,f.special IS 'junk')=?2 AND coalesce(v.trained,x.trained) IS NOT ?2
                 ON CONFLICT(account,digest) DO UPDATE SET claimed=unixepoch(),owner=?3
                   WHERE (claimed IS NULL OR claimed<=unixepoch()-3600) AND retry_at<=unixepoch()"),
                params![id,spam,owner])?;
            if claimed == 0 { return Ok(None); }
            let (account,digest,before): (String,String,Option<bool>) = s.db.query_row(
                "SELECT t.account,t.digest,coalesce(v.trained,x.trained) FROM spam_training t
                 LEFT JOIN spam_feedback v USING(account,digest) LEFT JOIN filters x ON x.message=?1
                 WHERE t.owner=?2", params![id,owner], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            Ok(Some((file,account,digest,before)))
        })?;
        let Some((file,account,digest,before)) = job else { return Ok(false) };
        let result = filters.train(&file, spam, before);
        #[cfg(test)]
        if result.is_ok() { checkpoint("spam-trained"); }
        self.transaction(|s| {
            if let Err(e) = &result {
                log::warn!("Spam training postponed: {e:#}");
                s.db.execute("UPDATE spam_training SET owner=NULL,claimed=NULL,
                    retry_at=unixepoch()+min(86400,300 << min(failures,9)),failures=failures+1
                    WHERE account=?1 AND digest=?2 AND owner=?3", params![account,digest,owner])?;
            } else if s.db.execute("DELETE FROM spam_training WHERE account=?1 AND digest=?2 AND owner=?3",
                                    params![account,digest,owner])? != 0 {
                // A concurrent correction changes spam, never the target actually trained.
                s.db.execute("UPDATE spam_feedback SET trained=?3 WHERE account=?1 AND digest=?2",
                             params![account,digest,spam])?;
                s.db.execute(concat!("INSERT INTO filters(message,trained) SELECT m.id,?2 FROM messages m
                    JOIN folders f ON f.id=m.folder_id WHERE m.id=?1 AND f.account=?3 AND ", message_digest!(), "=?4
                    ON CONFLICT(message) DO UPDATE SET trained=excluded.trained"), params![id,spam,account,digest])?;
            }
            Ok(result.is_err())
        })
    }

    fn read_row(&self, r: &rusqlite::Row) -> rusqlite::Result<Row> {
        let schedule = match r.get::<_, Option<String>>(15)? {
            Some(file) => {
                let dir: String = r.get(16)?;
                let account: String = r.get(17)?;
                let hash: Option<String> = r.get(18)?;
                let header = self.draft_schedule_for_file(&self.root(&account).join(dir).join(file), hash.clone());
                let key: Option<String> = r.get(7)?;
                self.outbox_status(&account, key.as_deref(), hash.as_deref(), header)?
            }
            None => None,
        };
        use crate::compose::SentAction::{Forward, Reply};
        let id = r.get(0)?;
        let sent_actions = r.get(19)?;
        // Only mixed histories need a date comparison while paging through headers.
        let latest_sent_action = match sent_actions {
            1 => Some(Reply),
            2 => Some(Forward),
            3 => self.latest_sent_action(id)?,
            _ => None,
        };
        Ok(Row {
            id,
            folder_id: r.get(1)?,
            date: r.get(2)?,
            sender: r.get(3)?,
            subject: r.get(4)?,
            draft_schedule: schedule,
            sent_actions,
            latest_sent_action,
            flags: r.get(5)?,
            has_body: r.get(6)?,
            message_id: r.get(7)?,
            refs: r.get(8)?,
            check: r.get::<_, Option<u8>>(9)?.unwrap_or(0),
            new_sender: r.get::<_, Option<bool>>(10)?.unwrap_or(false),
            attachment: r.get(11)?,
            flag_color: r.get::<_, Option<String>>(21)?.as_deref().and_then(FlagColor::named).unwrap_or_default(),
            priority: match r.get::<_, i8>(20)? {
                1 => Priority::High,
                -1 => Priority::Low,
                _ => Priority::Normal,
            },
            keywords: r.get(12)?,
            recipients: r.get(13)?,
            size: r.get(14)?,
        })
    }

    fn draft_schedule_for_file(&self, path: &Path, hash: Option<String>) -> Option<DraftSchedule> {
        if let Some(hash) = hash.as_ref()
            && let Some(schedule) = self.draft_schedules.borrow().get(hash)
        {
            return *schedule;
        }
        let schedule = header_backfill::read_header(path).ok()?.as_deref().and_then(draft_schedule);
        if let Some(hash) = hash {
            self.draft_schedules.borrow_mut().insert(hash, schedule);
        }
        schedule
    }

    pub fn row(&self, id: i64) -> Result<Option<Row>> {
        Ok(self.db.prepare_cached(&format!("{} WHERE m.id = ?1", Self::ROW_SELECT))?
            .query_row([id], |r| self.read_row(r)).optional()?)
    }

    const ROW_SELECT: &str = concat!(row_select!(), " FROM messages m JOIN folders f ON f.id = m.folder_id");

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

    fn encode_findings(r: &crate::checks::Report) -> String {
        let findings: Vec<String> = r.findings.iter().map(|f| {
            let tag = if f.bogofilter_spam { ":bogofilter" } else { "" };
            format!("{}{tag}\t{}", f.level, f.text.replace(['\n', '\t'], " "))
        }).collect();
        findings.join("\n")
    }

    pub fn save_checks(&self, id: i64, r: &crate::checks::Report) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO checks (message, level, findings, new_sender, auth_version) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, r.level, Self::encode_findings(r), r.new_sender, crate::checks::AUTH_VERSION],
        )?;
        Ok(())
    }

    pub(crate) fn refresh_legacy_checks(&self, id: i64, r: &crate::checks::Report) -> Result<()> {
        // Don't resurrect a cache entry invalidated by a concurrent scan or spam correction.
        self.db.execute(
            "UPDATE checks SET level=?2, findings=?3, new_sender=?4, auth_version=?5 WHERE message=?1 AND auth_version<?5",
            params![id, r.level, Self::encode_findings(r), r.new_sender, crate::checks::AUTH_VERSION],
        )?;
        Ok(())
    }

    /// The stored check results of a message, if it was checked.
    pub fn load_checks(&self, id: i64) -> Result<Option<crate::checks::Report>> {
        Ok(self.versioned_checks(id)?.map(|(report, _)| report))
    }

    pub(crate) fn versioned_checks(&self, id: i64) -> Result<Option<(crate::checks::Report, i64)>> {
        let row: Option<(u8, String, bool, i64)> = self
            .db
            .query_row("SELECT level, findings, new_sender, auth_version FROM checks WHERE message = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        Ok(row.map(|(level, text, new_sender, version)| (crate::checks::Report {
            level,
            new_sender,
            findings: text
                .lines()
                .filter_map(|l| l.split_once('\t'))
                .map(|(tag, text)| crate::checks::Finding::from_cache(tag, text))
                .collect(),
        }, version)))
    }

    /// Messages with a local copy but no checks yet: (id, sender, date), newest first.
    pub fn unchecked(&self, limit: usize) -> Result<Vec<(i64, String, i64)>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT q.message, m.sender_addr, q.date FROM pending_checks q
             CROSS JOIN messages m ON m.id = q.message
             ORDER BY q.date DESC, q.message DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn dav_etags(&self, kind: thurn_dav::Kind, id: i64) -> Result<HashMap<String, String>> {
        let sql = match kind {
            thurn_dav::Kind::Contacts => "SELECT url, etag FROM cards WHERE book = ?1",
            thurn_dav::Kind::Calendars => "SELECT url, etag FROM events WHERE calendar = ?1",
        };
        Ok(self.db.prepare(sql)?.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    fn dav_tables(kind: thurn_dav::Kind) -> (&'static str, &'static str, &'static str) {
        match kind {
            thurn_dav::Kind::Contacts => ("books", "cards", "book"),
            thurn_dav::Kind::Calendars => ("calendars", "events", "calendar"),
        }
    }

    pub(crate) fn dav_state(&self, kind: thurn_dav::Kind, id: i64) -> Result<DavState> {
        let (table, _, _) = Self::dav_tables(kind);
        let sql = format!("SELECT ctag, token, listing_gen, listing, cont FROM {table} WHERE id = ?1");
        Ok(self.db.query_row(&sql, [id], |r| Ok(DavState {
            ctag: r.get(0)?, token: r.get(1)?, listing_gen: r.get(2)?, listing: r.get(3)?, cont: r.get(4)?,
        }))?)
    }

    pub(crate) fn set_dav_progress(&self, kind: thurn_dav::Kind, id: i64, state: &DavState) -> Result<()> {
        let (table, _, _) = Self::dav_tables(kind);
        self.db.execute(&format!("UPDATE {table} SET ctag=?2, token=?3, listing_gen=?4, listing=?5, cont=?6 WHERE id=?1"),
            params![id, state.ctag, state.token, state.listing_gen, state.listing, state.cont])?;
        Ok(())
    }

    pub(crate) fn mark_listing(&self, kind: thurn_dav::Kind, id: i64, generation: i64,
        listed: &[(String, String)], prune: bool) -> Result<usize> {
        let (_, table, parent) = Self::dav_tables(kind);
        let mut stmt = self.db.prepare(&format!("UPDATE {table} SET seen=?1 WHERE {parent}=?2 AND url=?3 AND seen<?1"))?;
        for (url, _) in listed { stmt.execute(params![generation, id, url])?; }
        if !prune { return Ok(0); }
        let n = self.db.execute(&format!("DELETE FROM {table} WHERE {parent}=?1 AND seen<?2"), params![id, generation])?;
        if n > 0 && kind == thurn_dav::Kind::Calendars { self.events_changed(); }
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
        let mut stmt = self.db.prepare("SELECT id, account, url, name, color, ctag, token, readonly, components, delegated FROM calendars ORDER BY account, name")?;
        let rows = stmt.query_map([], |r| Ok(CalendarRow { id: r.get(0)?, account: r.get(1)?, url: r.get(2)?,
            name: r.get(3)?, color: r.get(4)?, ctag: r.get(5)?, token: r.get(6)?, readonly: r.get(7)?, components: r.get(8)?, delegated: r.get(9)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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
    pub fn drop_calendars(&self, account: &str, keep: &[i64]) -> Result<()> {
        let keep: Vec<String> = keep.iter().map(i64::to_string).collect();
        if self.db.execute(&format!("DELETE FROM calendars WHERE account = ?1 AND id NOT IN ({})", keep.join(",")), [account])? > 0 {
            self.events_changed();
        }
        Ok(())
    }

    /// Cached events and tasks, optionally filtered by calendar.
    pub fn events(&self, calendar: Option<i64>) -> Result<Vec<ObjectRow>> {
        let mut events = Vec::new();
        self.visit_events(calendar, |row| { events.push(row); Ok(()) })?;
        Ok(events)
    }

    pub(crate) fn visit_events(&self, calendar: Option<i64>, mut visit: impl FnMut(ObjectRow) -> Result<()>) -> Result<()> {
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

    pub(crate) fn put_versioned_event(&self, calendar: i64, url: &str, etag: &str, data: &str, versions: Option<&str>) -> Result<()> {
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

    /// Stream the cached originals and projections for one JMAP account.
    pub(crate) fn visit_jmap_events(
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

    pub(crate) fn update_jmap_projections(&self, projections: &[(i64, String, String)]) -> Result<usize> {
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

    pub(crate) fn put_jmap_event(&self, calendar: i64, url: &str, etag: &str, data: &str, raw: &str) -> Result<usize> {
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

    pub(crate) fn dismiss_invitation(&self, file: &str) -> Result<()> {
        self.db.execute("INSERT INTO applied (file, outcome) VALUES (?1, 'dismissed')
                         ON CONFLICT(file) DO UPDATE SET outcome='dismissed', reason=''", [file])?;
        Ok(())
    }

    pub(crate) fn finish_invitation(&self, file: &str, outcome: &str, reason: &str) -> Result<()> {
        self.db.execute("INSERT INTO applied (file, outcome, reason) VALUES (?1, ?2, ?3)
                         ON CONFLICT(file) DO UPDATE SET outcome=excluded.outcome, reason=excluded.reason
                         WHERE applied.outcome='retry'", params![file, outcome, reason])?;
        Ok(())
    }

    pub(crate) fn invitation_failure(&self, file: &str, reason: &str) -> Result<()> {
        self.db.execute("INSERT INTO applied (file, outcome, tries, reason) VALUES (?1, 'retry', 1, ?2)
                         ON CONFLICT(file) DO UPDATE SET tries=tries+1, reason=excluded.reason,
                             outcome=CASE WHEN tries+1 >= 5 THEN 'failed' ELSE 'retry' END
                         WHERE applied.outcome='retry'", params![file, reason])?;
        let tries: i64 = self.db.query_row("SELECT tries FROM applied WHERE file=?1", [file], |r| r.get(0))?;
        if tries == 5 { log::warn!("Invitation {file} needs manual review after five failed attempts: {reason}"); }
        else { log::info!("Invitation {file}, attempt {tries}: {reason}"); }
        Ok(())
    }

    pub fn add_calendar_log(&self, r: &crate::calendar_activity::Record) -> Result<()> {
        self.db.execute(
            "INSERT INTO calendar_log (at, direction, outcome, method, account, uid, instance, summary, people, detail, message_id, file)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![r.at, r.direction, r.outcome, r.method, r.account, r.uid, r.instance, r.summary, r.people, r.detail, r.message_id, r.file],
        )?;
        Ok(())
    }

    /// The calendar log, newest first.
    pub fn calendar_log(&self, limit: usize) -> Result<Vec<crate::calendar_activity::Record>> {
        let mut stmt = self.db.prepare(
            "SELECT at, direction, outcome, method, account, uid, instance, summary, people, detail, message_id, file
             FROM calendar_log ORDER BY at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(crate::calendar_activity::Record {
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

    /// Recipients of everything in Sent folders: (To + Cc as written, date).
    pub fn sent_recipients(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.db.prepare(
            "SELECT m.recipients, m.date FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE f.special = 'sent' AND m.recipients != ''",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list(&self, folders: &[i64]) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        let mut stmt = self.db.prepare_cached(
            concat!(row_select!("c.level, c.new_sender"), "
             FROM messages m JOIN folders f ON f.id = m.folder_id LEFT JOIN checks c ON c.message = m.id WHERE m.folder_id = ?1 ORDER BY m.date DESC"),
        )?;
        for f in folders {
            out.extend(stmt.query_map([f], |r| self.read_row(r))?.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        if folders.len() > 1 {
            out.sort_by(|a, b| b.date.cmp(&a.date));
        }
        Ok(out)
    }

    /// Search with the query language in `search` (words, phrases, from:,
    /// is:unread, has:attachment, in:, after: …). Newest first.
    pub fn search(&self, query: &str, folders: Option<&[i64]>, limit: usize) -> Result<Vec<Row>> {
        self.search_in(query, folders, None, limit)
    }

    /// Like `search`, restricted to these message ids (server search results)
    /// and ignoring the words (the server already matched them).
    pub fn search_in(&self, query: &str, folders: Option<&[i64]>, ids: Option<&[i64]>, limit: usize) -> Result<Vec<Row>> {
        let mut q = crate::search::parse(query)?;
        if ids.is_some() {
            q.words.clear();
        }
        if q.is_empty() && ids.is_none() {
            return Ok(vec![]);
        }
        if let Some(folders) = folders {
            if folders.is_empty() { return Ok(vec![]); }
            q.conditions.push(("m.folder_id IN (SELECT value FROM json_each(?))".into(), vec![serde_json::to_string(folders)?]));
        }
        let (sql, mut params) = q.sql(
            row_select!(),
            ids.map(<[i64]>::len),
            self.has_body_index(&q)?,
        );
        params.extend(ids.into_iter().flatten().map(i64::to_string));
        let mut stmt = self.db.prepare(&sql)?;
        let mut out = Vec::new();
        for r in stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| self.read_row(r))? {
            out.push(r?);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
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

fn check_schema(db: &Connection, allow_empty: bool) -> Result<i64> {
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version == 0 && allow_empty {
        let populated: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| r.get(0))?;
        anyhow::ensure!(!populated, "Cannot initialize a nonempty database without a Thurn schema version");
    } else {
        anyhow::ensure!(version <= SCHEMA_VERSION, "This index requires a newer version of thurn");
        anyhow::ensure!(version == SCHEMA_VERSION,
            "Unsupported Thurn database version {version}. The minimum supported version is {SCHEMA_VERSION}.");
    }
    Ok(version)
}

/// A concurrent process may have initialized the database since the first
/// check. Publish a new version only after all tables and indexes are ready.
fn schema_current(db: &Connection) -> Result<bool> {
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='meta')", [], |r| r.get::<_, bool>(0))? {
        return Ok(false);
    }
    // Also invalidate after DDL by an older binary or an external repair.
    Ok(db.query_row("SELECT value FROM meta WHERE key='schema_revision'", [], |r| r.get::<_, String>(0)).optional()?
        == Some(format!("{SCHEMA_REVISION}:{}", db.pragma_query_value(None, "schema_version", |r| r.get::<_, i64>(0))?)))
}

fn initialize_schema(db: &mut Connection) -> Result<()> {
    register_functions(db)?;
    let read = db.transaction()?;
    if schema_current(&read)? {
        verify::ensure_published(&read)?;
        return Ok(read.commit()?);
    }
    read.commit()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version = check_schema(&tx, true)?;
    if schema_current(&tx)? {
        verify::ensure_published(&tx)?;
        return Ok(tx.commit()?);
    }
    tx.execute_batch(SCHEMA)?;
    verify::ensure_published(&tx)?;
    update_schema(&tx)?;
    tx.execute_batch(outbox::SCHEMA)?;
    let cookie: i64 = tx.pragma_query_value(None, "schema_version", |r| r.get(0))?;
    tx.execute("INSERT OR REPLACE INTO meta(key,value) VALUES('schema_revision',?1)", [format!("{SCHEMA_REVISION}:{cookie}")])?;
    if version == 0 {
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

/// Apply additions and data fixes for earlier builds of schema 7.
fn update_schema(db: &Connection) -> Result<()> {
    let has = |table: &str, column: &str| -> Result<bool> {
        Ok(db.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_xinfo(?1) WHERE name = ?2)",
            params![table, column],
            |r| r.get(0),
        )?)
    };
    if !has("malware_scans", "detections")? {
        db.execute_batch("ALTER TABLE malware_scans ADD COLUMN detections TEXT")?;
    }
    for column in ["root_identity", "parent_identity"] {
        if !has("pending_conversions", column)? {
            db.execute_batch(&format!("ALTER TABLE pending_conversions ADD COLUMN {column} BLOB"))?;
        }
    }
    if !has("messages", "priority")? {
        db.execute_batch("ALTER TABLE messages ADD COLUMN priority INTEGER NOT NULL DEFAULT 0;
            INSERT OR REPLACE INTO meta(key,value) SELECT 'priority_cursor',coalesce(max(id),0) FROM messages;
            DROP TRIGGER IF EXISTS changes_update;")?;
    }
    // Keep tied dates in row-id order in either scan direction.
    if db.query_row("SELECT count(*) FROM pragma_index_info('messages_by_date')", [], |r| r.get::<_, i64>(0))? == 2 {
        db.execute_batch("DROP INDEX messages_by_date;
                          CREATE INDEX messages_by_date ON messages(folder_id,date DESC,id DESC)")?;
    }
    // Seed only missing folders on upgrade. Every subsequent change, including
    // a UID reset or cross-folder move, commits or rolls back with its counts.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS folder_counts (
             folder INTEGER PRIMARY KEY REFERENCES folders(id) ON DELETE CASCADE,
             total INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0
         );
         INSERT INTO folder_counts(folder,total,unread)
            SELECT f.id,
                (SELECT count(*) FROM messages WHERE folder_id=f.id),
                (SELECT count(*) FROM messages WHERE folder_id=f.id AND flags & 1=0)
            FROM folders f WHERE NOT EXISTS(SELECT 1 FROM folder_counts WHERE folder=f.id);
         CREATE TRIGGER IF NOT EXISTS count_folder AFTER INSERT ON folders BEGIN
             INSERT INTO folder_counts(folder) VALUES(new.id);
         END;
         CREATE TRIGGER IF NOT EXISTS count_message AFTER INSERT ON messages BEGIN
             UPDATE folder_counts SET total=total+1, unread=unread+((new.flags & 1)=0) WHERE folder=new.folder_id;
         END;
         CREATE TRIGGER IF NOT EXISTS uncount_message AFTER DELETE ON messages BEGIN
             UPDATE folder_counts SET total=total-1, unread=unread-((old.flags & 1)=0) WHERE folder=old.folder_id;
         END;
         CREATE TRIGGER IF NOT EXISTS count_move AFTER UPDATE OF folder_id ON messages
         WHEN old.folder_id!=new.folder_id BEGIN
             UPDATE folder_counts SET total=total-1, unread=unread-((old.flags & 1)=0) WHERE folder=old.folder_id;
             UPDATE folder_counts SET total=total+1, unread=unread+((new.flags & 1)=0) WHERE folder=new.folder_id;
         END;
         CREATE TRIGGER IF NOT EXISTS count_seen AFTER UPDATE OF flags ON messages
         WHEN old.folder_id=new.folder_id AND (old.flags & 1)!=(new.flags & 1) BEGIN
             UPDATE folder_counts SET unread=unread+(old.flags & 1)-(new.flags & 1) WHERE folder=new.folder_id;
         END;",
    )?;
    db.execute_batch(browse::THREAD_SCHEMA)?;
    if !has("folders", "imap_mailbox_id")? {
        db.execute_batch("ALTER TABLE folders ADD COLUMN imap_mailbox_id TEXT")?;
    }
    if !has("messages", "imap_email_id")? {
        db.execute_batch("ALTER TABLE messages ADD COLUMN imap_email_id TEXT;
                          ALTER TABLE messages ADD COLUMN imap_thread_id TEXT")?;
    }
    db.execute_batch("CREATE INDEX IF NOT EXISTS messages_missing_imap_id ON messages(folder_id, uid) WHERE imap_email_id IS NULL;
                      CREATE INDEX IF NOT EXISTS messages_by_imap_email ON messages(imap_email_id, folder_id) WHERE imap_email_id IS NOT NULL")?;
    if !has("messages", "partial_sha256")? {
        db.execute_batch("ALTER TABLE messages ADD COLUMN partial_sha256 TEXT")?;
    }
    if !has("pending", "moved_from")? {
        // A message row identifies both the source folder and its UID epoch.
        db.execute_batch(
            "ALTER TABLE pending ADD COLUMN moved_from INTEGER REFERENCES messages(id) ON DELETE SET NULL;
             CREATE UNIQUE INDEX pending_move_source ON pending(moved_from) WHERE moved_from IS NOT NULL;
             UPDATE pending SET uploaded = 4 WHERE uploaded = 1;
             UPDATE folders SET scan_mtime = 0",
        )?;
    }
    if !has("pending", "upload_failures")? {
        db.execute_batch("ALTER TABLE pending ADD COLUMN upload_failures INTEGER NOT NULL DEFAULT 0")?;
    }
    if !has("messages", "sender_domain")? {
        // Derived address fields need no backfill.
        db.execute_batch(
            "ALTER TABLE messages ADD COLUMN sender_domain TEXT
               GENERATED ALWAYS AS (lower(substr(sender_addr, instr(sender_addr, '@') + 1))) VIRTUAL",
        )?;
    }
    db.execute_batch("CREATE INDEX IF NOT EXISTS messages_by_domain ON messages (sender_domain, date)")?;
    // Index only unread rows to keep folder counts inexpensive.
    db.execute_batch("CREATE INDEX IF NOT EXISTS messages_unread ON messages (folder_id) WHERE flags & 1 = 0")?;
    // Record completed data migrations by name.
    db.execute_batch("CREATE TABLE IF NOT EXISTS migrations (name TEXT PRIMARY KEY)")?;
    let once = |name: &str, sql: &str| -> Result<()> {
        if db.execute("INSERT OR IGNORE INTO migrations (name) VALUES (?1)", [name])? == 1 {
            db.execute_batch(sql)?;
        }
        Ok(())
    };
    once(
        "collection-scoped-dav-cache",
        "DROP TABLE IF EXISTS events;
         DROP TABLE IF EXISTS cards;
         CREATE TABLE events (
             id INTEGER PRIMARY KEY,
             calendar INTEGER NOT NULL REFERENCES calendars(id) ON DELETE CASCADE,
             url TEXT NOT NULL, etag TEXT NOT NULL, data TEXT NOT NULL,
             UNIQUE (calendar, url)
         );
         CREATE TABLE cards (
             id INTEGER PRIMARY KEY,
             book INTEGER NOT NULL REFERENCES books(id) ON DELETE CASCADE,
             url TEXT NOT NULL, etag TEXT NOT NULL, data TEXT NOT NULL,
             UNIQUE (book, url)
         );
         UPDATE books SET ctag = '', token = '';
         UPDATE calendars SET ctag = '', token = '';",
    )?;
    for table in ["books", "calendars"] {
        if !has(table, "listing_gen")? {
            db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN listing_gen INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE {table} ADD COLUMN listing INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE {table} ADD COLUMN cont TEXT NOT NULL DEFAULT '';"))?;
        }
    }
    for table in ["cards", "events"] {
        if !has(table, "seen")? {
            db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN seen INTEGER NOT NULL DEFAULT 0"))?;
        }
    }
    if !has("events", "graph_versions")? {
        db.execute_batch("ALTER TABLE events ADD COLUMN graph_versions TEXT")?;
    }
    if !has("events", "jmap_json")? {
        db.execute_batch("ALTER TABLE events ADD COLUMN jmap_json TEXT")?;
    }
    db.execute_batch(event_index::SCHEMA)?;
    once("event-components-v1", "INSERT OR IGNORE INTO pending_event_index SELECT id FROM events")?;
    event_index::flush(db)?;
    // Rebuild per-address responses on sync because several identities can receive the same
    // invitation.
    db.execute_batch("DROP TABLE IF EXISTS answered")?;
    // Older indexes treated signatures and encrypted bodies as attachments.
    once(
        "no-protection-attachments",
        "DELETE FROM attachments WHERE lower(type) IN ('application/pgp-signature', 'application/pgp-encrypted',
           'application/pkcs7-signature', 'application/x-pkcs7-signature', 'application/pkcs7-mime', 'application/x-pkcs7-mime')
           OR lower(name) IN ('signature.asc', 'encrypted.asc', 'msg.asc', 'smime.p7s', 'smime.p7m')",
    )?;
    if !has("calendars", "readonly")? {
        db.execute_batch("ALTER TABLE calendars ADD COLUMN readonly INTEGER NOT NULL DEFAULT 0")?;
    }
    if !has("calendars", "delegated")? {
        // Existing rows acquire verified ownership on their next calendar sync.
        db.execute_batch("ALTER TABLE calendars ADD COLUMN delegated INTEGER NOT NULL DEFAULT 1")?;
    }
    if !has("applied", "tries")? {
        db.execute_batch("ALTER TABLE applied ADD COLUMN tries INTEGER NOT NULL DEFAULT 0;
                          ALTER TABLE applied ADD COLUMN outcome TEXT NOT NULL DEFAULT 'handled';
                          ALTER TABLE applied ADD COLUMN reason TEXT NOT NULL DEFAULT ''")?;
    }
    if !has("calendars", "components")? {
        db.execute_batch("ALTER TABLE calendars ADD COLUMN components TEXT NOT NULL DEFAULT ''")?;
    }
    if !has("checks", "auth_version")? {
        db.execute_batch("ALTER TABLE checks ADD COLUMN auth_version INTEGER NOT NULL DEFAULT 0")?;
    }
    if !has("checks", "new_sender")? {
        db.execute_batch(
            "ALTER TABLE checks ADD COLUMN new_sender INTEGER NOT NULL DEFAULT 0;
             DELETE FROM checks;",  // Recompute existing verdicts in the background.
        )?;
    }
    if !has("messages", "keywords")? {
        db.execute_batch(
            "ALTER TABLE messages ADD COLUMN keywords TEXT NOT NULL DEFAULT '';
             ALTER TABLE messages ADD COLUMN synced_keywords TEXT NOT NULL DEFAULT '';
             DROP TRIGGER IF EXISTS changes_update;",  // Recreate the trigger below to track keyword changes.
        )?;
        // Force one full flag refresh to discover existing server keywords that CHANGEDSINCE would
        // omit.
        db.execute_batch("UPDATE folders SET highestmodseq = 0")?;
    }
    // Notify open lists only of real changes. Sync can write the same flags repeatedly.
    // Existing cursors predate classification. Treat their entries as structural
    // changes. Unclassified writers (sent actions and draft schedules) only repaint.
    db.execute_batch("CREATE TABLE IF NOT EXISTS changes (
        seq INTEGER PRIMARY KEY AUTOINCREMENT, message INTEGER NOT NULL, kind TEXT NOT NULL DEFAULT 'row',
        old_folder INTEGER, old_date INTEGER
    )")?;
    if !has("changes", "kind")? {
        db.execute_batch(
            "ALTER TABLE changes ADD COLUMN kind TEXT NOT NULL DEFAULT 'row';
             UPDATE changes SET kind='layout';
             DROP TRIGGER IF EXISTS changes_insert;
             DROP TRIGGER IF EXISTS changes_update;
             DROP TRIGGER IF EXISTS changes_delete;
             DROP TRIGGER IF EXISTS changes_list_fields;
             DROP TRIGGER IF EXISTS changes_attachment;
             DROP TRIGGER IF EXISTS changes_attachment_delete;",
        )?;
    }
    // A live date view can reconstruct positions until its next refresh
    // without holding a read transaction open while the user scrolls.
    if !has("changes", "old_folder")? {
        db.execute_batch(
            "ALTER TABLE changes ADD COLUMN old_folder INTEGER;
             ALTER TABLE changes ADD COLUMN old_date INTEGER;
             DROP TRIGGER IF EXISTS changes_insert;
             DROP TRIGGER IF EXISTS changes_update;
             DROP TRIGGER IF EXISTS changes_delete;",
        )?;
    }
    // Only deletes and address corrections need the previous sender key.
    // Forget these keys with the bounded change log or the removed folder.
    if !has("changes", "old_sender")? {
        db.execute_batch(
            "ALTER TABLE changes ADD COLUMN old_sender TEXT;
             DROP TRIGGER IF EXISTS changes_update;
             DROP TRIGGER IF EXISTS changes_delete;"
        )?;
    }
    db.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS changes_insert AFTER INSERT ON messages
           BEGIN INSERT INTO changes (message,kind) VALUES (new.id,'position'); END;
         CREATE TRIGGER IF NOT EXISTS changes_update AFTER UPDATE ON messages
           WHEN old.flags IS NOT new.flags OR old.folder_id IS NOT new.folder_id OR old.date IS NOT new.date
             OR old.sender IS NOT new.sender OR old.sender_addr IS NOT new.sender_addr OR old.subject IS NOT new.subject OR old.body_state IS NOT new.body_state
             OR old.refs IS NOT new.refs OR old.message_id IS NOT new.message_id OR old.keywords IS NOT new.keywords OR old.priority IS NOT new.priority
           BEGIN INSERT INTO changes (message,old_sender,old_folder,old_date,kind) VALUES (new.id,
             CASE WHEN old.sender_addr IS NOT new.sender_addr THEN lower(old.sender_addr) END,
             CASE WHEN old.folder_id IS NOT new.folder_id OR old.date IS NOT new.date THEN old.folder_id END,
             CASE WHEN old.folder_id IS NOT new.folder_id OR old.date IS NOT new.date THEN old.date END,
             CASE WHEN old.folder_id IS NOT new.folder_id OR old.date IS NOT new.date THEN 'position'
                  WHEN old.refs IS NOT new.refs OR old.message_id IS NOT new.message_id THEN 'thread'
                  WHEN old.sender IS NOT new.sender OR old.sender_addr IS NOT new.sender_addr OR old.subject IS NOT new.subject
                  THEN 'layout'
                  WHEN old.priority IS NOT new.priority THEN 'priority'
                  WHEN (old.flags & 5) != (new.flags & 5) OR old.keywords IS NOT new.keywords THEN 'flags'
                  ELSE 'row' END); END;
         CREATE TRIGGER IF NOT EXISTS changes_delete AFTER DELETE ON messages
           BEGIN INSERT INTO changes (message,kind,old_folder,old_date,old_sender)
               VALUES (old.id,'position',old.folder_id,old.date,lower(old.sender_addr)); END;
         CREATE TRIGGER IF NOT EXISTS clear_history_keys AFTER DELETE ON folders BEGIN
             UPDATE changes SET old_sender=NULL WHERE old_sender IS NOT NULL;
             INSERT INTO changes(message,kind) VALUES(0,'history');
         END;
         CREATE TRIGGER IF NOT EXISTS changes_check AFTER INSERT ON checks
           BEGIN INSERT INTO changes (message) VALUES (new.message); END;
         CREATE TRIGGER IF NOT EXISTS changes_check_update AFTER UPDATE ON checks
           WHEN old.level IS NOT new.level OR old.new_sender IS NOT new.new_sender
           BEGIN INSERT INTO changes (message) VALUES (new.message); END;
         CREATE TRIGGER IF NOT EXISTS changes_attachment AFTER INSERT ON attachments
           BEGIN INSERT INTO changes (message,kind) VALUES (new.message,'attachment'); END;",
    )?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS folder_revisions (folder INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
         CREATE TRIGGER IF NOT EXISTS folder_revision_change AFTER INSERT ON changes BEGIN
             INSERT INTO folder_revisions SELECT folder_id,1 FROM messages WHERE id=new.message
             ON CONFLICT(folder) DO UPDATE SET revision=revision+1;
         END;
         CREATE TRIGGER IF NOT EXISTS changes_list_fields AFTER UPDATE OF size,recipients,sha256,file ON messages
           WHEN old.size IS NOT new.size OR old.recipients IS NOT new.recipients OR old.sha256 IS NOT new.sha256 OR old.file IS NOT new.file
           BEGIN INSERT INTO changes(message,kind) VALUES(new.id,
             CASE WHEN old.size IS NOT new.size OR old.recipients IS NOT new.recipients THEN 'layout' ELSE 'row' END); END;
         CREATE TRIGGER IF NOT EXISTS changes_attachment_delete AFTER DELETE ON attachments
           BEGIN INSERT INTO changes(message,kind) VALUES(old.message,'attachment'); END;
         CREATE TRIGGER IF NOT EXISTS changes_check_delete AFTER DELETE ON checks
           BEGIN INSERT INTO changes(message) VALUES(old.message); END;
         CREATE TRIGGER IF NOT EXISTS folder_revision_labels AFTER UPDATE OF account,name,special,dir ON folders
           WHEN old.account IS NOT new.account OR old.name IS NOT new.name OR old.special IS NOT new.special OR old.dir IS NOT new.dir
           BEGIN INSERT INTO folder_revisions VALUES(new.id,1) ON CONFLICT(folder) DO UPDATE SET revision=revision+1; END;
         CREATE TRIGGER IF NOT EXISTS folder_revision_delete AFTER DELETE ON messages BEGIN
             INSERT INTO folder_revisions VALUES(old.folder_id,1) ON CONFLICT(folder) DO UPDATE SET revision=revision+1;
         END;
         CREATE TRIGGER IF NOT EXISTS folder_revision_removed AFTER DELETE ON folders BEGIN
             DELETE FROM folder_revisions WHERE folder=old.id;
         END;
         CREATE TRIGGER IF NOT EXISTS folder_revision_move AFTER UPDATE OF folder_id ON messages WHEN old.folder_id!=new.folder_id BEGIN
             INSERT INTO folder_revisions VALUES(old.folder_id,1) ON CONFLICT(folder) DO UPDATE SET revision=revision+1;
         END;",
    )?;
    db.execute_batch(include_str!("store/sync_work.sql"))?;
    // Old builds could miss a local delivery or rename within one filesystem tick.
    once("rescan-local-archives", "UPDATE folders SET scan_mtime=0 WHERE is_local_dir(dir)")?;
    once(
        "seed-pending-checks",
        "INSERT INTO pending_checks SELECT m.id, m.date FROM messages m
         WHERE m.body_state IN (1, 3) AND NOT EXISTS (SELECT 1 FROM checks c WHERE c.message = m.id)
         ON CONFLICT(message) DO NOTHING",
    )?;
    db.execute_batch(marks::SCHEMA)?;
    db.execute_batch(sent_actions::SCHEMA)?;
    if !has("sent_actions", "recorded")? {
        sent_actions::upgrade_legacy_index(db)?;
    }
    Ok(())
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

/// Prefer the sender’s Date to preserve chronology for imported mail. Use receipt time when Date
/// is missing or more than a day ahead, so future-dated spam cannot stay at the top.
pub fn list_date(sent: Option<i64>, received: Option<i64>) -> i64 {
    match (sent, received) {
        (Some(s), Some(r)) if s > r + 86_400 => r,
        (Some(s), _) if s > 0 => s,
        (_, Some(r)) => r,
        _ => 0,
    }
}

pub fn parse_header(uid: u32, raw: &[u8], internal_date: Option<i64>, size: u32, flags: u8) -> Header {
    let msg = MessageParser::default().parse_headers(raw);
    use thurn_render::address_list as addr_list;
    let refs = msg
        .as_ref()
        .map(|m| {
            let mut v: Vec<String> = m.references().as_text_list().map(|l| l.iter().map(|s| s.to_string()).collect()).unwrap_or_default();
            if let Some(irt) = m.in_reply_to().as_text_list().and_then(|l| l.last().map(|s| s.to_string()))
                && !v.contains(&irt) {
                    v.push(irt);
                }
            v.join(" ")
        })
        .unwrap_or_default();
    let sender_addr = msg
        .as_ref()
        .and_then(|m| m.from()?.first()?.address().map(str::to_string))
        .unwrap_or_default();
    let (sender, recipients, subject, message_id, hdr_date) = match &msg {
        Some(m) => {
            let sender = m
                .from()
                .and_then(|a| a.first())
                .map(|x| x.name().or(x.address()).unwrap_or("").to_string())
                .unwrap_or_default();
            let mut rcpt = addr_list(m.to());
            let cc = addr_list(m.cc());
            if !cc.is_empty() {
                if !rcpt.is_empty() {
                    rcpt.push_str(", ");
                }
                rcpt.push_str(&cc);
            }
            (
                sender,
                rcpt,
                m.subject().unwrap_or("").to_string(),
                m.message_id().map(str::to_string),
                m.date().map(|d| d.to_timestamp()),
            )
        }
        None => Default::default(),
    };
    Header {
        uid,
        date: list_date(hdr_date, internal_date),
        received: internal_date.or(hdr_date).unwrap_or(0),
        sender,
        sender_addr,
        attachments: vec![],
        priority: msg.as_ref().map(Priority::from_message).unwrap_or_default(),
        recipients,
        subject,
        message_id,
        refs,
        in_reply_to: msg.as_ref().and_then(sent_actions::direct_parent),
        size,
        flags,
        keywords: String::new(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn list_date_prefers_header_but_not_forged_future() {
        let day = 86_400;
        assert_eq!(list_date(Some(1000), Some(5 * day)), 1000);  // Preserve sender dates when importing old mail.
        assert_eq!(list_date(None, Some(5 * day)), 5 * day);
        assert_eq!(list_date(Some(9 * day), Some(5 * day)), 5 * day);
        assert_eq!(list_date(Some(5 * day + 3600), Some(5 * day)), 5 * day + 3600);  // Allow modest clock skew between sender and server.
        assert_eq!(list_date(None, None), 0);
    }

    use super::*;

    fn temp_store(tag: &str) -> (Store, PathBuf) {
        let dir = std::env::temp_dir().join(format!("thurn-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        (Store::open(&paths).unwrap(), dir)
    }

    #[test]
    fn bounded_selection_and_folder_read() -> Result<()> {
        let (store, dir) = temp_store("bulk-read");
        let a = store.upsert_folder("test", "a", None, None, true)?;
        let b = store.upsert_folder("test", "b", None, None, true)?;
        store.insert_headers(a, &(1..=301).map(|uid| parse_header(uid, b"Subject: bulk\n\n", None, 1, 0)).collect::<Vec<_>>())?;
        store.insert_headers(b, &[parse_header(1, b"Subject: other\n\n", None, 1, 0)])?;
        let ids: Vec<_> = store.search("is:unread", Some(&[a]), 500)?.into_iter().map(|r| r.id).collect();
        assert_eq!(ids.len(), 301);
        let order = [ids[300],ids[0],ids[150]];
        store.set_keyword(order[1], "work", true)?;
        let meta = store.selection_meta(&order,Some("work"))?;
        assert!(!meta[0].tagged && meta[1].tagged && !meta[2].tagged);
        assert_eq!(store.selected_rows(&order)?.iter().map(|r| r.id).collect::<Vec<_>>(), order);
        assert!(store.selected_rows(&ids).is_err());
        assert!(store.selection_meta(&[-1],None).is_err());
        assert_eq!(store.mark_folder_read(a)?,301);
        assert_eq!(store.mark_folder_read(a)?,0);
        assert_eq!(store.search("is:unread", Some(&[a, b]), 500)?.iter().map(|r| r.folder_id).collect::<Vec<_>>(), [b]);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn counts_follow_moves_flags_rollback_and_upgrade() -> Result<()> {
        let (mut store, dir) = temp_store("counts");
        let a = store.upsert_folder("test", "a", None, None, true)?;
        let b = store.upsert_folder("test", "b", None, None, true)?;
        store.insert_headers(a, &[parse_header(1, b"Subject: A\n\n", None, 1, 0),
                                  parse_header(2, b"Subject: B\n\n", None, 1, SEEN)])?;
        let counts = |s: &Store| -> Result<Vec<_>> {
            Ok(s.folders()?.iter().map(|f| (f.total,f.unread)).collect())
        };
        assert_eq!(counts(&store)?, [(2,1),(0,0)]);
        store.db.execute_batch("DELETE FROM folder_counts; DELETE FROM meta WHERE key='schema_revision'")?;
        initialize_schema(&mut store.db)?;
        assert_eq!(counts(&store)?, [(2,1),(0,0)]);
        store.db.execute("UPDATE messages SET flags=1,folder_id=?1 WHERE uid=1", [b])?;
        assert_eq!(counts(&store)?, [(1,0),(1,0)]);
        store.db.execute("UPDATE messages SET flags=0", [])?;
        assert_eq!(counts(&store)?, [(1,1),(1,1)]);
        store.db.execute_batch("BEGIN; DELETE FROM messages; ROLLBACK;")?;
        assert_eq!(store.folder_count(&[a,b])?, 2);
        store.db.execute("DELETE FROM messages WHERE folder_id=?1", [a])?;
        store.db.execute("DELETE FROM folders WHERE id=?1", [b])?;
        assert_eq!(counts(&store)?, [(0,0)]);
        assert_eq!(store.folder_count(&[a,b])?, 0);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn sender_history_index_upgrades_existing_stores_without_a_sort() -> Result<()> {
        let (mut store, dir) = temp_store("sender-history");
        let inbox = store.upsert_folder("home", "INBOX", None, Some("inbox"), true)?;
        store.db.execute("DROP INDEX messages_sender_history", [])?;
        for uid in 1..=3 {
            add(&mut store, inbox, uid, &msg(uid, "Test"), SEEN);
        }
        store.db.execute("UPDATE messages SET sender_addr='ALICE@example.com' WHERE uid=2", [])?;
        store.db.execute("UPDATE messages SET sender_addr='' WHERE uid=3", [])?;
        drop(store);

        let store = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
        let rows = store.senders()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.to_ascii_lowercase(), "alice@example.com");
        assert_eq!(rows[0].2, 2);
        let plan = store.db.prepare(&format!("EXPLAIN QUERY PLAN {}", Store::SENDERS_SQL))?
            .query_map([], |r| r.get::<_, String>(3))?.collect::<rusqlite::Result<Vec<_>>>()?;
        assert!(plan.iter().any(|s| s.contains("messages_sender_history")), "{plan:?}");
        assert!(!plan.iter().any(|s| s.contains("TEMP B-TREE")), "{plan:?}");
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn sent_actions_follow_moves_separate_accounts_and_only_index_direct_replies() -> Result<()> {
        use crate::compose::{MessageOrigin, SentAction};
        let (mut store, dir) = temp_store("sent-action-index");
        let inbox = store.upsert_folder("home", "INBOX", None, Some("inbox"), true)?;
        let sent = store.upsert_folder("home", "Sent", None, Some("sent"), true)?;
        let work = store.upsert_folder("work", "Sent", None, Some("sent"), true)?;
        let archive = store.upsert_folder("work", "Archive", None, None, true)?;
        let original = "m1@example.com";
        add(&mut store, inbox, 1, &msg(1, "Schedule"), SEEN);
        let id = store.find_in_folder(inbox, original)?.unwrap();
        let reply = |mid, parent: &str| format!("Message-ID: <{mid}>\r\nReferences: <{original}>\r\n{parent}Subject: Re: Schedule\r\n\r\nText");
        for (uid, mid, parent) in [(1,"one@home","In-Reply-To: <m1@example.com>\r\n"),
            (2,"two@home","In-Reply-To: <m1@example.com>\r\n"), (3,"ancestor@home","")] {
            add(&mut store, sent, uid, reply(mid,parent).as_bytes(), SEEN);
        }
        // Reproduce the old index. Only the Maildir headers distinguish direct replies from ancestors.
        store.db.execute("DELETE FROM sent_actions", [])?;
        assert_eq!(store.backfill_sent_headers(sent)?, 3);
        assert_eq!(store.backfill_sent_headers(sent)?, 0);
        assert_eq!(store.sent_history(id)?.iter().map(|(a, _)| *a).collect::<Vec<_>>(), [SentAction::Reply; 2]);
        let forward = msg(9,"Fwd: Schedule");
        add(&mut store, work, 1, &forward, SEEN);
        add(&mut store, archive, 1, &forward, SEEN);
        let origin = MessageOrigin { account: "home".into(), message_id: original.into(), action: SentAction::Forward };
        for _ in 0..2 { store.record_sent_action(&origin, "work", "m9@example.com")?; }
        assert_eq!(store.row(id)?.unwrap().sent_actions, 3);
        // Arrival order and folder duplicates must not determine the arrow or menu order.
        store.db.execute("UPDATE messages SET date=CASE message_id WHEN 'one@home' THEN 300
            WHEN 'two@home' THEN 100 ELSE 200 END", [])?;
        assert_eq!(store.row(id)?.unwrap().latest_sent_action, Some(SentAction::Reply));
        let history = store.sent_history(id)?;
        assert_eq!(history.iter().map(|(action, row)| (*action, row.date)).collect::<Vec<_>>(),
            [(SentAction::Reply, 300), (SentAction::Forward, 200), (SentAction::Reply, 100)]);
        store.db.execute("UPDATE messages SET date=400 WHERE message_id='m9@example.com'", [])?;
        assert_eq!(store.row(id)?.unwrap().latest_sent_action, Some(SentAction::Forward));
        let history = store.sent_history(id)?;
        assert_eq!(history.iter().map(|(a, _)| *a).collect::<Vec<_>>(), [SentAction::Forward, SentAction::Reply, SentAction::Reply]);
        assert_eq!(history[0].1.folder_id, work);
        store.discard(history[0].1.id)?;
        let history = store.sent_history(id)?;
        assert_eq!((history[0].0, history[0].1.folder_id), (SentAction::Forward, archive));
        add(&mut store, archive, 2, &msg(1, "Another copy"), SEEN);
        let other = store.find_in_folder(archive, original)?.unwrap();
        assert_eq!(store.row(other)?.unwrap().sent_actions, 0);
        store.forget_account("work")?;
        assert_eq!(store.row(id)?.unwrap().sent_actions, 1);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn imported_forwards_use_the_direct_parent_and_outermost_prefix() -> Result<()> {
        use crate::compose::{MessageOrigin, SentAction};
        let (mut store, dir) = temp_store("imported-forward");
        let inbox = store.upsert_folder("home", "INBOX", None, Some("inbox"), true)?;
        let sent = store.upsert_folder("home", "Sent", None, Some("sent"), true)?;
        let parent = "m1@example.com";
        add(&mut store, inbox, 1, &msg(1, "Schedule"), SEEN);
        let id = store.find_in_folder(inbox, parent)?.unwrap();
        let outgoing = |mid, subject, headers| format!("Message-ID: <{mid}>\r\nSubject: {subject}\r\n{headers}\r\nBody");
        let direct = "In-Reply-To: <m1@example.com>\r\n";
        let local_id = "0123456789abcdef0123456789abcdef@example.com";
        let origin = MessageOrigin { account: "home".into(), message_id: parent.into(), action: SentAction::Reply };
        store.record_sent_action(&origin, "home", local_id)?;
        for (uid, mid, subject, headers) in [
            (1, "reply@elsewhere", "Re: Fwd: Schedule", direct),
            (2, "forward@elsewhere", "fWd: Re: Schedule", direct),
            (3, "unrelated@elsewhere", "FW: Schedule", "References: <m1@example.com>\r\n"),
            (4, local_id, "FW: Manually edited subject", direct),
        ] {
            add(&mut store, sent, uid, outgoing(mid, subject, headers).as_bytes(), SEEN);
        }
        let verify = |s: &Store| -> Result<()> {
            let history = s.sent_history(id)?;
            assert_eq!(history.len(), 3);
            assert_eq!(history.iter().filter(|(a, _)| *a == SentAction::Reply).count(), 2);
            let (_, forward) = history.iter().find(|(a, _)| *a == SentAction::Forward).unwrap();
            assert_eq!(forward.message_id.as_deref(), Some("forward@elsewhere"));
            Ok(())
        };
        verify(&store)?;
        // Upgrade an existing index whose importer labeled every direct parent a reply.
        store.db.execute_batch("ALTER TABLE sent_actions DROP COLUMN recorded; UPDATE sent_actions SET kind=1;")?;
        initialize_schema(&mut store.db)?;
        verify(&store)?;
        store.backfill_sent_headers(sent)?;
        verify(&store)?;
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn folder_reader_can_switch_while_sync_holds_the_writer() {
        let (writer, dir) = temp_store("folder-reader");
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let fid = writer.upsert_folder("test", "INBOX", None, Some("inbox"), true).unwrap();
        writer.transaction(|_| {
            let mut reader = Store::open_reader(&paths)?;
            assert_eq!(reader.folders()?[0].id, fid);
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
            reader.cancel_reads_when(cancelled)?;
            let error = reader.db.query_row(
                "WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n WHERE x<10000) SELECT sum(x) FROM n",
                [], |r| r.get::<_, i64>(0),
            ).unwrap_err();
            assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::OperationInterrupted));
            assert!(Store::open_reader(&paths)?.list(&[fid])?.is_empty());
            Ok(())
        }).unwrap();
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_opening_merges_cached_headers_and_refreshes_changed_folders() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let (mut store, dir) = temp_store("opening-headers");
        let a = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        let b = store.upsert_folder("b", "INBOX", None, Some("inbox"), true)?;
        let cache = browse::OpeningCache::default();
        assert!(cache.read(&store, &[a,b], false)?.complete);
        for (folder, end) in [(a, 100), (b, 101)] {
            store.db.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?2)
                INSERT INTO messages(folder_id,uid,date,sender,subject,recipients,size)
                SELECT ?1,i,i,'Tester','Hello','reader',10 FROM n",params![folder,end])?;
        }
        let first = cache.read(&store, &[a], false)?;
        assert!(first.complete);
        assert_eq!(first.rows.len(), 100);
        cache.warm(&store,b,false)?;
        // A merged view and subsequent individual visits must work even if
        // SQLite refuses to hydrate any message header a second time.
        store.db.authorizer(Some(|ctx:AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name:"messages", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }))?;
        let merged = cache.read(&store, &[a,b], false)?;
        let second = cache.read(&store, &[b], false)?;
        assert!(!second.complete);
        assert_eq!(second.rows.len(), 100);
        assert_eq!(second.rows[99].date, 2);
        assert!(!merged.complete);
        assert_eq!(merged.rows.len(), 100);
        assert!(merged.rows.windows(2).all(|r|(r[0].date,r[0].id)>(r[1].date,r[1].id)));
        assert_eq!(merged.rows[0].date, 101);
        assert!(merged.rows.iter().any(|r|r.folder_id==a));
        store.db.authorizer(None::<fn(AuthContext<'_>)->Authorization>)?;
        store.db.execute("UPDATE messages SET date=102,subject='Revised' WHERE folder_id=? AND uid=1",[a])?;
        assert_eq!(cache.read(&store,&[a,b],false)?.rows[0].subject,"Revised");
        assert_eq!(cache.read(&store,&[a,b],true)?.rows[0].date,1);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn local_marks_follow_copies_and_restore_current_server_priority() -> Result<()> {
        use browse::{Browse, SortKey};
        let (store, dir) = temp_store("local-marks");
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let inbox = store.upsert_folder("home", "INBOX", None, Some("inbox"), true)?;
        let archive = store.upsert_folder("home", "Archive", None, None, true)?;
        let work = store.upsert_folder("work", "INBOX", None, Some("inbox"), true)?;
        let mut h = parse_header(1, b"Subject: delivery\r\nMessage-ID: <one@demo>\r\nImportance: high\r\n\r\n", Some(50), 20, SEEN);
        let low = parse_header(2, b"Subject: delivery\r\nImportance: low\r\n\r\n", Some(60), 20, 0);
        store.insert_headers(inbox, &[h.clone(), low.clone()])?;
        store.insert_headers(work, &[h.clone()])?;
        let first = store.selected_rows(&[1])?;
        store.set_mark(&first, Mark::Priority(Some(Priority::Normal)))?;
        store.set_mark(&first, Mark::Flag(Some(FlagColor::Blue)))?;
        let row = store.row(1)?.unwrap();
        assert_eq!((row.flags, row.flag_color, row.priority), (SEEN, FlagColor::Blue, Priority::Normal));
        let other = store.row(3)?.unwrap();
        assert_eq!((other.flag_color, other.priority), (FlagColor::Orange, Priority::High));
        store.insert_headers(archive, &[h.clone()])?;
        assert_eq!(store.row(4)?.unwrap().flag_color, FlagColor::Blue);
        store.set_mark(&store.selected_rows(&[2])?, Mark::Priority(Some(Priority::High)))?;
        let order = Browse::new(Store::open_reader(&paths)?, &[inbox], false, Some((SortKey::Priority, false)), &[])?;
        assert_eq!(order.message_ids()?, [2, 1]);
        assert_eq!(store.search("delivery", Some(&[inbox]), 10)?.iter().find(|r| r.id==1).unwrap().priority, Priority::Normal);
        h.priority = Priority::Low;
        store.refresh_graph_headers(inbox, &[h])?;
        assert_eq!(store.row(1)?.unwrap().priority, Priority::Normal);
        drop((store, order));
        let store = Store::open(&paths)?;
        assert_eq!(store.row(1)?.unwrap().flag_color, FlagColor::Blue);
        store.set_mark(&first, Mark::Priority(None))?;
        assert_eq!(store.row(1)?.unwrap().priority, Priority::Low);
        assert_eq!(store.row(4)?.unwrap().priority, Priority::High);
        store.set_mark(&first, Mark::Flag(None))?;
        assert_eq!(store.row(1)?.unwrap().flag_color, FlagColor::Orange);
        store.forget_account("home")?;
        assert_eq!(store.db.query_row("SELECT count(*) FROM message_marks", [], |r|r.get::<_, i64>(0))?, 0);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn priority_survives_index_upgrade_and_sorts_with_flags() -> Result<()> {
        use browse::{Browse, SortKey};
        let (mut store, dir) = temp_store("message-priority");
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let folder = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        for (uid, header, flags) in [(1, "Importance: low", FLAGGED), (2, "X-Priority: 1 (Highest)", 0),
            (3, "Priority: normal", 0)] {
            let raw = format!("{header}\r\nSubject: delivery {uid}\r\nMessage-ID: <p{uid}@example.com>\r\n\r\nPriority: urgent");
            add(&mut store, folder, uid, raw.as_bytes(), flags);
        }
        assert_eq!(store.row(2)?.unwrap().priority, Priority::High);
        assert_eq!(store.row(3)?.unwrap().priority, Priority::Normal);
        assert_eq!(store.search("delivery", None, 10)?.len(), 3);
        store.db.execute_batch("DROP TRIGGER changes_update; ALTER TABLE messages DROP COLUMN priority")?;
        initialize_schema(&mut store.db)?;
        assert_eq!(store.row(1)?.unwrap().priority, Priority::Normal);
        assert_eq!(store.backfill_priorities()?, Some(true));
        assert_eq!(store.backfill_priorities()?, None);
        assert_eq!(store.row(1)?.unwrap().priority, Priority::Low);
        assert_eq!(store.row(2)?.unwrap().priority, Priority::High);
        let sorted = |key| Browse::new(Store::open_reader(&paths)?, &[folder], false, Some((key, false)), &[]);
        let mut priority = sorted(SortKey::Priority)?;
        let mut flags = sorted(SortKey::Flag)?;
        assert_eq!(priority.message_ids()?, [2, 3, 1]);
        assert_eq!(flags.message_ids()?[0], 1);
        let seq = store.change_seq()?;
        store.db.execute("UPDATE messages SET flags=4 WHERE id=2", [])?;
        assert!(flags.refresh_since(seq, &Default::default())?.is_none());
        assert!(priority.refresh_since(seq, &Default::default())?.is_some());
        let seq = store.change_seq()?;
        store.db.execute("UPDATE messages SET priority=-1 WHERE id=2", [])?;
        assert!(priority.refresh_since(seq, &Default::default())?.is_none());
        drop((store, priority, flags));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn upgrade_change_log_preserves_cursor_and_distinguishes_reorders() -> Result<()> {
        use browse::{Browse, SortKey};
        let (writer, dir) = temp_store("change-kinds");
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let a = writer.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        let b = writer.upsert_folder("a", "Archive", None, None, true)?;
        let raw = msg(1, "One");
        writer.insert_headers(a, &[parse_header(1, &raw, None, raw.len() as u32, SEEN)])?;
        let seq = writer.change_seq()?;
        writer.db.execute_batch(
            "DROP TRIGGER changes_insert; DROP TRIGGER changes_update; DROP TRIGGER changes_delete;
             DROP TRIGGER changes_attachment; DROP TRIGGER changes_attachment_delete; DROP TRIGGER changes_list_fields;
             ALTER TABLE changes DROP COLUMN old_date; ALTER TABLE changes DROP COLUMN old_folder;
             ALTER TABLE changes DROP COLUMN kind;
             CREATE TRIGGER changes_update AFTER UPDATE ON messages
               BEGIN INSERT INTO changes(message) VALUES(new.id); END;"
        )?;
        drop(writer);
        let writer = Store::open(&paths)?;
        assert_eq!(writer.change_seq()?, seq);
        let build = |folder, sort| Browse::new(Store::open_reader(&paths)?, &[folder], false, sort, &[]);
        let mut inbox = build(a, None)?;
        let mut attachments = build(a, Some((SortKey::Attach, false)))?;
        let mut archive = build(b, None)?;
        let empty = Default::default();
        // The date view already includes the pre-upgrade change in its snapshot.
        assert!(inbox.refresh_since(0, &empty)?.unwrap().2.is_none());
        assert_eq!(inbox.message_ids()?, [1]);
        writer.store_body(a, 1, &raw)?;
        assert!(inbox.refresh_since(seq, &empty)?.unwrap().1.is_empty());
        let seq = writer.change_seq()?;
        writer.db.execute("INSERT INTO attachments(message,name,type,size) VALUES(1,'a','text/plain',1)", [])?;
        assert!(inbox.refresh_since(seq, &empty)?.is_some());
        assert!(attachments.refresh_since(seq, &empty)?.is_none());
        let seq = writer.change_seq()?;
        writer.db.execute("UPDATE messages SET folder_id=?1 WHERE folder_id=?2", params![b,a])?;
        assert!(inbox.refresh_since(seq, &empty)?.unwrap().2.is_some());
        assert!(archive.refresh_since(seq, &empty)?.unwrap().2.is_some());
        assert!(inbox.message_ids()?.is_empty());
        assert_eq!(archive.message_ids()?, [1]);
        drop((inbox, attachments, archive, writer));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn warmed_folder_revision_tracks_changes_to_either_side_of_a_move() -> Result<()> {
        let (mut writer, dir) = temp_store("folder-revisions");
        let a = writer.upsert_folder("test","INBOX",None,Some("inbox"),true)?;
        let b = writer.upsert_folder("test","Archive",None,None,true)?;
        add(&mut writer,a,1,&msg(1,"One"),SEEN);
        let ar = writer.folder_revision(&[a])?;
        let br = writer.folder_revision(&[b])?;
        writer.db.execute("UPDATE messages SET flags=0 WHERE folder_id=?1",[a])?;
        assert!(writer.folder_revision(&[a])? > ar);
        assert_eq!(writer.folder_revision(&[b])?,br);
        let ar = writer.folder_revision(&[a])?;
        writer.db.execute("UPDATE messages SET folder_id=?1 WHERE folder_id=?2",params![b,a])?;
        assert!(writer.folder_revision(&[a])? > ar);
        assert!(writer.folder_revision(&[b])? > br);
        let both = writer.folder_revision(&[a,b])?;
        writer.db.execute("DELETE FROM messages WHERE folder_id=?1",[b])?;
        assert!(writer.folder_revision(&[a,b])? > both);
        drop(writer);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    fn msg(n: u32, subject: &str) -> Vec<u8> {
        format!(
            "From: Alice <alice@example.com>\r\nTo: me@example.com\r\nSubject: {subject}\r\nMessage-ID: <m{n}@example.com>\r\nDate: Tue, 1 Dec 2026 10:00:00 +0000\r\n\r\nbody {n} quarterly widgets\r\n"
        )
        .into_bytes()
    }

    fn add(s: &mut Store, f: i64, uid: u32, raw: &[u8], flags: u8) {
        let h = parse_header(uid, raw, Some(1_700_000_000 + uid as i64), raw.len() as u32, flags);
        s.insert_headers(f, &[h]).unwrap();
        s.store_body(f, uid, raw).unwrap();
        s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    }

    const INVITE: &[u8] = b"From: Alice <alice@example.com>\r\nTo: me@example.com\r\nSubject: Board meeting\r\nMessage-ID: <abc@example.com>\r\nDate: Tue, 1 Dec 2026 10:00:00 +0000\r\nContent-Type: multipart/mixed; boundary=XX\r\n\r\n--XX\r\nContent-Type: text/plain\r\n\r\nPlease review the quarterly widgets report.\r\n--XX\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n--XX--\r\n";

    #[test]
    fn malware_search_tracks_rescans_and_new_copies() {
        let (mut store, dir) = temp_store("duplicate-verdict");
        let f = store.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let raw = msg(1, "meeting");
        add(&mut store, f, 1, &raw, 0);
        let id = store.search("meeting", None, 10).unwrap()[0].id;
        store.record_malware_scan(id, &digest(&raw), Some("test")).unwrap();
        store.db.execute_batch("ALTER TABLE malware_scans DROP COLUMN detections").unwrap();
        initialize_schema(&mut store.db).unwrap();
        assert!(store.malware_detections(id, None).unwrap().is_empty());
        assert_eq!(store.malware_scan(&digest(&raw)).unwrap(), Some(Some("test".into())));
        add(&mut store, f, 2, &raw, 0);
        let hits = store.search("is:virus", None, 10).unwrap();
        assert_eq!(hits.len(), 2);
        for row in hits {
            assert_eq!(store.filtered(row.id).unwrap().unwrap().2.as_deref(), Some("test"));
        }
        store.record_malware_scan(id, &digest(&raw), None).unwrap();
        assert!(store.search("is:virus", None, 10).unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mail_moves_with_mail_dir() {
        let dir = std::env::temp_dir().join(format!("thurn-test-{}-maildir", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.join("data") };
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = |extra: &str| std::fs::write(&paths.config_file, format!("[[account]]\nname = \"a\"\n{extra}\n[[account.identity]]\naddress = \"a@x.org\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"p\"\n")).unwrap();
        cfg("");
        let raw = msg(1, "Kept");
        {
            let s = Store::open(&paths).unwrap();
            let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
            s.insert_headers(f, &[parse_header(1, &raw, None, raw.len() as u32, 0)]).unwrap();
            s.store_body(f, 1, &raw).unwrap();
            assert!(s.dir(f).unwrap().starts_with(dir.join("data/mail")));
        }
        // A relocated mail root must survive reopening.
        let other = dir.join("elsewhere");
        cfg(&format!("mail_dir = {}", toml_edit::value(other.to_str().unwrap())));
        let s = Store::open(&paths).unwrap();
        assert!(!dir.join("data/mail/a").exists(), "moved, not copied");
        assert!(other.join("a/INBOX").is_dir());
        let id = s.search("subject:kept", None, 10).unwrap()[0].id;
        assert_eq!(s.load_body(id).unwrap().unwrap(), raw);
        drop(s);
        cfg("");
        let s = Store::open(&paths).unwrap();
        assert!(dir.join("data/mail/a/INBOX").is_dir() && !other.join("a").exists());
        assert_eq!(s.load_body(id).unwrap().unwrap(), raw);
        // Exercise cross-device copying when a second filesystem is available.
        let shm = std::path::Path::new("/dev/shm").join(format!("thurn-test-{}", std::process::id()));
        if cfg!(unix) && std::fs::create_dir_all(&shm).is_ok() {
            drop(s);
            cfg(&format!("mail_dir = \"{}\"", shm.display()));
            let s = Store::open(&paths).unwrap();
            assert!(!dir.join("data/mail/a").exists() && shm.join("a/INBOX").is_dir());
            assert_eq!(s.load_body(id).unwrap().unwrap(), raw);
            let _ = std::fs::remove_dir_all(&shm);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn downloads_preserve_header_indexes_and_match_across_fields() -> Result<()> {
        let (s, dir) = temp_store("fts-download");
        let f = s.upsert_folder("test", "INBOX", None, None, true)?;
        let raw = msg(1, "Café minutes");
        s.insert_headers(f, &[parse_header(1, &raw, None, raw.len() as u32, 0)])?;
        let id = s.ids_for_uids(f, &[1])?[0];
        // A delete + reinsert would move the row to a new FTS5 segment.
        let origins = || s.db.query_row(
            "SELECT a.origin, b.origin FROM fts_docsize a JOIN fts_sub_docsize b USING(id) WHERE id=?1",
            [id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        );
        let initial = origins()?;
        assert_eq!(s.search("cafe", None, 10)?.len(), 1);
        s.store_partial(f, 1, b"Subject: minutes\r\n\r\nplaceholder")?;
        assert!(s.load_for_scan(id)?.is_none());
        assert_eq!(s.matching("minutes body:placeholder", &[id])?, [id]);
        s.store_body(f, 1, &raw)?;
        assert_eq!(s.load_for_scan(id)?, Some((raw.clone(), digest(&raw))));
        assert_eq!(digest(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(origins()?, initial);
        for q in ["cafe quarterly widg", "from:al body:widgets", "subject:min \"quarterly widgets\"", "widgets minutes"] {
            assert_eq!(s.search(q, None, 10)?.len(), 1, "{q}");
            assert_eq!(s.matching(q, &[id])?, [id], "{q}");
        }
        for q in ["body:minutes", "placeholder", "subject:widgets", "\"minutes body\""] {
            assert!(s.search(q, None, 10)?.is_empty(), "{q}");
        }
        s.forget(f, 1)?;
        assert_eq!(s.db.query_row("SELECT count(*) FROM fts_body", [], |r| r.get::<_, i64>(0))?, 0);
        drop(s);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn combined_word_index_remains_searchable_until_replacement() -> Result<()> {
        let (mut s, dir) = temp_store("fts-existing");
        let f = s.upsert_folder("test", "INBOX", None, None, true)?;
        let raw = msg(1, "notes");
        add(&mut s, f, 1, &raw, 0);
        let id = s.ids_for_uids(f, &[1])?[0];
        s.db.execute_batch("DROP TRIGGER messages_fts_body_delete; DROP TABLE fts_body;")?;
        s.db.execute("INSERT OR REPLACE INTO fts(rowid, subject, body) VALUES (?1, 'notes', 'legacy')", [id])?;
        assert_eq!(s.matching("notes body:legacy", &[id])?, [id]);
        initialize_schema(&mut s.db)?;
        assert_eq!(s.matching("notes body:legacy", &[id])?, [id]);
        // A missing file can be scheduled for backfill despite an existing index.
        s.db.execute("UPDATE messages SET body_state = 0 WHERE id = ?1", [id])?;
        s.store_body(f, 1, &raw)?;
        assert!(s.search("legacy", None, 10)?.is_empty());
        assert_eq!(s.matching("notes body:widgets", &[id])?, [id]);
        drop(s);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn copy_and_reindex() {
        let (s, dir) = temp_store("copy");
        let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        s.upsert_folder("a", "Keep", Some("/"), None, true).unwrap();
        let raw = msg(3, "Copy me");
        s.insert_headers(f, &[parse_header(3, &raw, None, raw.len() as u32, 0)]).unwrap();
        s.store_body(f, 3, &raw).unwrap();
        let p = s.copy_local("a", "Keep", &raw, SEEN).unwrap();
        assert!(p.starts_with(dir.join("mail/a/Keep")), "{p:?}");
        assert_eq!(std::fs::read(&p).unwrap(), raw);
        assert!(s.copy_local("a", "Nowhere", &raw, 0).is_err());
        assert_eq!(s.reindex_folder(f).unwrap(), 1);
        assert_eq!(s.search("quarterly", None, 10).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn indexing_preserves_files_and_searches_only_the_body_and_filenames() {
        let (mut s, dir) = temp_store("metadata-only");
        let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let raw = concat!("From: Test <sender@example.org>\r\nMessage-ID: <test@example.org>\r\n",
            "Content-Type: multipart/mixed; boundary=X\r\n\r\n",
            "--X\r\nContent-Type: text/plain\r\n\r\nquarterly review\r\n",
            "--X\r\nContent-Type: application/pdf; name=itinerary.pdf\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\nY29uZmlkZW50aWFs\r\n",
            "--X\r\nContent-Type: text/calendar\r\nContent-Transfer-Encoding: base64\r\n\r\n",
            "QkVHSU46VkNBTEVOREFSDQpFTkQ6VkNBTEVOREFSDQo=\r\n--X--\r\n").as_bytes();
        add(&mut s, f, 1, raw, SEEN);
        let id = s.ids_for_uids(f, &[1]).unwrap()[0];
        assert_eq!(s.search("quarterly", None, 10).unwrap().len(), 1);
        assert_eq!(s.search("itinerary", None, 10).unwrap().len(), 1);
        assert!(s.search("confidential", None, 10).unwrap().is_empty());
        let size: i64 = s.db.query_row("SELECT size FROM attachments WHERE message=?1 AND name='itinerary.pdf' AND type='application/pdf'",
            [id], |r| r.get(0)).unwrap();
        assert_eq!(size, 12);
        let saved = s.load_complete_body(id).unwrap().unwrap();
        assert_eq!(saved, raw);
        assert_eq!(crate::attachments::bytes(&saved, 0).unwrap(), b"confidential");
        let invite = std::fs::read_dir(dir.join("invites")).unwrap().next().unwrap().unwrap();
        assert_eq!(std::fs::read(invite.path()).unwrap(), b"BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn maildir_index_search_and_invites() {
        let (s, dir) = temp_store("basic");
        let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let h = parse_header(7, INVITE, None, INVITE.len() as u32, 0);
        assert_eq!((h.sender.as_str(), h.subject.as_str()), ("Alice", "Board meeting"));
        assert_eq!(s.insert_headers(f, &[h]).unwrap(), 1);
        assert_eq!(s.search("board", None, 10).unwrap().len(), 1);
        assert_eq!(s.search("widgets", None, 10).unwrap().len(), 0);

        s.store_body(f, 7, INVITE).unwrap();
        assert_eq!(s.search("quarterly widg", None, 10).unwrap().len(), 1);
        assert_eq!(s.search("from:alice", None, 10).unwrap().len(), 1);
        assert_eq!(s.search("\"weird", None, 10).unwrap().len(), 0);

        let files: Vec<_> = std::fs::read_dir(dir.join("mail/a/INBOX/new")).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(files[0].path()).unwrap(), INVITE);
        let id = s.list(&[f]).unwrap()[0].id;
        assert_eq!(s.load_body(id).unwrap().unwrap(), INVITE);
        assert_eq!(std::fs::read_dir(dir.join("invites")).unwrap().count(), 1);

        s.set_flag(id, SEEN, true).unwrap();
        let cur: Vec<_> = std::fs::read_dir(dir.join("mail/a/INBOX/cur")).unwrap().flatten().collect();
        assert!(cur[0].file_name().to_str().unwrap().ends_with(&crate::maildir::fixture_name(",U=7:2,S")));

        s.delete_uids(f, &[7]).unwrap();
        assert_eq!(s.search("board", None, 10).unwrap().len(), 0);
        assert_eq!(std::fs::read_dir(dir.join("mail/a/INBOX/cur")).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cached_body_reads_for_account_with_slash() -> Result<()> {
        let (mut s, dir) = temp_store("slash-read");
        let inbox = s.upsert_folder("older/account", "INBOX", Some("/"), None, true)?;
        let raw = msg(1, "legacy");
        add(&mut s, inbox, 1, &raw, SEEN);
        let id = s.ids_for_uids(inbox, &[1])?[0];
        assert_eq!(s.read_cached_body(id, false, None)?.unwrap().0, raw);
        drop(s);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn duplicates_hard_link_for_account_with_slash() -> Result<()> {
        let (mut s, dir) = temp_store("slash-dedup");
        let inbox = s.upsert_folder("a/b", "INBOX", Some("/"), None, true)?;
        let archive = s.upsert_folder("a/b", "Archive", Some("/"), None, true)?;
        let raw = msg(1, "legacy");
        add(&mut s, inbox, 1, &raw, SEEN);
        add(&mut s, archive, 9, &raw, SEEN);
        let original = s.file_path(s.ids_for_uids(inbox, &[1])?[0])?.unwrap();
        let copy = s.file_path(s.ids_for_uids(archive, &[9])?[0])?.unwrap();
        assert_ne!(original, copy);
        assert_eq!(filesystem::file_id(&original)?, filesystem::file_id(&copy)?);
        drop(s);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn duplicates_are_hard_linked() {
        let (mut s, dir) = temp_store("dedup");
        let a = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
        let b = s.upsert_folder("a", "Archive", Some("/"), None, true).unwrap();
        let raw = msg(1, "same");
        add(&mut s, a, 1, &raw, SEEN);
        add(&mut s, b, 9, &raw, SEEN);
        let p = std::fs::read_dir(dir.join("mail/a/Archive/cur")).unwrap().next().unwrap().unwrap().path();
        let original = std::fs::read_dir(dir.join("mail/a/INBOX/cur")).unwrap().next().unwrap().unwrap().path();
        assert_eq!(filesystem::file_id(&p).unwrap(), filesystem::file_id(&original).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn catches_up_with_other_clients() {
        let (mut s, dir) = temp_store("scan");
        let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let arch = s.upsert_folder("a", "Archive", Some("/"), None, true).unwrap();
        s.set_folder_state(arch, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
        for uid in 1..=4 {
            add(&mut s, inbox, uid, &msg(uid, &format!("m{uid}")), SEEN);
        }
        s.scan("a").unwrap();
        let idir = dir.join("mail/a/INBOX");
        let name = |uid: u32| {
            std::fs::read_dir(idir.join("cur")).unwrap().flatten()
                .map(|e| e.file_name().into_string().unwrap())
                .find(|n| n.contains(&format!(",U={uid}{}", maildir::FLAGS))).unwrap()
        };
        // Simulate an external client flagging, deleting, moving and delivering mail between
        // scans.
        let n1 = name(1);
        std::fs::rename(idir.join("cur").join(&n1), idir.join("cur").join(n1.replace("2,S", "2,FS"))).unwrap();
        std::fs::remove_file(idir.join("cur").join(name(2))).unwrap();
        let n3 = name(3);
        std::fs::copy(idir.join("cur").join(&n3), dir.join(crate::maildir::fixture_name("mail/a/Archive/cur/1701.M1P2.laptop:2,S"))).unwrap();
        std::fs::remove_file(idir.join("cur").join(n3)).unwrap();
        std::fs::write(dir.join("mail/a/Archive/new/1702.M2P2.laptop"), msg(50, "draft")).unwrap();
        // Force distinct timestamps even on coarse filesystems.
        s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();

        let c = s.scan("a").unwrap();
        assert_eq!(c.flagged, vec![inbox]);
        assert_eq!(c.deleted, vec![(inbox, "INBOX".to_string(), 2, s.ids_for_uids(inbox, &[2]).unwrap()[0])]);
        assert_eq!(c.moved, vec![(inbox, "INBOX".to_string(), 3, "Archive".to_string())]);
        let ups = s.uploads("a").unwrap();
        assert_eq!(ups.len(), 1);
        assert!(ups[0].path.ends_with("new/1702.M2P2.laptop"));

        // A stale server listing must preserve an unacknowledged local flag edit.
        let pushes = s.merge_flags(inbox, &[(1, SEEN)], IdentityKind::Imap).unwrap();
        assert_eq!(pushes.iter().map(|(t, a, r)| (t.uid, *a, *r)).collect::<Vec<_>>(), [(1, FLAGGED, 0)]);

        // Adopt the moved file when the destination reports its new UID.
        let retry = s.scan("a").unwrap();
        assert_eq!(retry.moved, c.moved);
        assert_eq!(retry.deleted, c.deleted);
        s.finish_move(s.move_source(inbox, 3, "Archive").unwrap().unwrap()).unwrap();
        let raw3 = msg(3, "m3");
        s.insert_headers(arch, &[parse_header(77, &raw3, Some(1), raw3.len() as u32, SEEN)]).unwrap();
        let rows = s.list(&[arch]).unwrap();
        assert!(rows[0].has_body);
        assert!(std::fs::read_dir(dir.join("mail/a/Archive/cur")).unwrap().flatten()
            .any(|e| e.file_name().to_str().unwrap() == crate::maildir::fixture_name("1701.M1P2.laptop,U=77:2,S")));
        s.forget(inbox, 2).unwrap();
        let c2 = s.scan("a").unwrap();
        assert!(c2.deleted.is_empty() && c2.moved.is_empty() && s.uploads("a").unwrap().len() == 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pending_move_follows_the_file_until_acknowledgement() {
        let (mut store, dir) = temp_store("move-again");
        let inbox = store.upsert_folder("a", "INBOX", None, None, true).unwrap();
        let first = store.upsert_folder("a", "First", None, None, true).unwrap();
        let second = store.upsert_folder("a", "Second", None, None, true).unwrap();
        for folder in [first, second] {
            store.set_folder_state(folder, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
        }
        add(&mut store, inbox, 1, &msg(1, "move twice"), 0);
        let file = maildir::list(&store.dir(inbox).unwrap()).unwrap()[0].rel();
        let path = |folder| store.dir(folder).unwrap().join(&file);
        std::fs::rename(path(inbox), path(first)).unwrap();
        assert_eq!(store.scan("a").unwrap().moved[0].3, "First");
        std::fs::rename(path(first), path(second)).unwrap();
        assert!(store.move_source(inbox, 1, "First").unwrap().is_none());
        let changes = store.scan("a").unwrap();
        assert_eq!(changes.moved, [(inbox, "INBOX".into(), 1, "Second".into())]);
        assert!(changes.deleted.is_empty() && store.uploads("a").unwrap().is_empty());
        std::fs::rename(path(second), path(inbox)).unwrap();
        let changes = store.scan("a").unwrap();
        assert!(changes.moved.is_empty() && changes.deleted.is_empty() && store.uploads("a").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unmatched_cache_files_are_held_while_moves_copies_and_new_files_sync() {
        let (mut s, dir) = temp_store("unmatched-cache");
        let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let arch = s.upsert_folder("a", "Archive", Some("/"), None, true).unwrap();
        s.set_folder_state(arch, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
        for uid in 1..=3 {
            add(&mut s, inbox, uid, &msg(uid, &format!("m{uid}")), SEEN);
        }
        s.scan("a").unwrap();
        let (idir, adir) = (s.dir(inbox).unwrap(), s.dir(arch).unwrap());
        let file = |uid| maildir::list(&idir).unwrap().into_iter().find(|e| e.uid() == Some(uid)).unwrap().rel();
        // Simulate a cached file left behind after a server expunge.
        let stale = file(1);
        s.forget(inbox, 1).unwrap();
        // Preserve download-style names during external moves and copies.
        let (moved, copied) = (file(2), file(3));
        std::fs::rename(idir.join(&moved), adir.join(&moved)).unwrap();
        std::fs::copy(idir.join(&copied), adir.join(&copied)).unwrap();
        std::fs::write(adir.join("new/1702.M2P2.laptop"), msg(50, "new")).unwrap();
        s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();

        let c = s.scan("a").unwrap();
        assert_eq!(c.moved, [(inbox, "INBOX".into(), 2, "Archive".into())]);
        assert!(c.deleted.is_empty());
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
        let mut ups: Vec<_> = s.uploads("a").unwrap().into_iter().map(|u| u.path).collect();
        ups.sort();
        assert_eq!(ups, [adir.join(&copied), adir.join("new/1702.M2P2.laptop")]);
        assert_eq!(std::fs::read(idir.join(&stale)).unwrap(), msg(1, "m1"), "the expunged message's bytes are kept");
        // Warn once and keep the stale file out of the upload queue.
        s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
        let c = s.scan("a").unwrap();
        assert!(c.warnings.is_empty() && c.deleted.is_empty());
        assert_eq!(s.uploads("a").unwrap().len(), 2);
        assert!(idir.join(&stale).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_copy_check_ignores_identical_mail_in_another_account() {
        let (mut s, dir) = temp_store("copy-other-account");
        let a = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let b = s.upsert_folder("b", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let raw = msg(1, "same bytes");
        add(&mut s, a, 1, &raw, SEEN);
        add(&mut s, b, 1, &raw, SEEN);
        s.scan("a").unwrap();
        // Identical UIDs in another account cannot identify the source.
        s.forget(a, 1).unwrap();
        s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
        let c = s.scan("a").unwrap();
        assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
        assert!(c.warnings[0].contains("no longer on the server"));
        assert!(s.uploads("a").unwrap().is_empty() && c.deleted.is_empty());
        assert_eq!(maildir::list(&s.dir(a).unwrap()).unwrap().len(), 1, "the bytes are kept");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_maildir_is_not_read_as_deleted_mail() {
        let (mut s, dir) = temp_store("missing-maildir");
        let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        add(&mut s, inbox, 1, &msg(1, "kept"), SEEN);
        add(&mut s, inbox, 2, &msg(2, "unseen"), 0);
        assert!(s.scan("a").unwrap().deleted.is_empty());
        let idir = s.dir(inbox).unwrap();
        let (aside, sides) = (dir.join("aside"), ["cur", "new"].map(|sub| idir.join(sub)));
        assert!(maildir::list(&idir).unwrap().iter().any(|e| e.sub == "cur") && maildir::list(&idir).unwrap().iter().any(|e| e.sub == "new"));
        // Check each missing directory before and after refreshing the server listing.
        let gone = [
            idir.clone(),
            sides[0].clone(),
            sides[1].clone(),
            dir.join("mail"),  // Simulate an unmounted mail volume.
            dir.join("mail/a"),
        ];
        for path in gone {
            std::fs::rename(&path, &aside).unwrap();
            s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
            for _ in 0..2 {
                let c = s.scan("a").unwrap();
                assert!(c.deleted.is_empty() && c.moved.is_empty() && c.warnings.is_empty(), "{path:?}: {c:?}");
                assert_eq!(s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap(), inbox);
                assert!(!path.exists(), "{path:?}: not recreated empty");
            }
            std::fs::rename(&aside, &path).unwrap();
            let c = s.scan("a").unwrap();
            assert!(c.deleted.is_empty() && c.warnings.is_empty(), "{path:?} back: {c:?}");
            assert_eq!(s.list(&[inbox]).unwrap().len(), 2, "{path:?}: the index is kept");
        }
        // An intact listing can confirm a deletion.
        let e = maildir::list(&idir).unwrap().into_iter().find(|e| e.uid() == Some(2)).unwrap();
        std::fs::remove_file(idir.join(e.rel())).unwrap();
        assert_eq!(s.scan("a").unwrap().deleted, [(inbox, "INBOX".into(), 2, s.ids_for_uids(inbox, &[2]).unwrap()[0])]);
        // An intact empty folder can confirm deletion of its last message.
        for e in maildir::list(&idir).unwrap() {
            std::fs::remove_file(idir.join(e.rel())).unwrap();
        }
        s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
        let mut deleted: Vec<_> = s.scan("a").unwrap().deleted.into_iter().map(|d| d.2).collect();
        deleted.sort();
        assert_eq!(deleted, [1, 2]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_renamed_during_the_scan_rolls_the_scan_back() {
        let (mut s, dir) = temp_store("scan-rename");
        let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        add(&mut s, inbox, 1, &msg(1, "legacy partial"), 0);
        add(&mut s, inbox, 2, &msg(2, "kept"), 0);
        s.scan("a").unwrap();
        s.db.execute("UPDATE messages SET body_state = 3, partial_sha256 = NULL WHERE uid = 1", []).unwrap();
        let idir = s.dir(inbox).unwrap();
        std::fs::write(idir.join("new/1702.M2P2.laptop"), msg(50, "new")).unwrap();
        // Simulate flag renames between directory listing and file inspection.
        let listed = maildir::list(&idir).unwrap();
        for e in &listed {
            std::fs::rename(idir.join(e.rel()), idir.join(e.with_flags(SEEN).rel())).unwrap();
        }
        let only_new: Vec<_> = listed.iter().filter(|e| !maildir::is_own_file(e)).cloned().collect();
        for files in [listed, only_new] {
            let mut plan = scan::ScanPlan::default();
            let err = s.inspect_folder(inbox, "INBOX".into(), files, 0, &mut plan)
                .and_then(|()| s.read_deliveries(&mut plan))
                .unwrap_err();
            assert!(err.is::<scan::Changed>(), "{err:#}");
        }
        let count = |sql: &str| s.db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT count(*) FROM pending"), 0, "nothing was queued from the stale listing");
        assert_eq!(count("SELECT count(*) FROM messages WHERE partial_sha256 IS NOT NULL"), 0);
        // A stable retry must recover the flags and queue the new file exactly once.
        s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
        let c = s.scan("a").unwrap();
        assert!(c.deleted.is_empty() && c.moved.is_empty() && c.warnings.is_empty());
        assert_eq!(c.flagged, [inbox]);
        assert_eq!(s.uploads("a").unwrap().len(), 1);
        assert_eq!(count("SELECT count(*) FROM messages WHERE partial_sha256 IS NOT NULL"), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mass_deletion_is_refused() {
        let (mut s, dir) = temp_store("mass");
        let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
        for uid in 1..=60 {
            add(&mut s, f, uid, &msg(uid, "x"), SEEN);
        }
        s.scan("a").unwrap();
        std::fs::remove_dir_all(dir.join("mail/a/INBOX/cur")).unwrap();
        std::fs::create_dir(dir.join("mail/a/INBOX/cur")).unwrap();
        s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
        let c = s.scan("a").unwrap();
        assert!(c.deleted.is_empty());
        assert_eq!(c.warnings.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rebuild_relinks_without_download() {
        let (mut s, dir) = temp_store("rebuild");
        let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
        let raw = msg(5, "keep me");
        add(&mut s, f, 5, &raw, SEEN);
        drop(s);
        std::fs::remove_file(dir.join("thurn.db")).unwrap();
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let s = Store::open(&paths).unwrap();
        let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
        // A scan before the first sync must recognize cached downloads.
        let c = s.scan("a").unwrap();
        assert!(c.deleted.is_empty() && c.moved.is_empty() && s.uploads("a").unwrap().is_empty());
        s.insert_headers(f, &[parse_header(5, &raw, Some(1), raw.len() as u32, FLAGGED)]).unwrap();
        s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
        assert_eq!(s.relink(f).unwrap(), 1);
        assert_eq!(maildir::list(&s.dir(f).unwrap()).unwrap()[0].flags(), FLAGGED);
        assert!(s.merge_flags(f, &[(5, FLAGGED)], IdentityKind::Imap).unwrap().is_empty(), "stale file flags must not be pushed");
        assert!(s.scan("a").unwrap().deleted.is_empty() && s.uploads("a").unwrap().is_empty());
        assert!(s.list(&[f]).unwrap()[0].has_body);
        assert_eq!(s.search("widgets", None, 10).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A move of account "a" to another drive, as far as `stage` says, in a
    /// fresh store: (store, its folder, the move).
    fn interrupted_move(tag: &str) -> (Store, PathBuf, MailMove) {
        let (s, dir) = temp_store(tag);
        let m = MailMove { id: "m1".into(), from: dir.join("old/a"), to: dir.join("new/a"), root: dir.join("new"), placed: false };
        write_tree(&m.from, &[("INBOX/cur/1", "one"), ("Lists/new/2", "two")]);
        s.set_state("a", "mail_root", Some(&dir.join("old").to_string_lossy())).unwrap();
        s.set_mail_move("a", Some(&m)).unwrap();
        (s, dir, m)
    }

    fn write_tree(root: &Path, files: &[(&str, &str)]) {
        for (name, text) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    /// The move ended well: the mail is at the destination and nowhere else.
    fn assert_moved(s: &Store, m: &MailMove) {
        assert_eq!(std::fs::read_to_string(m.to.join("INBOX/cur/1")).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(m.to.join("Lists/new/2")).unwrap(), "two");
        assert!(!m.from.exists(), "the original is removed");
        assert!(!m.to.join(MOVE_MARKER).exists() && !m.staging().exists(), "nothing of the move is left behind");
        assert_eq!(s.state("a", "mail_root").unwrap().as_deref(), Some(&*m.root.to_string_lossy()));
        assert!(s.mail_moves().unwrap().is_empty());
    }

    #[test]
    fn failed_flush_leaves_an_unpublished_copy_and_a_retryable_move() -> Result<()> {
        let (s, dir, m) = interrupted_move("move-flush");
        let err = s.copy_into_place(&m, |_| Err(std::io::Error::other("flush failed"))).unwrap_err();
        assert_eq!(err.to_string(), "flush failed");
        assert!(m.staging().is_dir() && !m.staging().join(MOVE_MARKER).exists());
        assert!(!m.to.exists());
        assert_eq!(std::fs::read(m.from.join("INBOX/cur/1"))?, b"one");
        assert_eq!(s.mail_moves()?.len(), 1);
        s.finish_mail_move("a", m.clone())?;
        assert_moved(&s, &m);
        drop(s);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_mail_move_to_another_drive_resumes_from_each_place_it_can_stop() {
        // An empty destination is safe to reuse before copying starts.
        let (s, dir, m) = interrupted_move("move-start");
        std::fs::create_dir_all(&m.to).unwrap();
        s.finish_mail_move("a", m.clone()).unwrap();
        assert_moved(&s, &m);
        let _ = std::fs::remove_dir_all(dir);

        // Restart an interrupted staging copy from its intact source.
        let (s, dir, m) = interrupted_move("move-copying");
        write_tree(&m.staging(), &[("INBOX/cur/1", "on")]);
        s.finish_mail_move("a", m.clone()).unwrap();
        assert_moved(&s, &m);
        let _ = std::fs::remove_dir_all(dir);

        // The completion marker survives a crash before the index update.
        let (s, dir, m) = interrupted_move("move-renamed");
        copy_tree(&m.from, &m.to).unwrap();
        std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
        s.finish_mail_move("a", m.clone()).unwrap();
        assert_moved(&s, &m);
        let _ = std::fs::remove_dir_all(dir);

        // Simulate a crash after the index switches to the destination.
        let (s, dir, m) = interrupted_move("move-placed");
        copy_tree(&m.from, &m.to).unwrap();
        std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
        let placed = MailMove { placed: true, ..m.clone() };
        s.set_state("a", "mail_root", Some(&m.root.to_string_lossy())).unwrap();
        s.set_mail_move("a", Some(&placed)).unwrap();
        s.finish_mail_move("a", placed.clone()).unwrap();
        assert_moved(&s, &m);
        let _ = std::fs::remove_dir_all(dir);

        // Resume cleanup even when the original tree has already disappeared.
        for left in [true, false] {
            let (s, dir, m) = interrupted_move("move-cleanup");
            copy_tree(&m.from, &m.to).unwrap();
            std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
            std::fs::remove_dir_all(m.from.join("INBOX")).unwrap();
            if !left {
                std::fs::remove_dir_all(&m.from).unwrap();
            }
            let placed = MailMove { placed: true, ..m.clone() };
            s.set_state("a", "mail_root", Some(&m.root.to_string_lossy())).unwrap();
            s.set_mail_move("a", Some(&placed)).unwrap();
            s.finish_mail_move("a", placed).unwrap();
            assert_moved(&s, &m);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_mail_move_removes_nothing_unless_the_destination_is_its_own_finished_copy() {
        let untouched = |s: &Store, m: &MailMove| {
            assert_eq!(std::fs::read_to_string(m.from.join("INBOX/cur/1")).unwrap(), "one", "the original stays");
            assert_eq!(std::fs::read_to_string(m.from.join("Lists/new/2")).unwrap(), "two");
            assert_eq!(s.mail_moves().unwrap().len(), 1, "the move stays on record");
        };
        // Preserve unrelated mail at an unmarked destination.
        let (s, dir, m) = interrupted_move("move-foreign");
        write_tree(&m.to, &[("INBOX/cur/9", "someone else's")]);
        assert!(s.finish_mail_move("a", m.clone()).unwrap_err().to_string().contains("other mail at the destination"));
        untouched(&s, &m);
        assert_eq!(std::fs::read_to_string(m.to.join("INBOX/cur/9")).unwrap(), "someone else's");
        assert_ne!(s.state("a", "mail_root").unwrap().as_deref(), Some(&*m.root.to_string_lossy()));
        let _ = std::fs::remove_dir_all(dir);

        // Reject a completion marker belonging to another move.
        let (s, dir, m) = interrupted_move("move-other-marker");
        write_tree(&m.to, &[(MOVE_MARKER, "m0")]);
        assert!(s.finish_mail_move("a", m.clone()).is_err());
        untouched(&s, &m);
        assert_eq!(move_marker(&m.to).as_deref(), Some("m0"));
        let _ = std::fs::remove_dir_all(dir);

        // The index alone cannot prove the destination copy is complete.
        let (s, dir, m) = interrupted_move("move-unmarked");
        copy_tree(&m.from, &m.to).unwrap();
        let placed = MailMove { placed: true, ..m.clone() };
        s.set_mail_move("a", Some(&placed)).unwrap();
        assert!(s.finish_mail_move("a", placed).unwrap_err().to_string().contains("Nothing was removed"));
        untouched(&s, &m);
        let _ = std::fs::remove_dir_all(dir);

        // Leave the move pending while the source volume is unavailable.
        let (s, dir, m) = interrupted_move("move-no-source");
        std::fs::remove_dir_all(&m.from).unwrap();
        assert!(s.finish_mail_move("a", m.clone()).unwrap_err().to_string().contains("isn't there"));
        assert_eq!(s.mail_moves().unwrap().len(), 1);
        assert_ne!(s.state("a", "mail_root").unwrap().as_deref(), Some(&*m.root.to_string_lossy()));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The copy is in place and recorded; the original is still there.
    fn placed_move(tag: &str) -> (Store, PathBuf, MailMove) {
        let (s, dir, m) = interrupted_move(tag);
        copy_tree(&m.from, &m.to).unwrap();
        std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
        let placed = MailMove { placed: true, ..m.clone() };
        s.set_state("a", "mail_root", Some(&m.root.to_string_lossy())).unwrap();
        s.set_mail_move("a", Some(&placed)).unwrap();
        (s, dir, placed)
    }

    #[test]
    fn mail_delivered_to_the_original_after_the_copy_is_not_lost() {
        let (s, dir, m) = placed_move("move-late");
        // Concurrent deliveries and edits must survive source cleanup.
        write_tree(&m.from, &[
            ("INBOX/new/3", "three"),
            ("Late/cur/5", "five"),  // Include folders created after copying began.
            ("Lists/new/2", "changed"),  // Preserve a source file edited since copying.
            ("INBOX/tmp/4", "being written"),
            (crate::maildir::fixture_name("INBOX/cur/1:2,S").as_str(), "one"),  // Match a copied message despite a filename change.
        ]);
        s.finish_mail_move("a", m.clone()).unwrap();
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        assert_eq!(read(m.to.join("INBOX/new/3")), "three");
        assert_eq!(read(m.to.join("Late/cur/5")), "five");
        assert_eq!(read(m.to.join("INBOX/cur/1")), "one");
        assert_eq!(read(m.to.join("Lists/new/2")), "two");
        assert!(!m.from.join("INBOX/new/3").exists() && !m.from.join("Late").exists() && !m.from.join("INBOX/cur/1").exists());
        assert_eq!(read(m.from.join("Lists/new/2")), "changed", "kept for you to check");
        assert_eq!(read(m.from.join("INBOX/tmp/4")), "being written");
        assert_eq!(read(m.from.join(crate::maildir::fixture_name("INBOX/cur/1:2,S"))), "one");
        assert!(!m.to.join("INBOX/tmp/4").exists() && !m.to.join(crate::maildir::fixture_name("INBOX/cur/1:2,S")).exists());
        assert!(s.mail_moves().unwrap().is_empty() && !m.to.join(MOVE_MARKER).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cleanup_stopped_midway_carries_late_mail_over_on_the_next_start() {
        let (s, dir, m) = placed_move("move-late-restart");
        write_tree(&m.from, &[("INBOX/new/3", "three"), ("INBOX/new/6", "six")]);
        // Resume after one completed transfer and one partial copy.
        write_tree(&m.to, &[("INBOX/new/3", "three"), ("INBOX/new/.6.thurn-copy", "si")]);
        std::fs::remove_file(m.from.join("INBOX/cur/1")).unwrap();
        drop(s);
        // Simulate a delivery during downtime.
        write_tree(&m.from, &[("Lists/cur/7", "seven")]);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let s = Store::open(&paths).unwrap();
        assert_moved(&s, &m);
        for (file, text) in [("INBOX/new/3", "three"), ("INBOX/new/6", "six"), ("Lists/cur/7", "seven")] {
            assert_eq!(std::fs::read_to_string(m.to.join(file)).unwrap(), text);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn interrupted_mail_move_resumes_on_reopen() {
        let (s, dir, m) = interrupted_move("move-reopen");
        assert_eq!(MailMove::parse(&m.text()).unwrap(), m);
        drop(s);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let s = Store::open(&paths).unwrap();
        assert_moved(&s, &m);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unsubscribed_folder_keeps_its_files_for_when_it_is_subscribed_again() {
        let (mut s, dir) = temp_store("set-aside");
        let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let lists = s.upsert_folder("a", "Lists", Some("/"), None, true).unwrap();
        let gone = s.upsert_folder("a", "Gone", Some("/"), None, true).unwrap();
        let raw = msg(1, "kept");
        add(&mut s, lists, 7, &raw, SEEN);
        add(&mut s, gone, 8, &msg(2, "deleted on the server"), 0);
        let (lists_dir, gone_dir) = (s.dir(lists).unwrap(), s.dir(gone).unwrap());
        // Distinguish an unsubscribed folder from a deleted one.
        s.retain_folders("a", &[inbox], &HashSet::from(["Lists"])).unwrap();
        assert_eq!(s.folders().unwrap().len(), 1);
        assert_eq!(maildir::list(&lists_dir).unwrap().len(), 1, "the unsubscribed folder's file stays");
        assert!(maildir::list(&gone_dir).unwrap().is_empty(), "the deleted folder's file is removed");
        // Reuse the cached file after resubscription.
        let lists = s.upsert_folder("a", "Lists", Some("/"), None, true).unwrap();
        assert!(s.scan("a").unwrap().deleted.is_empty() && s.uploads("a").unwrap().is_empty());
        s.insert_headers(lists, &[parse_header(7, &raw, Some(1), raw.len() as u32, SEEN)]).unwrap();
        s.set_folder_state(lists, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
        assert_eq!(s.relink(lists).unwrap(), 1);
        assert!(s.list(&[lists]).unwrap()[0].has_body);
        assert!(s.scan("a").unwrap().deleted.is_empty() && s.uploads("a").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unsupported_indexes_are_left_untouched() -> Result<()> {
        for version in [0, 1, 2, 3, 4, 5, 6, SCHEMA_VERSION + 1] {
            let dir = tempfile::tempdir()?;
            let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
            let db = Connection::open(paths.db())?;
            db.pragma_update(None, "user_version", version)?;
            db.execute_batch("CREATE TABLE messages (id INTEGER PRIMARY KEY, subject TEXT);
                              INSERT INTO messages VALUES (1, 'keep me')")?;
            drop(db);
            let before = std::fs::read(paths.db())?;
            let blobs = dir.path().join("blobs");
            std::fs::create_dir(&blobs)?;
            std::fs::write(blobs.join("example"), b"keep")?;

            let error = Store::open(&paths).err().expect("unsupported database opened").to_string();
            match version {
                0 => assert!(error.contains("nonempty"), "{error}"),
                SCHEMA_VERSION.. => assert!(error.contains("newer version"), "{error}"),
                _ => assert!(error.contains(&format!("version {version}.")), "{error}"),
            }
            assert!(Store::open_reader(&paths).is_err());
            assert_eq!(std::fs::read(paths.db())?, before);
            assert_eq!(std::fs::read(blobs.join("example"))?, b"keep");
        }
        Ok(())
    }

    #[test]
    fn failed_schema_setup_rolls_back_earlier_changes() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        // The last setup step cannot index this incomplete outbox.
        db.execute_batch("CREATE TABLE outbox (id INTEGER PRIMARY KEY); INSERT INTO outbox VALUES (1)")?;
        assert!(initialize_schema(&mut db).is_err());
        assert_eq!(db.query_row("SELECT count(*) FROM sqlite_schema WHERE name='messages'", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT id FROM outbox", [], |r| r.get::<_, i64>(0))?, 1);
        Ok(())
    }

    #[test]
    fn empty_index_initializes_once_and_keeps_sync_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
        drop(Connection::open(paths.db())?);
        let mut store = Store::open(&paths)?;
        assert_eq!(store.db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?, SCHEMA_VERSION);
        let folder = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        add(&mut store, folder, 1, &msg(1, "first"), 0);
        let first = store.ids_for_uids(folder, &[1])?[0];
        store.discard(first)?;
        store.set_state("a", "rules_mark", Some(&first.to_string()))?;
        drop(store);

        let mut store = Store::open(&paths)?;
        assert_eq!(store.state("a", "rules_mark")?, Some(first.to_string()));
        add(&mut store, folder, 2, &msg(2, "next"), 0);
        assert!(store.ids_for_uids(folder, &[2])?[0] > first);
        Ok(())
    }

    #[test]
    fn reset_matches_adopted_files_without_message_id_by_content() {
        let (mut s, dir) = temp_store("reset-adopted");
        let f = s.upsert_folder("a", "Drafts", None, None, true).unwrap();
        let raw = b"From: me@example.org\r\nSubject: draft\r\n\r\ntext\r\n";
        s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
        std::fs::write(s.dir(f).unwrap().join("new/external"), raw).unwrap();
        s.scan("a").unwrap();
        add(&mut s, f, 1, raw, 0);
        s.reset_folder(f).unwrap();
        let other = b"Subject: other\r\n\r\nother\r\n";
        s.insert_headers(f, &[parse_header(1, other, None, other.len() as u32, 0)]).unwrap();
        assert_eq!(s.relink(f).unwrap(), 0, "a reused UID cannot identify the file");
        s.set_folder_state(f, FolderState { uidvalidity: 2, ..Default::default() }).unwrap();
        s.scan("a").unwrap();
        assert!(s.uploads("a").unwrap().is_empty());
        add(&mut s, f, 2, raw, FLAGGED);
        let files = maildir::list(&s.dir(f).unwrap()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].uid(), Some(2));
        assert_eq!(files[0].flags(), FLAGGED);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn relink_keeps_messages_sharing_a_message_id() {
        let (mut s, dir) = temp_store("dupid");
        let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
        let raw = msg(5, "same id");
        add(&mut s, f, 5, &raw, SEEN);
        add(&mut s, f, 6, &raw, SEEN);  // Resends can share a Message-ID across distinct UIDs.
        drop(s);
        std::fs::remove_file(dir.join("thurn.db")).unwrap();
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let s = Store::open(&paths).unwrap();
        let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
        s.insert_headers(f, &[parse_header(5, &raw, Some(1), raw.len() as u32, SEEN), parse_header(6, &raw, Some(1), raw.len() as u32, SEEN)])
            .unwrap();
        s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
        assert_eq!(s.relink(f).unwrap(), 2, "both files linked, neither removed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opening_at_the_same_time() {
        let (s, dir) = temp_store("race");
        drop(s);
        // Recreate a schema from before these columns existed.
        let db = Connection::open(dir.join("thurn.db")).unwrap();
        db.execute_batch(
            "DROP TRIGGER changes_check_update; DROP INDEX messages_by_domain; ALTER TABLE messages DROP COLUMN sender_domain;
             ALTER TABLE checks DROP COLUMN new_sender;",
        )
        .unwrap();
        drop(db);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let opens: Vec<_> = (0..8).map(|_| {
            let p = paths.clone();
            std::thread::spawn(move || Store::open(&p).map(|_| ()).map_err(|e| e.to_string()))
        }).collect();
        for t in opens {
            assert_eq!(t.join().unwrap(), Ok(()));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn muted_threads_and_blocked_senders() {
        let (s, dir) = temp_store("mute");
        let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        let mk = |uid: u32, id: &str, refs: &str, from: &str, received: i64| {
            let raw = format!("From: X <{from}>\r\nSubject: s\r\nMessage-ID: <{id}>\r\nReferences: {refs}\r\n\r\nhi\r\n");
            parse_header(uid, raw.as_bytes(), Some(received), 10, 0)
        };
        s.insert_headers(inbox, &[mk(1, "root@x", "", "a@x.example", 100)]).unwrap();
        s.set_muted(&["root@x".into()], true).unwrap();
        s.insert_headers(inbox, &[mk(2, "r1@x", "<root@x>", "b@x.example", 200), mk(3, "other@x", "", "c@x.example", 200)]).unwrap();
        // Later replies must inherit the mute.
        s.insert_headers(inbox, &[mk(4, "r2@x", "<r1@x>", "d@x.example", 300)]).unwrap();
        let flags = |uid| s.list(&[inbox]).unwrap().into_iter().find(|r| r.message_id.as_deref() == Some(uid)).unwrap().flags;
        assert_ne!(flags("r1@x") & SEEN, 0, "reply in a muted thread arrives read");
        assert_ne!(flags("r2@x") & SEEN, 0, "and replies to it");
        assert_eq!(flags("other@x") & SEEN, 0, "other mail untouched");
        let pushed = s.merge_flags(inbox, &[(2, 0), (4, 0)], IdentityKind::Imap).unwrap();
        assert!([2, 4].iter().all(|u| pushed.iter().any(|(t, a, r)| (t.uid, *a, *r) == (*u, SEEN, 0))));
        assert!(s.is_muted("r1@x").unwrap());
        // Blocking affects only subsequent arrivals.
        s.set_blocked("spam@bad.example", true).unwrap();
        let now = jiff::Timestamp::now().as_second();
        s.insert_headers(inbox, &[mk(5, "old@x", "", "spam@bad.example", now - 3600), mk(6, "new@x", "", "SPAM@bad.example", now + 5)]).unwrap();
        let ids = s.blocked_in_inbox("a").unwrap();
        assert_eq!(ids.len(), 1, "only the one after the block (address case ignored)");
        assert!(s.matching("from:", &ids).unwrap().is_empty());
        s.set_blocked("spam@bad.example", false).unwrap();
        assert!(s.blocked_in_inbox("a").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn followup_store() -> Result<(tempfile::TempDir, Store, i64)> {
        let dir = tempfile::tempdir()?;
        let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
        let store = Store::open(&paths)?;
        let f = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        Ok((dir, store, f))
    }

    #[test]
    fn transaction_effects_fire_for_header_insert() -> Result<()> {
        let (dir, store, f) = followup_store()?;
        let signal = dir.path().join(Store::CALENDAR_SIGNAL);
        // Headers alone are not calendar objects. Queue an actual calendar
        // change in the same transaction and ensure the nested insert defers it.
        let write = |s: &Store| -> Result<()> {
            s.events_changed();
            s.insert_headers(f, &[parse_header(1, INVITE, None, 100, 0)])?;
            assert!(!signal.exists());
            Ok(())
        };
        let failed: Result<()> = store.transaction(|s| { write(s)?; anyhow::bail!("rollback") });
        assert!(failed.is_err() && !signal.exists());
        store.transaction(write)?;
        assert!(signal.exists());
        Ok(())
    }

    #[test]
    fn write_inside_snapshot_is_rejected() -> Result<()> {
        let (_dir, store, f) = followup_store()?;
        let snapshot = store.snapshot()?;
        assert!(store.insert_headers(f, &[parse_header(1, INVITE, None, 100, 0)]).is_err());
        snapshot.commit()?;
        assert!(store.uids(f)?.is_empty());
        assert_eq!(store.insert_headers(f, &[parse_header(1, INVITE, None, 100, 0)])?, 1);
        Ok(())
    }

    #[test]
    fn poisoned_download_lock_recovers() -> Result<()> {
        let (_dir, store, _) = followup_store()?;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock(&store.downloads);
            panic!("interrupt worker")
        }));
        assert!(store.downloads.is_poisoned());
        store.transaction(|s| { s.incoming.borrow_mut().push(1); Ok(()) })?;
        assert!(!store.downloads.is_poisoned());
        Ok(())
    }

    #[test]
    fn schema_revision_tracks_migrations() {
        let source = include_str!("store.rs").replace("\r\n", "\n");
        let migration = source.split_once("fn update_schema(").unwrap().1.split_once("fn truncate_utf8(").unwrap().0;
        let hash = sha_hex([SCHEMA, migration, browse::THREAD_SCHEMA, outbox::SCHEMA, event_index::SCHEMA,
            marks::SCHEMA, sent_actions::SCHEMA].join("\n").replace("\r\n", "\n").as_bytes());
        assert_eq!((SCHEMA_REVISION, hash.as_str()), (1, "66c583d3ceb85b88ae2f834e3ada60269efc8935976dae4447c05a6e1899dd51"), "bump SCHEMA_REVISION and record the schema hash");
    }

    #[test]
    fn open_migrates_when_revision_old() -> Result<()> {
        let (_dir, mut store, _) = followup_store()?;
        store.db.execute("UPDATE meta SET value='0:'||?1 WHERE key='schema_revision'",
            [store.db.pragma_query_value(None, "schema_version", |r| r.get::<_,i64>(0))?])?;
        assert!(!schema_current(&store.db)?);
        initialize_schema(&mut store.db)?;
        assert!(schema_current(&store.db)?);
        Ok(())
    }

    #[test]
    fn draft_schedule_reads_bounded_header() -> Result<()> {
        let (dir, store, _) = followup_store()?;
        let path = dir.path().join("draft");
        std::fs::write(&path, vec![b'x'; 1024*1024])?;
        assert_eq!(store.draft_schedule_for_file(&path, Some("bad".into())), None);
        std::fs::write(&path, b"X-Thurn-Send-At: 100\r\n\r\nBody")?;
        assert_eq!(store.draft_schedule_for_file(&path, Some("bad".into())), None);
        assert_eq!(store.draft_schedule_for_file(&path, Some("new".into())), Some(DraftSchedule::NeedsReview));
        Ok(())
    }

    #[test]
    fn list_search_and_row_agree() -> Result<()> {
        let (_dir, mut store, f) = followup_store()?;
        add(&mut store, f, 1, &msg(1, "sample"), FLAGGED);
        let rows = store.list(&[f])?;
        assert_eq!(rows, store.search("sample", Some(&[f]), 5)?);
        assert_eq!(store.row(rows[0].id)?.as_ref(), rows.first());
        Ok(())
    }

    #[test]
    fn deliver_local_missing_special_returns_none() -> Result<()> {
        let (_dir, store, _) = followup_store()?;
        assert!(store.deliver_local("a", "sent", INVITE, 0)?.is_none());
        Ok(())
    }

    #[test]
    fn download_counts_match_lists() -> Result<()> {
        let (_dir, store, f) = followup_store()?;
        let headers: Vec<_> = (1..=5).map(|n| parse_header(n, &msg(n, "sample"), Some(n.into()), n*10, 0)).collect();
        store.insert_headers(f, &headers)?;
        store.db.execute("UPDATE messages SET body_state=uid-1 WHERE uid<=4", [])?;
        for partial in [false, true] {
            let due = store.downloads_due(f, None, 100, 10, partial)?;
            assert_eq!(store.body_count(f, None, 100, partial)?, due.len());
            let mut items = due.iter().map(|&(uid,_,size)| (uid,size)).collect::<Vec<_>>();
            items.sort();
            assert_eq!(items, if partial { vec![(4,40)] } else { vec![(1,10),(5,50)] });
            store.defer_body(f, items[0].0)?;
            assert_eq!(store.body_count(f, None, 100, partial)?, due.len());
            assert_eq!(store.downloads_due(f, None, 100, 10, partial)?.len(), due.len()-1);
        }
        Ok(())
    }

    #[test]
    fn changes_cover_edges() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE changes(seq INTEGER)")?;
        assert!(!changes_cover(&db, 2)?);
        db.execute("INSERT INTO changes VALUES(4)", [])?;
        assert!(!changes_cover(&db, 2)?);
        assert!(changes_cover(&db, 3)?);
        Ok(())
    }

    #[test]
    fn nested_writes_rollback_and_current_schema_needs_no_writer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
        let store = Store::open(&paths)?;
        let f = store.upsert_folder("a", "INBOX", None, None, true)?;
        let write = |s: &Store| -> Result<()> {
            s.insert_headers(f, &[parse_header(1, b"Subject: test\n\n", None, 1, 0)])?;
            s.transaction(|s| s.set_flag(s.ids_for_uids(f, &[1])?[0], SEEN, true))
        };
        let failed: Result<()> = store.transaction(|s| { write(s)?; anyhow::bail!("rollback") });
        assert_eq!(failed.unwrap_err().to_string(), "rollback");
        assert!(store.uids(f)?.is_empty());
        let mut store = store;
        let commits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = commits.clone();
        store.db.commit_hook(Some(move || { count.fetch_add(1, std::sync::atomic::Ordering::Relaxed); false }))?;
        store.transaction(write)?;
        assert_eq!(commits.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(store.list(&[f])?[0].flags & SEEN, SEEN);
        let _writer = rusqlite::Transaction::new_unchecked(&store.db, rusqlite::TransactionBehavior::Immediate)?;
        let mut db = Connection::open(paths.db())?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        initialize_schema(&mut db)?;
        assert_eq!(db.total_changes(), 0);
        for (dir, local) in [("/a", true), (r"\a", true), (r"C:\a", true), ("Z:/a", true), ("C:a", false), ("1:/x", false), ("mail", false)] {
            assert_eq!(db.query_row("SELECT is_local_dir(?1)", [dir], |r| r.get::<_, bool>(0))?, local);
        }
        Ok(())
    }

    #[test]
    fn reopening_keeps_added_columns() {
        let (s, dir) = temp_store("reopen");
        drop(s);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let s = Store::open(&paths).expect("second open: columns added once only");
        assert_eq!(s.count_from_domain("example.com", i64::MAX).unwrap(), 0);
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn spam_queries_skip_history_but_honor_explicit_corrections() -> Result<()> {
        let (mut s, dir) = temp_store("spam-window");
        let inbox = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        let junk = s.upsert_folder("a", "Spam", None, Some("junk"), true)?;
        let other = s.upsert_folder("b", "INBOX", None, Some("inbox"), true)?;
        // Old local mail and recent headers must cost no work on each poll.
        s.db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<3000)
             INSERT INTO messages(folder_id,uid,date,received,sender,recipients,subject,size,body_state)
             SELECT ?1,i,0,i%2*200,'','','',1,1-i%2 FROM n", [inbox])?;
        let insert = |folder: i64, received: i64, state: i64, digest: &str| -> Result<i64> {
            s.db.execute(
                "INSERT INTO messages(folder_id,uid,date,received,sender,recipients,subject,size,flags,
                                      body_state,sha256,partial_sha256)
                 VALUES(?1,3000+?2,0,?2,'','','',1,1,?3,
                        CASE WHEN ?3=1 THEN ?4 END, CASE WHEN ?3=3 THEN ?4 END)",
                params![folder, received, state, digest])?;
            Ok(s.db.last_insert_rowid())
        };
        let old = insert(inbox, 10, 3, "partial")?;
        insert(other, 10, 3, "partial")?;
        let ham = insert(inbox, 100, 1, "read")?;
        let spam = insert(junk, 101, 1, "junk")?;
        let corrected = insert(junk, 102, 1, "corrected")?;
        s.db.execute_batch(
            "INSERT INTO spam_feedback(account,digest,spam,trained) VALUES
                ('a','partial',1,NULL), ('a','corrected',0,1)")?;
        s.save_filtered(ham, Some(("H", 0.0)), None)?;

        // Bound SQLite VM work instead of asserting a particular query plan.
        s.db.progress_handler(5000, Some(|| true))?;
        assert_eq!(s.unfiltered(100, 10)?, [(corrected, false), (spam, false)]);
        let pending = s.to_train(100, 10)?;
        assert_eq!(pending, [(corrected, false, Some(true)), (spam, true, None),
                             (ham, false, None), (old, true, None)]);
        assert_eq!(s.to_train(100, 2)?, pending[..2]);
        s.db.execute("UPDATE spam_feedback SET trained=spam", [])?;
        assert_eq!(s.to_train(100, 10)?, pending[1..3]);
        drop(s);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "subprocess for spam training tests"]
    fn train_in_child() -> Result<()> {
        let dir = PathBuf::from(std::env::var_os("THURN_TRAIN_TEST").unwrap());
        let s = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
        assert!(!s.mark_spam_verdict(1, true, &crate::filters::Filters::stub(&dir))?);
        Ok(())
    }

    #[cfg(unix)]
    fn training_processes(crash: bool) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (mut s, dir) = temp_store(if crash { "trainer-crash" } else { "trainers" });
        let f = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        add(&mut s, f, 1, &msg(1, "train"), SEEN);
        drop(s);
        let exe = dir.join("stub");
        std::fs::write(&exe, r#"#!/bin/sh
echo "$3" >> "$0.calls"
sleep 0.3
"#)?;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))?;
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.args(["--ignored", "--exact", "store::tests::train_in_child"]).env("THURN_TRAIN_TEST", &dir);
        if crash {
            assert_eq!(cmd.env("THURN_TEST_CRASH_AT","spam-trained").status()?.code(), Some(86));
        } else {
            let mut first = cmd.spawn()?;
            let mut second = cmd.spawn()?;
            assert!(first.wait()?.success());
            assert!(second.wait()?.success());
        }
        let s = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
        assert_eq!(s.filtered(1)?.unwrap().0.as_deref(), Some("S"));
        assert!(s.to_train(0, 10)?.is_empty());
        assert_eq!(std::fs::read_to_string(dir.join("stub.calls"))?, "-s\n");
        let claims = s.db.execute("UPDATE spam_training SET claimed=unixepoch()-3601 WHERE owner IS NOT NULL", [])?;
        assert_eq!(claims, usize::from(crash));
        if crash {
            assert_eq!(s.to_train(0, 10)?, [(1, true, None)]);
            assert!(!s.train_message(1, true, &crate::filters::Filters::stub(&dir))?);
            assert_eq!(std::fs::read_to_string(dir.join("stub.calls"))?, "-s\n-s\n");
            assert!(s.to_train(0, 10)?.is_empty());
        }
        drop(s);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn two_processes_one_message() -> Result<()> { training_processes(false) }

    #[cfg(unix)]
    #[test]
    fn failure_after_training_before_ack() -> Result<()> { training_processes(true) }

    #[cfg(unix)]
    #[test]
    fn training_releases_writer() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (mut s, dir) = temp_store("training-lock");
        let f = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        add(&mut s, f, 1, &msg(1, "train"), SEEN);
        let id = s.ids_for_uids(f, &[1])?[0];
        let exe = dir.join("stub");
        std::fs::write(&exe, r#"#!/bin/sh
cd "$(dirname "$0")"
echo "$@" >> calls
sleep 0.35
"#)?;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))?;
        let other = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
        let log = dir.join("calls");
        let filters = crate::filters::Filters::stub(&dir);
        let worker = std::thread::spawn(move || -> Result<()> {
            other.db.busy_timeout(std::time::Duration::ZERO)?;
            for _ in 0..200 {
                if log.exists() {
                    other.db.execute_batch("BEGIN IMMEDIATE; COMMIT")?;
                    other.mark_spam_verdict(id, true, &filters)?;
                    return other.record_spam_verdict(id, false);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            anyhow::bail!("trainer never started")
        });
        let start = std::time::Instant::now();
        s.mark_spam_verdict(id, true, &crate::filters::Filters::stub(&dir))?;
        eprintln!("mark_spam_verdict took {:?}",start.elapsed());
        worker.join().unwrap()?;
        assert_eq!(std::fs::read_to_string(dir.join("calls"))?.lines().count(), 1);
        assert_eq!(s.to_train(0, 10)?, [(id, false, Some(true))]);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn training_failure_retains_verdict_and_backs_off() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (mut s, dir) = temp_store("training-failure");
        let f = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        add(&mut s, f, 1, &msg(1, "spam"), SEEN);
        let id = s.ids_for_uids(f, &[1])?[0];
        let filters = crate::filters::Filters::stub(&dir);
        assert!(s.mark_spam_verdict(id, true, &filters)?);
        assert_eq!(s.filtered(id)?.unwrap().0.as_deref(), Some("S"));
        assert!(s.to_train(0, 10)?.is_empty());
        s.db.execute("UPDATE spam_training SET retry_at=0,claimed=unixepoch()-3601", [])?;
        assert_eq!(s.to_train(0, 10)?, [(id,true,None)]);
        std::fs::write(dir.join("stub"), "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(dir.join("stub"), std::fs::Permissions::from_mode(0o700))?;
        assert!(!s.train_message(id,true,&filters)?);
        s.record_spam_verdict(id,false)?;
        assert_eq!(s.to_train(0,10)?, [(id,false,Some(true))]);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn correcting_spam_clears_the_verdict_and_preserves_virus_findings() {
        let (mut s, dir) = temp_store("not-spam");
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let cfg = crate::config::Config::load_for_setup(&paths.config_file).unwrap();
        let filters = crate::filters::Filters::detect(&cfg, &paths);
        let folder = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        add(&mut s, folder, 1, &msg(1, "correct me"), SEEN);
        let id = s.ids_for_uids(folder, &[1]).unwrap()[0];
        s.save_filtered(id, Some(("S", 1.0)), Some("fixture")).unwrap();
        s.mark_spam_verdict(id, false, &filters).unwrap();
        s.mark_spam_verdict(id, false, &filters).unwrap();
        assert_eq!(s.filtered(id).unwrap(), Some((Some("H".into()), None, Some("fixture".into()))));
        assert!(s.search("is:spam", None, 10).unwrap().is_empty());
        s.mark_spam_verdict(id, true, &filters).unwrap();
        let junk = s.upsert_folder("a", "Spam", Some("/"), Some("junk"), true).unwrap();
        add(&mut s, junk, 2, &msg(1, "correct me"), SEEN);
        let copy = s.ids_for_uids(junk, &[2]).unwrap()[0];
        s.save_filtered(copy, Some(("H", 0.0)), None).unwrap();
        assert_eq!(s.filtered(copy).unwrap().unwrap().0.as_deref(), Some("S"));
        let pending = s.to_train(i64::MAX, 10).unwrap();
        if filters.can_train() {
            assert!(pending.is_empty());
        } else {
            assert!(pending.iter().any(|&(msg, spam, _)| msg == copy && spam));
        }
        s.mark_spam_verdict(copy, false, &filters).unwrap();
        s.save_filtered(id, Some(("S", 1.0)), None).unwrap();
        assert!(s.search("is:spam", None, 10).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cached_authentication_is_refreshed_once_on_access() -> Result<()> {
        let (store, dir) = temp_store("auth-refresh");
        let folder = store.upsert_folder("a", "INBOX", Some("/"), None, true)?;
        store.insert_headers(folder, &[parse_header(1, &msg(1, "test"), None, 10, 0)])?;
        let id = store.ids_for_uids(folder, &[1])?[0];
        store.save_checks(id, &Default::default())?;
        let cfg = toml::from_str("")?;
        for version in [0, 1] {
            store.db.execute("UPDATE checks SET auth_version=?1, level=0", [version])?;
            let report = crate::checks::cached(&store, &cfg, id, || Ok(crate::checks::Report { level: 2, ..Default::default() }))?;
            assert_eq!(report.unwrap().level, 2);
            crate::checks::cached(&store, &cfg, id, || panic!("should reuse the refreshed report"))?;
            assert_eq!(store.load_checks(id)?.unwrap().level, 2);
        }
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn pending_checks_follow_body_state_verdicts_and_deletion() -> Result<()> {
        let (mut s, dir) = temp_store("pending-checks");
        let folder = s.upsert_folder("a", "INBOX", Some("/"), None, true)?;
        let ids = |s: &Store, limit| -> Result<Vec<i64>> {
            Ok(s.unchecked(limit)?.into_iter().map(|(id, _, _)| id).collect())
        };
        let mut messages = Vec::new();
        for uid in 1..=3 {
            let raw = msg(uid, "test");
            s.insert_headers(folder, &[parse_header(uid, &raw, None, 10, 0)])?;
            messages.push(s.ids_for_uids(folder, &[uid])?[0]);
        }
        let (one, two, three) = (messages[0], messages[1], messages[2]);
        assert!(ids(&s, 10)?.is_empty());
        s.store_body(folder, 1, &msg(1, "test"))?;
        s.store_partial(folder, 2, &msg(2, "test"))?;
        s.db.execute("UPDATE messages SET date=200 WHERE id=?1", [one])?;
        s.db.execute("UPDATE messages SET date=300 WHERE id=?1", [two])?;
        assert_eq!(ids(&s, 1)?, vec![two]);
        s.save_checks(two, &Default::default())?;
        s.store_body(folder, 2, &msg(2, "test"))?;
        assert_eq!(ids(&s, 10)?, vec![one]);
        // Upgrade a pre-queue index containing cached, checked, and header-only mail.
        s.db.execute_batch("DROP TRIGGER pending_checks_insert; DROP TRIGGER pending_checks_change;
            DROP TRIGGER pending_checks_done; DROP TRIGGER pending_checks_invalidate;
            DROP TABLE pending_checks; DELETE FROM migrations WHERE name='seed-pending-checks'")?;
        initialize_schema(&mut s.db)?;
        assert_eq!(ids(&s, 10)?, vec![one]);
        s.save_filtered(two, Some(("H", 0.01)), None)?;
        initialize_schema(&mut s.db)?;
        assert_eq!(ids(&s, 10)?, vec![two, one]);
        s.db.execute("UPDATE messages SET body_state=0 WHERE id=?1", [two])?;
        s.save_checks(one, &Default::default())?;
        s.save_checks(one, &Default::default())?;
        assert!(ids(&s, 10)?.is_empty());
        s.store_body(folder, 3, &msg(3, "test"))?;
        assert_eq!(ids(&s, 10)?, vec![three]);
        s.db.execute("DELETE FROM folders WHERE id=?1", [folder])?;
        assert_eq!(s.db.query_row("SELECT count(*) FROM pending_checks", [], |r| r.get::<_, i64>(0))?, 0);
        drop(s);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn graph_refreshes_old_authentication_once_on_open() -> Result<()> {
        use crate::checks::{self, Trust};
        let mut cfg: crate::config::Config = toml::from_str(r#"
            [[account]]
            name = "a"
            [[account.identity]]
            address = "me@example.org"
            [account.graph]
            receive = true
            [account.auth]
            method = "oauth2"
            provider = "microsoft"
        "#)?;
        let (mut s, dir) = temp_store("graph-checks");
        let f = s.upsert_folder("a", "INBOX", Some("/"), None, true)?;
        let raw = b"Authentication-Results: mx.microsoft.com 1; spf=pass smtp.mailfrom=ledger.example;\r\n dkim=pass header.d=ledger.example;dmarc=pass action=none header.from=ledger.example;compauth=pass reason=100\r\nFrom: Alice <a@ledger.example>\r\nSubject: test\r\n\r\nhi";
        add(&mut s, f, 5, raw, SEEN);
        let id = s.ids_for_uids(f, &[5])?[0];
        s.db.execute("INSERT INTO checks(message,level,findings) VALUES (?1,0,'')", [id])?;
        assert_eq!(checks::trust_for(&cfg.accounts[0]), Trust::Exchange);
        let report = checks::get(&s, &cfg, &Default::default(), id, raw)?;
        assert!(report.findings.iter().any(|f| f.text.contains("DMARC pass for ledger.example")));
        assert_eq!(checks::cached(&s, &cfg, id, || panic!("unexpected refresh"))?, Some(report));
        cfg.accounts[0].trusted_auth = Some("mx.example.org".into());
        assert_eq!(checks::trust_for(&cfg.accounts[0]), Trust::Server("mx.example.org".into()));
        drop(s);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn check_results_are_stored_and_reused() {
        let (mut s, dir) = temp_store("checks");
        let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
        let raw = msg(5, "x");
        add(&mut s, f, 5, &raw, SEEN);
        let id = s.ids_for_uids(f, &[5]).unwrap()[0];
        assert!(s.load_checks(id).unwrap().is_none());
        let r = crate::checks::Report { level: 2, new_sender: true, findings: vec![crate::checks::finding(2, "The name says paypal".into()), crate::checks::finding(0, "verified".into())] };
        s.save_checks(id, &r).unwrap();
        assert_eq!(s.load_checks(id).unwrap(), Some(r));
        assert_eq!(s.list(&[f]).unwrap()[0].check, 2);
        // A report saved before findings carried their kind still offers Not Spam.
        let old = "2\tThe spam filter thinks this is spam (bogofilter, 0.99)\n1\tYour mail server couldn't confirm this email really came from example.org";
        s.db.execute("UPDATE checks SET findings=? WHERE message=?", params![old, id]).unwrap();
        let mut cached = s.load_checks(id).unwrap().unwrap();
        assert_eq!(cached.findings[0], crate::filters::spam_finding(Some(0.99)));
        assert_eq!(cached.findings[1].text, "Your mail server couldn't verify the sender domain example.org");
        cached.findings[0].text = "Changed display text".into();
        s.save_checks(id, &cached).unwrap();
        assert_eq!(s.load_checks(id).unwrap(), Some(cached));
        // A changed filter verdict invalidates the cached report.
        s.save_filtered(id, Some(("S", 0.99)), None).unwrap();
        assert!(s.load_checks(id).unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Recover an interrupted rebuild by relinking cached bytes and dropping obsolete duplicates.
    #[test]
    fn interrupted_rebuild_heals_on_scan() {
        let (mut s, dir) = temp_store("heal");
        let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
        let (r5, r6) = (msg(5, "five"), msg(6, "six"));
        add(&mut s, f, 5, &r5, SEEN);
        add(&mut s, f, 6, &r6, SEEN);
        drop(s);
        std::fs::remove_file(dir.join("thurn.db")).unwrap();
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let s = Store::open(&paths).unwrap();
        let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
        // Simulate a crash after header sync but before linking cached bodies.
        s.insert_headers(f, &[parse_header(5, &r5, Some(1), r5.len() as u32, SEEN), parse_header(6, &r6, Some(2), r6.len() as u32, SEEN)])
            .unwrap();
        s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
        let id6 = s.ids_for_uids(f, &[6]).unwrap()[0];
        s.store_body(f, 6, &r6).unwrap();
        let files = |d: &std::path::Path| std::fs::read_dir(d.join("cur")).map(|r| r.count()).unwrap_or(0) + std::fs::read_dir(d.join("new")).map(|r| r.count()).unwrap_or(0);
        let fdir = s.dir(f).unwrap();
        assert_eq!(files(&fdir), 3, "two old files + one new download");
        let c = s.scan("a").unwrap();
        let up = s.uploads("a").unwrap().len();
        assert!(c.warnings.is_empty() && c.deleted.is_empty() && up == 0, "{:?} deleted {:?} uploads {up}", c.warnings, c.deleted);
        assert_eq!(files(&fdir), 2, "the stale duplicate of 6 is gone");
        assert!(s.list(&[f]).unwrap().iter().all(|r| r.has_body), "5 is linked again");
        let _ = id6;
        let _ = std::fs::remove_dir_all(dir);
    }
}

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
