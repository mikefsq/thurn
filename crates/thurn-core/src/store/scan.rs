//! Reconcile external Maildir changes across every synced folder in an account.
use super::*;

pub(super) struct Missing {
    id: i64,
    folder: i64,
    name: String,
    uid: u32,
    hash: Option<String>,
    file: String,
}

pub(super) struct NewFile {
    pending: i64,
    folder: i64,
    entry: Entry,
    partial: bool,
}

fn base(file: &str) -> String {
    Entry::parse("cur", file.split_once('/').map_or(file, |(_, name)| name)).base
}

/// Retry the entire scan on a concurrent rename or removal. Keep folders dirty until a stable
/// snapshot commits.
#[derive(Debug)]
pub(super) struct Changed;

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Maildir changed during scan")
    }
}

impl std::error::Error for Changed {}

fn read_listed(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Changed.into(),
        _ => anyhow::Error::new(e).context(format!("reading {}", path.display())),
    })
}

impl Store {
    /// Reconcile flag renames locally, return moves and deletions for the server, and queue new
    /// deliveries for upload. Skip folders with unchanged cur/ and new/ timestamps.
    pub fn scan(&self, account: &str) -> Result<LocalChanges> {
        let _lock = maildir_lock();
        self.finish_jmap_renames(account)?;
        for _ in 0..3 {
            match self.transaction(|s| s.scan_locked(account)) {
                Err(e) if e.is::<Changed>() => continue,
                result => return result,
            }
        }
        // No deletion, move or new upload is decided from an unstable listing.
        log::info!("{account}: the Maildir kept changing during the scan; checking again on the next pass");
        Ok(LocalChanges::default())
    }

    fn scan_locked(&self, account: &str) -> Result<LocalChanges> {
        let mut out = LocalChanges::default();
        // First sync relinks cached files by UID. Scanning earlier would queue them as uploads.
        let folders: Vec<(i64, String, i64)> = self
            .db
            .prepare("SELECT id, name, scan_mtime FROM folders WHERE account = ?1 AND selectable = 1 AND uidvalidity != 0")?
            .query_map([account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;

        let mut missing = Vec::new();
        let mut unknown = Vec::new();
        let mut snapshots = Vec::new();
        let mut recent = Vec::new();

        // A rename can share a directory timestamp with this scan on coarse filesystems.
        // Cache only timestamps old enough that a later edit cannot share the same tick.
        let cache_before = (chrono::Utc::now() - chrono::Duration::seconds(2))
            .timestamp_nanos_opt()
            .unwrap_or(0);
        for (fid, name, last) in folders {
            let dir = self.dir(fid)?;
            if !maildir::intact(&dir) {
                // Preserve the index while the Maildir is unavailable.
                log::warn!(
                    "{account}: {name}: {} or its cur/new is missing; no local deletions inferred, checking again on the next scan",
                    dir.display()
                );
                continue;
            }
            let now = maildir::mtime(&dir);
            snapshots.push((dir.clone(), now));
            let cacheable = now > 0 && now < cache_before;
            if cacheable && now == last {
                continue;
            }
            let files = maildir::list(&dir)?;
            if !cacheable {
                recent.push((dir.clone(), files.iter().map(Entry::rel).collect::<HashSet<_>>()));
            }
            self.inspect_folder(
                fid,
                name,
                files,
                if cacheable { now } else { 0 },
                &mut missing,
                &mut unknown,
                &mut out,
            )?;
        }

        if !out.warnings.is_empty() {
            return Ok(out);
        }

        let unmatched = self.queue_files(unknown)?;
        self.pair_moves(account, &mut missing)?;
        // External clients do not take our SQLite write lock. Discard the whole
        // snapshot if a directory changed while files were being paired.
        if !snapshots.iter().all(|(dir, stamp)| maildir::mtime(dir) == *stamp) {
            return Err(Changed.into());
        }

        if !missing.is_empty() {
            for (dir, entries) in recent {
                let current: HashSet<_> = maildir::list(&dir)?.iter().map(Entry::rel).collect();
                if current != entries {
                    return Err(Changed.into());
                }
            }
        }
        self.relink_or_hold(unmatched, &mut out)?;
        self.db.execute(
            "UPDATE pending SET uploaded = 1 WHERE uploaded = 4 AND folder_id IN (SELECT id FROM folders WHERE account = ?1)",
            [account],
        )?;
        self.pending_moves(account, &mut out)?;
        self.local_deletions(account, missing, &mut out)?;
        Ok(out)
    }

    pub(super) fn inspect_folder(
        &self,
        fid: i64,
        name: String,
        files: Vec<Entry>,
        stamp: i64,
        missing: &mut Vec<Missing>,
        unknown: &mut Vec<(i64, Entry)>,
        out: &mut LocalChanges,
    ) -> Result<()> {
        let dir = self.dir(fid)?;
        let known: HashMap<String, (i64, u32, String, u8)> = self
            .db
            .prepare("SELECT id, uid, file, flags FROM messages WHERE folder_id = ?1 AND file IS NOT NULL")?
            .query_map([fid], |r| {
                let file: String = r.get(2)?;
                Ok((r.get(0)?, r.get(1)?, file, r.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(id, uid, file, flags)| (base(&file), (id, uid, file, flags)))
            .collect();
        let pending: HashMap<String, (i64, String)> = self
            .db
            .prepare("SELECT id, file FROM pending WHERE folder_id = ?1")?
            .query_map([fid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(id, file)| (base(&file), (id, file)))
            .collect();

        let mut present = HashSet::new();
        let legacy_partials: HashSet<i64> = self
            .db
            .prepare("SELECT id FROM messages WHERE folder_id = ?1 AND body_state = 3 AND partial_sha256 IS NULL")?
            .query_map([fid], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut flag_changes = false;
        let unknown_before = unknown.len();
        for e in files {
            present.insert(e.base.clone());
            if let Some((id, _, file, flags)) = known.get(&e.base) {
                if legacy_partials.contains(id) {
                    let hash = sha_hex(&read_listed(&dir.join(e.rel()))?);
                    self.db
                        .execute("UPDATE messages SET partial_sha256 = ?2 WHERE id = ?1", params![id, hash])?;
                }
                if *file != e.rel() {
                    let new_flags = e.flags() | (flags & !(SEEN | ANSWERED | FLAGGED | DELETED | DRAFT));
                    self.db.execute(
                        "UPDATE messages SET file = ?2, flags = ?3 WHERE id = ?1",
                        params![id, e.rel(), new_flags],
                    )?;
                    flag_changes = true;
                }
            } else if let Some((pid, file)) = pending.get(&e.base) {
                if *file != e.rel() {
                    self.db.execute(
                        "UPDATE pending SET file = ?2, flags = ?3 WHERE id = ?1",
                        params![pid, e.rel(), e.flags()],
                    )?;
                }
            } else {
                unknown.push((fid, e));
            }
        }
        if flag_changes {
            out.flagged.push(fid);
        }
        let new_here = unknown.len() - unknown_before;
        if new_here > MASS_DELETE_MIN && new_here * 10 > known.len() {
            out.warnings.push(format!(
                "{name}: {new_here} unknown files appeared in the Maildir — not uploading them. \
                     Move them elsewhere or upload them deliberately."
            ));
            unknown.truncate(unknown_before);
            return Ok(());
        }
        let gone: Vec<(u32, i64)> = known
            .iter()
            .filter(|(b, _)| !present.contains(*b))
            .map(|(_, (id, uid, ..))| (*uid, *id))
            .collect();
        for (pid, _) in pending.iter().filter(|(b, _)| !present.contains(*b)).map(|(_, v)| v) {
            // An uploaded file still needs its server acknowledgement.
            self.db
                .execute("DELETE FROM pending WHERE id = ?1 AND uploaded NOT IN (1, 4)", [pid])?;
        }
        if gone.len() > MASS_DELETE_MIN && gone.len() * 10 > known.len() {
            out.warnings.push(format!(
                "{name}: {} of {} local files missing — not deleting them on the server. \
                     If this was intended, delete them in thurn or on the server.",
                gone.len(),
                known.len()
            ));
            return Ok(());  // Leave the folder dirty so the next scan retries it.
        }
        // Mark the folder clean only after all server updates succeed.
        if gone.is_empty() && unknown.len() == unknown_before {
            self.db
                .execute("UPDATE folders SET scan_mtime = ?2 WHERE id = ?1", params![fid, stamp])?;
        }
        for (uid, id) in gone {
            let (hash, file) = self.db.query_row(
                "SELECT coalesce(sha256, partial_sha256), file FROM messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            missing.push(Missing {
                id,
                folder: fid,
                name: name.to_string(),
                uid,
                hash,
                file,
            });
        }
        Ok(())
    }

    pub(super) fn queue_files(&self, unknown: Vec<(i64, Entry)>) -> Result<Vec<NewFile>> {
        let mut unmatched = Vec::new();
        for (fid, e) in unknown {
            let path = self.dir(fid)?.join(e.rel());
            let raw = read_listed(&path)?;
            let sha = sha_hex(&raw);
            let msg = MessageParser::default().parse_headers(&raw[..]);
            let msgid = msg.as_ref().and_then(|m| m.message_id());
            let date = msg.as_ref().and_then(|m| m.date().map(|d| d.to_timestamp())).unwrap_or(0);
            self.db.execute(
                "INSERT INTO pending (folder_id, file, sha256, message_id, date, flags) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![fid, e.rel(), sha, msgid, date, e.flags()],
            )?;
            let pid = self.db.last_insert_rowid();
            unmatched.push(NewFile {
                pending: pid,
                folder: fid,
                entry: e,
                partial: crate::partial::has_placeholder(&raw),
            });
        }
        Ok(unmatched)
    }

    fn pair_moves(&self, account: &str, missing: &mut Vec<Missing>) -> Result<()> {
        let paired: HashSet<i64> = self
            .db
            .prepare(
                "SELECT p.moved_from FROM pending p JOIN folders f ON f.id = p.folder_id
             WHERE f.account = ?1 AND p.moved_from IS NOT NULL",
            )?
            .query_map([account], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        missing.retain(|m| !paired.contains(&m.id));

        // Include queued copies and moves recorded by older versions before the
        // server acknowledged them. A file may have arrived one scan before its source vanished.
        if missing.is_empty() {
            return Ok(());
        }
        let mut stmt = self.db.prepare(
            "SELECT p.id, p.folder_id, p.file, p.sha256 FROM pending p JOIN folders f ON f.id = p.folder_id
             WHERE f.account = ?1 AND p.moved_from IS NULL AND p.uploaded IN (0, 4)",
        )?;
        let candidates = stmt
            .query_map([account], |r| {
                Ok((r.get::<_, i64>(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (pid, dest, file, hash) in candidates {
            let matches = |m: &Missing| {
                m.folder != dest
                    && match &m.hash {
                        Some(sha) => sha == &hash,
                        // Version 6 encoded the partial digest prefix in the download name.
                        None => m
                            .file
                            .split_once(maildir::OWN_MARKER)
                            .and_then(|(prefix, _)| prefix.rsplit('.').next())
                            .is_some_and(|prefix| prefix.len() == 16 && hash.starts_with(prefix)),
                    }
            };
            let dest_base = base(&file);
            let source = missing
                .iter()
                .position(|m| matches(m) && base(&m.file) == dest_base)
                .or_else(|| missing.iter().position(matches));
            if let Some(i) = source {
                let path = self.dir(dest)?.join(&file);
                match std::fs::read(path) {
                    Ok(raw) if sha_hex(&raw) == hash => {}
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
                let m = &missing[i];
                self.db.execute(
                    "UPDATE pending SET moved_from = ?2, uploaded = 2 WHERE id = ?1",
                    params![pid, m.id],
                )?;
                missing.swap_remove(i);
            }
        }
        Ok(())
    }

    fn relink_or_hold(&self, unmatched: Vec<NewFile>, out: &mut LocalChanges) -> Result<()> {
        let mut relink: HashMap<i64, HashSet<String>> = HashMap::new();
        let mut partial_files = Vec::new();
        let mut own_files = Vec::new();
        for NewFile {
            pending: pid,
            folder: fid,
            entry: e,
            partial,
        } in unmatched
        {
            if self
                .db
                .query_row("SELECT moved_from IS NOT NULL FROM pending WHERE id = ?1", [pid], |r| {
                    r.get::<_, bool>(0)
                })?
            {
                continue;
            }
            if maildir::is_own_file(&e) {
                let duplicate: Option<String> = self
                    .db
                    .query_row(
                        "SELECT m.file FROM messages m JOIN pending p ON p.id = ?1
                     WHERE m.folder_id = p.folder_id AND m.uid = ?2 AND coalesce(m.sha256, m.partial_sha256) = p.sha256",
                        params![pid, e.uid()],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                if let Some(file) = duplicate
                    && let Ok(original) = std::fs::read(self.dir(fid)?.join(file))
                    && original == read_listed(&self.dir(fid)?.join(e.rel()))?
                {
                    std::fs::remove_file(self.dir(fid)?.join(e.rel()))?;
                    self.db.execute("DELETE FROM pending WHERE id = ?1", [pid])?;
                    continue;
                }
                relink.entry(fid).or_default().insert(e.rel());
                own_files.push((pid, fid, e, partial));
            } else if partial {
                partial_files.push((pid, fid, e));
            }
        }
        for (fid, files) in relink {
            self.relink_files(fid, &files)?;
        }
        for (pid, fid, e, partial) in own_files {
            // Match downloaded UIDs against their original folder within this account. Other
            // accounts can have identical UIDs and bytes.
            let Some(copy) = self
                .db
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM messages m JOIN folders src ON src.id = m.folder_id
                         JOIN folders dest ON dest.id = p.folder_id
                         WHERE m.folder_id != p.folder_id AND src.account = dest.account AND m.uid = ?2
                         AND coalesce(m.sha256, m.partial_sha256) = p.sha256)
                     FROM pending p WHERE p.id = ?1",
                    params![pid, e.uid()],
                    |r| r.get::<_, bool>(0),
                )
                .optional()?
            else {
                continue;
            };
            if !self.dir(fid)?.join(e.rel()).try_exists()? {
                return Err(Changed.into());
            }
            if copy {
                // A cross-folder copy is new in the destination.
                if partial {
                    partial_files.push((pid, fid, e));
                }
                continue;
            }
            // Preserve an expunged message's cached bytes outside the upload queue to avoid
            // restoring deleted mail.
            if self.hold_upload(pid)? {
                out.warnings.push(format!(
                    "{}: {} is no longer on the server. Kept in the Maildir, not uploaded.",
                    self.folder_name(fid)?,
                    e.rel()
                ));
            }
        }
        for (pid, fid, e) in partial_files {
            if self.hold_upload(pid)? {
                out.warnings.push(format!(
                    "{}: {} contains undownloaded attachments. Upload held.",
                    self.folder_name(fid)?,
                    e.rel()
                ));
            }
        }
        Ok(())
    }

    fn pending_moves(&self, account: &str, out: &mut LocalChanges) -> Result<()> {
        // Read durable moves on every pass, including when neither directory changed.
        let mut stmt = self.db.prepare(
            "SELECT m.folder_id, src.name, m.uid, dest.name, m.file, p.id FROM pending p JOIN messages m ON m.id = p.moved_from
             JOIN folders src ON src.id = m.folder_id JOIN folders dest ON dest.id = p.folder_id WHERE src.account = ?1 AND m.file IS NOT NULL",
        )?;
        for row in stmt
            .query_map([account], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        {
            let (fid, name, uid, dest, file, pid) = row;
            let dir = self.dir(fid)?;
            if !maildir::intact(&dir) {
                continue;  // Defer classification until the source folder is available.
            }
            if !dir.join(file).try_exists()? {
                out.moved.push((fid, name, uid, dest));
            } else {
                // The source was restored before acknowledgement. The destination is a copy.
                self.db
                    .execute("UPDATE pending SET moved_from = NULL, uploaded = 0 WHERE id = ?1", [pid])?;
            }
        }
        Ok(())
    }

    fn local_deletions(&self, account: &str, missing: Vec<Missing>, out: &mut LocalChanges) -> Result<()> {
        // Recheck the indexed path and flag renames before propagating a deletion.
        if !missing.is_empty()
            && self.db.query_row(
                "SELECT EXISTS (SELECT 1 FROM folders WHERE account = ?1 AND selectable = 1 AND uidvalidity = 0)",
                [account],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(()); // A newly discovered folder may contain the destination.
        }
        let mut observed = HashMap::new();
        for m in missing {
            let dir = self.dir(m.folder)?;
            if !maildir::intact(&dir) {
                continue;  // A file disappearing mid-scan cannot confirm a deletion.
            }
            if let std::collections::hash_map::Entry::Vacant(slot) = observed.entry(m.folder) {
                slot.insert(maildir::list(&dir)?.into_iter().map(|e| e.base).collect::<HashSet<_>>());
            }
            let file: Option<String> = self
                .db
                .query_row("SELECT file FROM messages WHERE id = ?1", [m.id], |r| r.get(0))
                .optional()?
                .flatten();
            if file.as_ref() == Some(&m.file) && !dir.join(&m.file).try_exists()? {
                let base = base(&m.file);
                if !observed[&m.folder].contains(&base) {
                    out.deleted.push((m.folder, m.name, m.uid));
                }
            }
        }
        Ok(())
    }
}
