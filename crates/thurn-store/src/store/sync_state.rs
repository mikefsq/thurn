use super::*;

impl Store {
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
                let project = |f| if graph { crate::model::mail::graph_verb(f) } else { f };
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
    pub fn merge_keywords(&self, folder: i64, server: &[(u32, String)], kind: IdentityKind,
        syncable: impl Fn(&str) -> bool) -> Result<Vec<KeywordEdit>> {
        self.transaction(|_| {
            let reported: HashMap<u32, &str> = server.iter().map(|(u, k)| (*u, k.as_str())).collect();
            let rows = self.sync_rows(folder, &reported,
                "SELECT uid,id,keywords,synced_keywords FROM messages", "keywords != synced_keywords",
                |r| Ok((r.get(0)?, (r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))))?;
            let set = |s: &str| s.split_whitespace().map(str::to_string).collect::<std::collections::BTreeSet<String>>();
            let mut pushes = Vec::new();
            #[cfg(any(test, feature = "test-support"))]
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
            #[cfg(any(test, feature = "test-support"))]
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
                        self.unlink.borrow_mut().push(dir.join(file));
                    }
                    del.execute(params![folder, uid])?;
                }
            }
            Ok(())
        })
    }
}

impl Store {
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
}
