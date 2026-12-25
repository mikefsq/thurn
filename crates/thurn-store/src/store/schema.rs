#[cfg(test)]
mod tests;

use super::*;

/// The first supported database format. Only empty databases start at version zero.
pub(super) const SCHEMA_VERSION: i64 = 7;
// Bump for additive changes to the schema or data migrations within this version.
pub(super) const SCHEMA_REVISION: i64 = 13;

pub(super) const SCHEMA: &str = "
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
CREATE TABLE IF NOT EXISTS graph_message_properties (
    folder_id INTEGER NOT NULL,
    uid INTEGER NOT NULL,
    version TEXT NOT NULL,
    properties TEXT NOT NULL,
    PRIMARY KEY (folder_id, uid),
    FOREIGN KEY (folder_id, uid) REFERENCES remote_ids(folder_id, uid) ON DELETE CASCADE
) WITHOUT ROWID;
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
CREATE TABLE IF NOT EXISTS vip_senders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    address TEXT NOT NULL UNIQUE COLLATE NOCASE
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
CREATE TABLE IF NOT EXISTS message_snippets (
    message INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    excerpt TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS snippet_evicted AFTER UPDATE OF body_state,file ON messages
WHEN new.body_state NOT IN (1,3) OR new.file IS NULL BEGIN
    DELETE FROM message_snippets WHERE message=old.id;
END;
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

pub(super) fn check_schema(db: &Connection, allow_empty: bool) -> Result<i64> {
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
pub(super) fn schema_current(db: &Connection) -> Result<bool> {
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='meta')", [], |r| r.get::<_, bool>(0))? {
        return Ok(false);
    }
    // Also invalidate after DDL by an older binary or an external repair.
    Ok(db.query_row("SELECT value FROM meta WHERE key='schema_revision'", [], |r| r.get::<_, String>(0)).optional()?
        == Some(format!("{SCHEMA_REVISION}:{}", db.pragma_query_value(None, "schema_version", |r| r.get::<_, i64>(0))?)))
}

pub fn initialize_schema(db: &mut Connection) -> Result<()> {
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
    let cookie: i64 = tx.pragma_query_value(None, "schema_version", |r| r.get(0))?;
    tx.execute("INSERT OR REPLACE INTO meta(key,value) VALUES('schema_revision',?1)", [format!("{SCHEMA_REVISION}:{cookie}")])?;
    if version == 0 {
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

/// Apply additions and data fixes for earlier builds of schema 7.
pub(super) fn update_schema(db: &Connection) -> Result<()> {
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
    db.execute_batch("CREATE INDEX IF NOT EXISTS messages_flagged ON messages (folder_id) WHERE flags & 4 != 0")?;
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
    once("task-index-v1", "INSERT OR IGNORE INTO pending_event_index SELECT event_id FROM event_components WHERE kind='VTODO';
        DELETE FROM event_components WHERE event_id IN (SELECT event_id FROM pending_event_index)")?;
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
    for (column, definition) in [("details", "TEXT NOT NULL DEFAULT '{}'"), ("visible", "INTEGER NOT NULL DEFAULT 1"), ("sync_enabled", "INTEGER NOT NULL DEFAULT 1")] {
        if !has("calendars", column)? {
            db.execute_batch(&format!("ALTER TABLE calendars ADD COLUMN {column} {definition}"))?;
        }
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
    db.execute_batch(include_str!("sync_work.sql"))?;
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
    db.execute_batch(contact_index::SCHEMA)?;
    db.execute_batch(outbox::SCHEMA)?;
    if !has("outbox", "retry_at")? {
        db.execute_batch("ALTER TABLE outbox ADD COLUMN retry_at INTEGER NOT NULL DEFAULT 0")?;
    }
    // Persistent triggers cover writes from every client, including imports
    // and CLI changes. Rollback also rolls back the corresponding counters.
    for (table, area, condition) in [
        ("message_marks", "annotations", "1"),
        ("vip_senders", "annotations", "1"),
        ("blocked", "annotations", "1"),
        ("muted", "annotations", "1"),
        ("books", "contacts", "r.account='#local-pim'"),
        ("cards", "contacts", "EXISTS(SELECT 1 FROM books WHERE id=r.book AND account='#local-pim')"),
        ("calendars", "collections", "1"),
        ("events", "tasks", "instr(upper(r.data),'BEGIN:VTODO')>0"),
        ("task_bindings", "tasks", "1"),
        ("account_state", "mail", "r.key='mail.preferences.v1'"),
        ("account_state", "tasks", "r.key GLOB 'task.workflow.v1.*' OR r.key IN ('tasks.definitions.v1','tasks.window.v1')"),
    ] {
        for op in ["INSERT","UPDATE","DELETE"] {
            let test=match op {
                "INSERT"=>condition.replace("r.","NEW."),
                "DELETE"=>condition.replace("r.","OLD."),
                _=>{
                    // A provider refresh often writes the same row or only updates
                    // its ETag, CTag or sync token. Those writes cannot change a snapshot.
                    let columns: &[&str]=match table {
                        "calendars"=>&["id","account","url","name","color","readonly","delegated","components","details","visible","sync_enabled"],
                        "account_state"=>&["account","key","value"],
                        "events"=>&["calendar","url","data"],
                        "cards"=>&["book","url","data"],
                        "books"=>&["id","account","url","name"],
                        "task_bindings"=>&["list_id","address","uid","task_id","account"],
                        _=>&[],
                    };
                    let changed=columns.iter().map(|c|format!("OLD.{c} IS NOT NEW.{c}")).collect::<Vec<_>>().join(" OR ");
                    let relevant=format!("({}) OR ({})",condition.replace("r.","NEW."),condition.replace("r.","OLD."));
                    if changed.is_empty(){ relevant }else{format!("({changed}) AND ({relevant})")}
                },
            };
            db.execute_batch(&format!(
                "DROP TRIGGER IF EXISTS private_{area}_{table}_{op};
                 CREATE TRIGGER private_{area}_{table}_{op} AFTER {op} ON {table}
                 WHEN {test} BEGIN
                     INSERT INTO meta(key,value) VALUES('private.revision.{area}',1)
                     ON CONFLICT(key) DO UPDATE SET value=value+1;
                 END;"
            ))?;
        }
    }
    Ok(())
}
