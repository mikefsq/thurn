use super::*;

impl Store {
    /// Count retries even during backoff. Exhausted partials retain their readable copy.
    pub(crate) fn body_count(&self, folder: i64, since: Option<i64>, max_size: u64, partial: bool) -> Result<usize> {
        let sql = if partial {
            concat!("SELECT count(*) ", body_window!(partial), " AND coalesce(r.attempts,0)<?4")
        } else {
            concat!("SELECT count(*) FROM messages m WHERE ", body_window!(missing))
        };
        let mut stmt = self.db.prepare_cached(sql)?;
        let values = [folder, since.unwrap_or(i64::MIN), max_size as i64, MAX_BODY_ATTEMPTS];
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
        let values = [folder, since.unwrap_or(i64::MIN), max_size as i64, limit as i64, MAX_BODY_ATTEMPTS];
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

    /// Only schedule future retries for work the downloader will select.
    /// Due rows belong to downloads_due, not the timer for deferred downloads.
    pub(crate) fn body_retry_status(&self, folder: i64, since: Option<i64>, max_size: u64, include_partial: bool) -> Result<(Option<i64>, i64)> {
        Ok(self.db.query_row("SELECT min(r.retry_at), count(*) FROM jmap_body_retries r
            CROSS JOIN messages m ON m.id=r.message
            WHERE m.folder_id=?1 AND m.received>=?2 AND m.size<=?3 AND r.retry_at>unixepoch()
              AND (m.body_state=0 OR (?4 AND m.body_state=3 AND r.attempts<?5))",
            params![folder, since.unwrap_or(i64::MIN), max_size as i64, include_partial, MAX_BODY_ATTEMPTS],
            |row| Ok((row.get(0)?, row.get(1)?)))?)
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

    pub(super) fn store_message(&self, folder: i64, uid: u32, raw: &[u8], partial: bool) -> Result<()> {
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

    pub(super) fn index_body(&self, id: i64, raw: &[u8]) -> Result<()> {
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
        self.db.prepare_cached("INSERT INTO message_snippets(message,excerpt) VALUES (?1,?2)
            ON CONFLICT(message) DO UPDATE SET excerpt=excluded.excerpt WHERE excerpt != excluded.excerpt")?
            .execute(params![id, thurn_render::preview_excerpt(&body)])?;
        self.db.prepare_cached("INSERT OR REPLACE INTO fts_body(rowid, body) VALUES (?1, ?2)")?
            .execute(params![id, body])?;
        Ok(())
    }
}

impl Store {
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

    pub(super) fn read_cached_body(&self, id: i64, include_partial: bool, cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<Option<(Vec<u8>, String)>> {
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
}

#[cfg(test)]
mod tests;
