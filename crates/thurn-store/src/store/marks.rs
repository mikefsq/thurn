//! Local annotations follow a message between folders of the same account.
//! Only the ordinary flagged bit is sent to the mail server.
use super::{Priority, Row, Store};
pub use crate::model::mail::FlagColor;
use anyhow::Result;
use rusqlite::params;

#[derive(Clone, Copy, Debug)]
pub enum Mark {
    Flag(Option<FlagColor>),
    Priority(Option<Priority>),
}

impl Mark {
    fn fields(self) -> (&'static str, Option<rusqlite::types::Value>, &'static str) {
        match self {
            Mark::Flag(color) => (
                "color",
                color.map(|c| rusqlite::types::Value::from(c.name().to_owned())),
                "row",
            ),
            Mark::Priority(priority) => {
                ("priority", priority.map(|p| (p as i8).into()), "priority")
            }
        }
    }
}

// The key has no SQLite affinity. Integer row IDs (missing Message-ID) are
// distinct from text Message-IDs, including those containing only digits.
pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS message_marks (
    account TEXT NOT NULL, message_key NOT NULL,
    color TEXT, priority INTEGER CHECK(priority BETWEEN -1 AND 1),
    PRIMARY KEY(account, message_key)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS clear_id_marks AFTER DELETE ON messages
    WHEN old.message_id IS NULL OR old.message_id=''
    BEGIN DELETE FROM message_marks WHERE message_key=old.id AND account=(
        SELECT account FROM folders WHERE id=old.folder_id); END;";

impl Store {
    /// Count flags, including read mail. Local colors can outlive the server flag.
    pub fn flag_counts(&self, folders: &[i64]) -> Result<[i64; FlagColor::ALL.len()]> {
        let mut counts = [0; FlagColor::ALL.len()];
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT {}, count(*) FROM messages m JOIN folders f ON f.id=m.folder_id
             WHERE m.flags & 4 != 0 AND m.folder_id IN (SELECT value FROM json_each(?1))
             GROUP BY 1",
            super::FLAG_COLOR_SQL
        ))?;
        let mut rows = stmt.query([serde_json::to_string(folders)?])?;
        while let Some(row) = rows.next()? {
            let color = FlagColor::named(&row.get::<_, String>(0)?).unwrap_or_default();
            counts[color as usize] += row.get::<_, i64>(1)?;
        }
        Ok(counts)
    }

    /// Save only the local part of a flag or priority edit. Keep the original
    /// priority intact, even when the user explicitly chooses Normal.
    pub fn set_mark(&self, rows: &[Row], edit: Mark) -> Result<()> {
        let (column, value, change) = edit.fields();
        self.transaction(|s| {
            let mut origin = s.db.prepare_cached(
                "SELECT f.account FROM messages m JOIN folders f ON f.id=m.folder_id
                 WHERE m.id=?1 AND m.folder_id=?2 AND m.message_id IS ?3"
            )?;
            let mut update = s.db.prepare_cached(&format!(
                "INSERT INTO message_marks(account,message_key,{column}) VALUES(?1,?2,?3)
                 ON CONFLICT(account,message_key) DO UPDATE SET {column}=?3 WHERE {column} IS NOT ?3"
            ))?;
            let mut clear = s.db.prepare_cached(&format!(
                "UPDATE message_marks SET {column}=NULL WHERE account=?1 AND message_key=?2 AND {column} IS NOT NULL"
            ))?;
            let mut notify = s.db.prepare_cached(
                "INSERT INTO changes(message,kind) SELECT m.id,?3 FROM messages m
                 JOIN folders f ON f.id=m.folder_id WHERE m.message_id=?1 AND f.account=?2"
            )?;
            for row in rows {
                let account: String = origin.query_row(params![row.id, row.folder_id, row.message_id], |r| r.get(0))?;
                let message_id = row.message_id.as_deref().filter(|id| !id.is_empty());
                let key: &dyn rusqlite::ToSql = match &message_id {
                    Some(id) => id,
                    None => &row.id,
                };
                if let Some(value) = &value {
                    if update.execute(params![account, key, value])? == 0 { continue; }
                } else {
                    if clear.execute(params![account, key])? == 0 { continue; }
                    s.db.prepare_cached(
                        "DELETE FROM message_marks WHERE account=?1 AND message_key=?2 AND color IS NULL AND priority IS NULL"
                    )?.execute(params![account, key])?;
                }
                if let Some(id) = message_id {
                    notify.execute(params![id, account, change])?;
                } else {
                    s.db.prepare_cached("INSERT INTO changes(message,kind) VALUES(?1,?2)")?
                        .execute(params![row.id, change])?;
                }
            }
            Ok(())
        })
    }
}

/// Only text Message-IDs travel between devices. A numeric SQLite fallback
/// can refer to an entirely different message on another machine.
pub struct PortableMark {
    pub message: String,
    pub color: Option<String>,
    pub priority: Option<i8>,
}

impl Store {
    pub fn portable_marks(&self, account: &str) -> Result<Vec<PortableMark>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT message_key,color,priority FROM message_marks
             WHERE account=?1 AND typeof(message_key)='text' AND message_key<>''",
        )?;
        Ok(stmt
            .query_map([account], |r| {
                Ok(PortableMark {
                    message: r.get(0)?,
                    color: r.get(1)?,
                    priority: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The message may arrive after its annotations. Never change server flags.
    pub fn restore_mark(&self, account: &str, id: &str, mark: Mark) -> Result<()> {
        anyhow::ensure!(!id.is_empty(), "Missing Message-ID");
        let (field, value, kind) = mark.fields();
        self.transaction(|s| {
            s.db.execute(&format!(
                "INSERT INTO message_marks(account,message_key,{field}) VALUES(?1,?2,?3)
                 ON CONFLICT(account,message_key) DO UPDATE SET {field}=?3"),
                params![account,id,value])?;
            s.db.execute("DELETE FROM message_marks WHERE account=?1 AND message_key=?2 AND color IS NULL AND priority IS NULL",params![account,id])?;
            s.db.execute("INSERT INTO changes(message,kind) SELECT m.id,?3 FROM messages m
                JOIN folders f ON f.id=m.folder_id WHERE m.message_id=?1 AND f.account=?2",
                params![id,account,kind])?;
            Ok(())
        })
    }

    pub fn private_mail_lists(&self) -> Result<[Vec<String>; 3]> {
        let read = |sql: &str| -> Result<Vec<String>> {
            Ok(self
                .db
                .prepare(sql)?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        };
        Ok([
            read("SELECT address FROM vip_senders")?,
            read("SELECT address FROM blocked")?,
            read("SELECT message_id FROM muted")?,
        ])
    }
}

#[cfg(test)]
mod tests;
