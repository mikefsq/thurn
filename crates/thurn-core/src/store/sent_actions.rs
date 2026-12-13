//! Local links between originals and sent copies. Neither side depends on a folder UID.
use super::{Row, Store};
use crate::compose::{MessageOrigin, SentAction};
use anyhow::Result;
use mail_parser::MessageParser;
use rusqlite::{Connection, OptionalExtension, params};
use std::io::{BufRead, BufReader, Read};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sent_actions (
    sent_account TEXT NOT NULL, sent_id TEXT NOT NULL,
    source_account TEXT NOT NULL, source_id TEXT NOT NULL, kind INTEGER NOT NULL CHECK(kind IN (1,2)),
    recorded INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(sent_account,sent_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS sent_actions_by_original ON sent_actions(source_account,source_id,kind);
CREATE TRIGGER IF NOT EXISTS sent_action_insert AFTER INSERT ON sent_actions BEGIN
    INSERT INTO changes(message) SELECT m.id FROM messages m JOIN folders f ON f.id=m.folder_id
        WHERE m.message_id=new.source_id AND f.account=new.source_account;
END;
CREATE TRIGGER IF NOT EXISTS sent_action_update AFTER UPDATE ON sent_actions BEGIN
    INSERT INTO changes(message) SELECT m.id FROM messages m JOIN folders f ON f.id=m.folder_id
        WHERE (m.message_id=old.source_id AND f.account=old.source_account)
           OR (m.message_id=new.source_id AND f.account=new.source_account);
END;
CREATE TRIGGER IF NOT EXISTS sent_action_delete AFTER DELETE ON sent_actions BEGIN
    INSERT INTO changes(message) SELECT m.id FROM messages m JOIN folders f ON f.id=m.folder_id
        WHERE m.message_id=old.source_id AND f.account=old.source_account;
END;
CREATE TABLE IF NOT EXISTS sent_header_progress (
    folder INTEGER PRIMARY KEY REFERENCES folders(id) ON DELETE CASCADE, uid INTEGER NOT NULL
);";

pub(super) fn direct_parent(msg: &mail_parser::Message<'_>) -> Option<String> {
    let ids = msg.in_reply_to().as_text_list()?;
    match ids {
        [id] if !id.is_empty() => Some(id.to_string()),
        _ => None,
    }
}

/// The direct-parent header establishes the link. Only the outermost prefix
/// describes this action: "Re: Fwd: ..." is a reply to a forward.
fn inferred_action(subject: &str) -> SentAction {
    if let Some((prefix, _)) = subject.trim_start().split_once(':')
        && ["fwd", "fw", "wg", "tr"].iter().any(|p| prefix.trim_end().eq_ignore_ascii_case(p))
    {
        SentAction::Forward
    } else {
        SentAction::Reply
    }
}

/// Runs once in the schema upgrade transaction. Visit known links by Message-ID
/// so existing accounts need neither a Maildir rescan nor another download.
pub(super) fn upgrade_legacy_index(db: &Connection) -> Result<()> {
    db.execute_batch("ALTER TABLE sent_actions ADD COLUMN recorded INTEGER NOT NULL DEFAULT 0")?;
    // Older imports only linked same-account replies. Preserve explicit links and recognize
    // legacy generated IDs by their 32 lowercase hex digits before the @.
    db.execute(
        "UPDATE sent_actions SET recorded=1 WHERE kind=2 OR source_account!=sent_account
                OR (instr(sent_id,'@')=33 AND substr(sent_id,1,32) NOT GLOB '*[^0-9a-f]*')",
        [],
    )?;
    let mut find = db.prepare(
        "SELECT a.sent_account,a.sent_id,
        (SELECT m.subject FROM messages m JOIN folders f ON f.id=m.folder_id
         WHERE m.message_id=a.sent_id AND f.account=a.sent_account AND f.special IS NOT 'drafts'
         ORDER BY (f.special IS 'sent') DESC,m.id LIMIT 1)
        FROM sent_actions a WHERE a.recorded=0",
    )?;
    let mut forwards = Vec::new();
    let mut rows = find.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, Option<String>>(2)?.is_some_and(|s| inferred_action(&s) == SentAction::Forward) {
            forwards.push((row.get::<_, String>(0)?, row.get::<_, String>(1)?));
        }
    }
    let mut update = db.prepare("UPDATE sent_actions SET kind=2 WHERE sent_account=?1 AND sent_id=?2")?;
    for (account, sent) in forwards {
        update.execute(params![account, sent])?;
    }
    Ok(())
}

pub(super) fn index_sent_header(db: &Connection, account: &str, sent: Option<&str>, parent: Option<&str>, subject: &str) -> Result<()> {
    if let (Some(sent), Some(parent)) = (sent, parent)
        && !sent.is_empty()
        && sent != parent
    {
        db.prepare_cached(
            "INSERT INTO sent_actions(sent_account,sent_id,source_account,source_id,kind) VALUES(?1,?2,?1,?3,?4)
             ON CONFLICT(sent_account,sent_id) DO UPDATE SET kind=excluded.kind
             WHERE recorded=0 AND source_account=excluded.source_account AND source_id=excluded.source_id AND kind!=excluded.kind",
        )?
        .execute(params![account, sent, parent, inferred_action(subject) as u8])?;
    }
    Ok(())
}

impl Store {
    pub(crate) fn record_sent_action(&self, origin: &MessageOrigin, account: &str, sent: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO sent_actions(sent_account,sent_id,source_account,source_id,kind,recorded) VALUES(?1,?2,?3,?4,?5,1)
            ON CONFLICT(sent_account,sent_id) DO UPDATE SET source_account=excluded.source_account,
            source_id=excluded.source_id,kind=excluded.kind,recorded=1 WHERE (source_account,source_id,kind,recorded) != (?3,?4,?5,1)",
            params![account, sent, origin.account, origin.message_id, origin.action as u8],
        )?;
        Ok(())
    }

    /// Prefer the Sent copy when several folders contain the same outgoing message.
    pub fn sent_copies(&self, original: i64, action: SentAction) -> Result<Vec<Row>> {
        let mut q = self.db.prepare_cached(
            "SELECT (SELECT m.id FROM messages m JOIN folders f ON f.id=m.folder_id
            WHERE m.message_id=a.sent_id AND f.account=a.sent_account AND f.special IS NOT 'drafts'
            ORDER BY (f.special IS 'sent') DESC, m.body_state=1 DESC, m.id LIMIT 1)
            FROM messages o JOIN folders src ON src.id=o.folder_id JOIN sent_actions a
            ON a.source_account=src.account AND a.source_id=o.message_id WHERE o.id=?1 AND a.kind=?2",
        )?;
        let mut rows = Vec::new();
        for id in q.query_map(params![original, action as u8], |r| r.get::<_, Option<i64>>(0))? {
            if let Some(id) = id?
                && let Some(row) = self.row(id)?
            {
                rows.push(row);
            }
        }
        rows.sort_by_key(|r| std::cmp::Reverse((r.date, r.id)));
        Ok(rows)
    }

    /// Recover direct parents from old local Sent headers in small resumable batches.
    /// The old 'refs' column includes ancestors, so it only selects candidates.
    pub fn start_sent_header_backfill(accounts: Vec<String>, paths: crate::Paths, dirty: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let result = Store::open(&paths).and_then(|store| {
                for account in accounts {
                    if let Some((folder, _)) = store.special_folder(&account, "sent")? {
                        loop {
                            match store.backfill_sent_headers(folder) {
                                Ok(0) => break,
                                Ok(_) => dirty.store(true, std::sync::atomic::Ordering::Relaxed),
                                Err(e) => {
                                    log::warn!(account = account.as_str(); "Sent header index: {e:#}");
                                    break;
                                }
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                }
                Ok(())
            });
            if let Err(e) = result {
                log::warn!("Sent header index: {e:#}");
            }
        });
    }

    pub(super) fn backfill_sent_headers(&self, folder: i64) -> Result<usize> {
        let high = self.max_uid(folder)?;
        let cursor = self
            .db
            .query_row("SELECT uid FROM sent_header_progress WHERE folder=?1", [folder], |r| r.get::<_, u32>(0))
            .optional()?
            .unwrap_or(0);
        if cursor >= high {
            return Ok(0);
        }
        let dir = self.dir(folder)?;
        let candidates = self
            .db
            .prepare_cached(
                "SELECT uid,file,message_id FROM messages WHERE folder_id=?1
            AND uid>?2 AND uid<=?3
            AND file IS NOT NULL AND refs!='' AND message_id IS NOT NULL ORDER BY uid LIMIT 128",
            )?
            .query_map(params![folder, cursor, high], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let last = if candidates.len() == 128 { candidates[127].0 } else { high };
        let mut links = Vec::new();
        for (_, file, sent) in &candidates {
            let input = match std::fs::File::open(dir.join(file)) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let mut input = BufReader::new(input).take(256 * 1024);
            let mut header = Vec::new();
            loop {
                let start = header.len();
                if input.read_until(b'\n', &mut header)? == 0 {
                    break;
                }
                if matches!(&header[start..], b"\r\n" | b"\n") {
                    if let Some(msg) = MessageParser::default().parse_headers(&header)
                        && msg.message_id() == Some(sent)
                        && let Some(parent) = direct_parent(&msg)
                    {
                        links.push((sent, parent, msg.subject().unwrap_or_default().to_owned()));
                    }
                    break;
                }
            }
        }
        self.transaction(|s| {
            let account: Option<String> =
                s.db.query_row("SELECT account FROM folders WHERE id=?1 AND special='sent'", [folder], |r| r.get(0)).optional()?;
            if let Some(account) = account {
                for (sent, parent, subject) in links {
                    index_sent_header(&s.db, &account, Some(sent), Some(&parent), &subject)?;
                }
                s.db.execute(
                    "INSERT INTO sent_header_progress VALUES(?1,?2) ON CONFLICT(folder) DO UPDATE SET uid=max(uid,excluded.uid)",
                    params![folder, last],
                )?;
            }
            Ok(())
        })?;
        Ok(candidates.len())
    }
}
