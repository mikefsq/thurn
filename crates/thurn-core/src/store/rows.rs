use super::*;

impl Store {
    pub(super) fn read_row(&self, r: &rusqlite::Row) -> rusqlite::Result<Row> {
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
        use crate::model::mail::SentAction::{Forward, Reply};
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
            vip: r.get(22)?,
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
}

impl Store {
    pub fn row(&self, id: i64) -> Result<Option<Row>> {
        Ok(self.db.prepare_cached(&format!("{} WHERE m.id = ?1", Self::ROW_SELECT))?
            .query_row([id], |r| self.read_row(r)).optional()?)
    }

    pub(super) const ROW_SELECT: &str = concat!(row_select!(), " FROM messages m JOIN folders f ON f.id = m.folder_id");
}

impl Store {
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
            out.sort_by_key(|a| std::cmp::Reverse(a.date));
        }
        Ok(out)
    }

    /// Search with the query language in `search` (words, phrases, from:,
    /// is:unread, has:attachment, in:, after: …). Newest first.
    pub fn search(&self, query: &str, folders: Option<&[i64]>, limit: usize) -> Result<Vec<Row>> {
        self.search_in(query, folders, None, limit)
    }

    /// Like `search`, restricted to these message ids (server search results)
    /// and ignoring only the plain words the server already matched.
    pub fn search_in(&self, query: &str, folders: Option<&[i64]>, ids: Option<&[i64]>, limit: usize) -> Result<Vec<Row>> {
        let mut q = crate::search::parse(query)?;
        if ids.is_some() {
            q.accept_server_text();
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

#[cfg(test)]
mod tests;

/// Metadata only. The reader resolves actual MIME parts and authorizes access.
pub struct AttachmentSummary {
    pub name: String,
    pub size: usize,
    pub on_server: bool,
    pub scan: Option<Option<String>>,
}

impl Store {
    pub fn attachment_summaries(&self, id: i64) -> Result<Vec<AttachmentSummary>> {
        let mut stmt = self.db.prepare_cached("SELECT a.name, a.size, a.on_server, v.digest IS NOT NULL, v.signature
            FROM attachments a JOIN messages m ON m.id=a.message
            LEFT JOIN malware_scans v ON v.digest=m.sha256 WHERE a.message=?1 ORDER BY a.rowid")?;
        Ok(stmt.query_map([id], |r| Ok(AttachmentSummary {
            name: r.get(0)?, size: r.get::<_,i64>(1)?.max(0) as usize, on_server: r.get(2)?,
            scan: if r.get(3)? { Some(r.get(4)?) } else { None },
        }))?.collect::<rusqlite::Result<_>>()?)
    }
}
