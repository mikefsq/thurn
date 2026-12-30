use super::*;

impl Store {
    /// Exchange draft edits and changed envelope fields retain their message ID.
    pub fn refresh_graph_headers(&self, folder: i64, headers: &[Header]) -> Result<()> {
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
                        added.push((id, h.uid, h.message_id.clone()));
                    }
                }
            }
            // Every row write opens a statement savepoint, which flushes FTS5's pending terms.
            // Indexing after the rows lets the whole batch share one index segment.
            for (id, _, _) in &added {
                index_headers(&self.db, *id, &attachment_names(&self.db, *id)?, true)?;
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
    pub(super) fn adopt(&self, folder: i64, id: i64, uid: u32, pending: i64, file: &str) -> Result<()> {
        let dir = self.dir(folder)?;
        anyhow::ensure!(file.contains('/'), "bad pending path");
        let from = Entry::from_rel(file);
        let (local, synced, reset, old): (u8, u8, bool, Option<String>) = self.db.query_row(
            "SELECT m.flags, m.synced_flags, p.uploaded = 2, m.file FROM messages m, pending p WHERE m.id = ?1 AND p.id = ?2",
            params![id, pending], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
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
        // Partial copy the row named before has no row now.
        if let Some(old) = old.filter(|o| *o != to.rel()) {
            self.unlink.borrow_mut().push(dir.join(old));
        }
        Ok(())
    }

    /// Relink cached files by filename UID and Message-ID after rebuild. Fall back to Message-ID
    /// when JMAP or Graph local UIDs have changed.
    pub fn relink(&self, folder: i64) -> Result<usize> {
        self.transaction(|s| s.relink_files(folder, None))
    }

    pub(super) fn relink_files(&self, folder: i64, candidates: Option<Vec<Entry>>) -> Result<usize> {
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
            if let Some((id, uid, flags)) = found {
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
        }
        Ok(linked)
    }
}

impl Store {
    pub(super) fn draft_schedule_for_file(&self, path: &Path, hash: Option<String>) -> Option<DraftSchedule> {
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
}

pub fn parse_header(uid: u32, raw: &[u8], internal_date: Option<i64>, size: u32, flags: u8) -> Header {
    let msg = MessageParser::default().parse_headers(raw);
    use thurn_render::address_list as addr_list;
    let refs = msg
        .as_ref()
        .map(|m| {
            let mut v = thurn_render::mime::text_items(m.references());
            if let Some(irt) = m.in_reply_to().and_then(|l| l.last().map(|s| s.to_string()))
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
    use super::*;

    #[test]
    fn draft_schedule_reads_bounded_header() -> Result<()> {
        let (dir, store, _) = test_util::followup_store()?;
        let path = dir.path().join("draft");
        std::fs::write(&path, vec![b'x'; 1024 * 1024])?;
        assert_eq!(store.draft_schedule_for_file(&path, Some("bad".into())), None);
        std::fs::write(&path, b"X-Thurn-Send-At: 100\r\n\r\nBody")?;
        assert_eq!(store.draft_schedule_for_file(&path, Some("bad".into())), None);
        assert_eq!(store.draft_schedule_for_file(&path, Some("new".into())), Some(DraftSchedule::NeedsReview));
        Ok(())
    }
}
