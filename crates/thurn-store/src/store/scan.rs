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

/// Keep the WAL transaction read-only while walking the filesystem. Only
/// differences survive the comparison, not a second copy of the folder.
#[derive(Default)]
pub(super) struct ScanPlan {
    #[cfg(test)]
    inspected: usize,
    snapshots: Vec<(PathBuf, maildir::Snapshot)>,
    deliveries: Vec<Delivery>,
    partials: Vec<(i64, String)>,
    flags: Vec<(i64, String, u8)>,
    pending_flags: Vec<(i64, String, u8)>,
    removed_pending: Vec<i64>,
    stamps: Vec<(i64, i64)>,
    missing: Vec<Missing>,
    unknown: Vec<(i64, Entry)>,
    changes: LocalChanges,
}

struct Delivery {
    folder: i64,
    entry: Entry,
    hash: String,
    message_id: Option<String>,
    date: i64,
    partial: bool,
}

impl Store {
    /// Reconcile flag renames locally, return moves and deletions for the server, and queue new
    /// deliveries for upload. Skip folders with unchanged cur/ and new/ timestamps.
    pub fn scan(&self, account: &str) -> Result<LocalChanges> {
        let _lock = maildir_lock();
        self.finish_remote_renames(account)?;
        for attempt in 0..3 {
            match self.scan_once(account) {
                Err(e) if e.is::<Changed>() => continue,
                // The snapshot may have aged while we walked a large folder.
                // Restart from both the database and filesystem in that case.
                Err(e) if attempt < 2 && e.downcast_ref::<rusqlite::Error>().is_some_and(|e|
                    e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                ) => {
                    log::debug!("Maildir scan: index changed during comparison, retry {}", attempt + 1);
                }
                result => return result,
            }
        }
        // No deletion, move or new upload is decided from an unstable listing.
        log::info!(account; "the Maildir kept changing during the scan; checking again on the next pass");
        Ok(LocalChanges::default())
    }

    fn scan_once(&self, account: &str) -> Result<LocalChanges> {
        let tx = self.snapshot()?;
        let plan = self.prepare_scan(account)?;
        let changes = self.apply_scan(account, plan)?;
        tx.commit()?;
        Ok(changes)
    }

    fn prepare_scan(&self, account: &str) -> Result<ScanPlan> {
        let mut plan = ScanPlan::default();
        // First sync relinks cached files by UID. Scanning earlier would queue them as uploads.
        let folders: Vec<(i64, String, i64)> = self
            .db
            .prepare("SELECT id, name, scan_mtime FROM folders WHERE account = ?1 AND selectable = 1 AND uidvalidity != 0")?
            .query_map([account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;

        let mut recent = Vec::new();

        let cache_before = maildir::mtime_cache_cutoff();
        for (fid, name, last) in folders {
            let dir = self.dir(fid)?;
            if !maildir::intact(&dir) {
                // Preserve the index while the Maildir is unavailable.
                log::warn!(
                    account, folder = name.as_str(), path:% = dir.display();
                    "Maildir or its cur/new is missing. No local deletions inferred. Checking again on the next scan."
                );
                continue;
            }
            let snapshot = maildir::Snapshot::read(&dir).ok_or(Changed)?;
            let now = snapshot.mtime();
            plan.snapshots.push((dir.clone(), snapshot));
            let cacheable = now > 0 && now < cache_before;
            if crate::store::lock(&self.downloads).accounted_for(&self.db, fid, last, snapshot, cacheable) {
                if cacheable && now != last {
                    plan.stamps.push((fid, now));
                }
                continue;
            }
            let files = maildir::list(&dir)?;
            if !cacheable {
                recent.push((dir.clone(), files.iter().map(Entry::rel).collect::<HashSet<_>>()));
            }
            self.inspect_folder(fid, name, files, if cacheable { now } else { 0 }, &mut plan)?;
        }

        if plan.changes.warnings.is_empty() && !plan.missing.is_empty() {
            // A move into a recently modified folder can share a timestamp.
            for (dir, entries) in recent {
                let current: HashSet<_> = maildir::list(&dir)?.iter().map(Entry::rel).collect();
                if current != entries {
                    return Err(Changed.into());
                }
            }
            // Confirm missing files weren't renamed to change their flags.
            let mut checked = HashMap::new();
            for m in &plan.missing {
                if let std::collections::hash_map::Entry::Vacant(slot) = checked.entry(m.folder) {
                    let files = maildir::list(&self.dir(m.folder)?)?;
                    slot.insert(files.into_iter().map(|e| e.base).collect::<HashSet<_>>());
                }
                if checked[&m.folder].contains(&Entry::from_rel(&m.file).base) {
                    return Err(Changed.into());
                }
            }
        }
        if plan.changes.warnings.is_empty() {
            self.read_deliveries(&mut plan)?;
        }
        Ok(plan)
    }

    fn apply_scan(&self, account: &str, plan: ScanPlan) -> Result<LocalChanges> {
        let stable = || plan.snapshots.iter().all(|(dir, stamp)| maildir::Snapshot::read(dir) == Some(*stamp));
        if !stable() {
            return Err(Changed.into());
        }

        // The first write upgrades this exact snapshot or fails with BUSY.
        // Never apply a plan to an index modified by another connection.
        self.apply_scan_edits(&plan)?;
        let mut out = plan.changes;
        if !out.warnings.is_empty() {
            return Ok(out);
        }
        let mut missing = plan.missing;
        // With nothing to reconcile, avoid upgrading a read-only scan just
        // to run an empty UPDATE on pending. Queued moves still need replay
        // even when neither directory has changed.
        if missing.is_empty() && plan.deliveries.is_empty()
            && !self.db.query_row("SELECT EXISTS(SELECT 1 FROM pending)", [], |r| r.get::<_, bool>(0))?
        {
            if !stable() {
                return Err(Changed.into());
            }
            return Ok(out);
        }
        let unmatched = self.queue_files(plan.deliveries)?;
        self.pair_moves(account, &mut missing)?;
        if !stable() {
            return Err(Changed.into());
        }
        // Relinking can itself rename or remove an orphaned download. Finish
        // validating the original listing before making those filesystem edits.
        self.relink_or_hold(unmatched, &mut out)?;
        self.db.execute(
            "UPDATE pending SET uploaded = 1 WHERE uploaded = 4 AND folder_id IN (SELECT id FROM folders WHERE account = ?1)",
            [account],
        )?;
        self.pending_moves(account, &mut out)?;
        self.local_deletions(account, missing, &mut out)?;
        Ok(out)
    }

    fn apply_scan_edits(&self, plan: &ScanPlan) -> Result<()> {
        for (id, hash) in &plan.partials {
            self.db.execute("UPDATE messages SET partial_sha256 = ?2 WHERE id = ?1", params![id, hash])?;
        }
        for (id, file, flags) in &plan.flags {
            self.db.execute("UPDATE messages SET file = ?2, flags = ?3 WHERE id = ?1", params![id, file, flags])?;
        }
        for (id, file, flags) in &plan.pending_flags {
            self.db.execute("UPDATE pending SET file = ?2, flags = ?3 WHERE id = ?1", params![id, file, flags])?;
        }
        for pid in &plan.removed_pending {
            self.db.execute("DELETE FROM pending WHERE id = ?1 AND uploaded NOT IN (1, 4)", [pid])?;
        }
        for (fid, stamp) in &plan.stamps {
            self.db.execute("UPDATE folders SET scan_mtime = ?2 WHERE id = ?1", params![fid, stamp])?;
        }
        Ok(())
    }

    pub(super) fn inspect_folder(
        &self,
        fid: i64,
        name: String,
        files: Vec<Entry>,
        stamp: i64,
        plan: &mut ScanPlan,
    ) -> Result<()> {
        #[cfg(test)]
        { plan.inspected += 1; }
        let ScanPlan { missing, unknown, changes: out, .. } = plan;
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
            .map(|(id, uid, file, flags)| (Entry::from_rel(&file).base, (id, uid, file, flags)))
            .collect();
        let pending: HashMap<String, (i64, String)> = self
            .db
            .prepare("SELECT id, file FROM pending WHERE folder_id = ?1")?
            .query_map([fid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(id, file)| (Entry::from_rel(&file).base, (id, file)))
            .collect();

        let mut present = HashSet::new();
        // Without this index SQLite can walk every message in date order
        // even when there are no partial downloads anywhere in the profile.
        let legacy_partials: HashSet<i64> = self
            .db
            .prepare("SELECT id FROM messages INDEXED BY messages_partial_bodies WHERE folder_id = ?1 AND body_state = 3 AND partial_sha256 IS NULL")?
            .query_map([fid], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut flag_changes = false;
        let unknown_before = unknown.len();
        for e in files {
            present.insert(e.base.clone());
            if let Some((id, _, file, flags)) = known.get(&e.base) {
                if legacy_partials.contains(id) {
                    let hash = sha_hex(&read_listed(&dir.join(e.rel()))?);
                    plan.partials.push((*id, hash));
                }
                if *file != e.rel() {
                    let new_flags = e.flags() | (flags & !maildir::MAILDIR_BITS);
                    plan.flags.push((*id, e.rel(), new_flags));
                    flag_changes = true;
                }
            } else if let Some((pid, file)) = pending.get(&e.base) {
                if *file != e.rel() {
                    plan.pending_flags.push((*pid, e.rel(), e.flags()));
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
            plan.removed_pending.push(*pid);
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
            plan.stamps.push((fid, stamp));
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

    pub(super) fn read_deliveries(&self, plan: &mut ScanPlan) -> Result<()> {
        for (fid, e) in plan.unknown.drain(..) {
            let path = self.dir(fid)?.join(e.rel());
            let raw = read_listed(&path)?;
            let sha = sha_hex(&raw);
            let msg = MessageParser::default().parse_headers(&raw[..]);
            let msgid = msg.as_ref().and_then(|m| m.message_id());
            let date = msg.as_ref().and_then(|m| m.date().map(|d| d.to_timestamp())).unwrap_or(0);
            plan.deliveries.push(Delivery {
                folder: fid, entry: e, hash: sha, message_id: msgid.map(str::to_owned),
                date, partial: crate::partial::has_placeholder(&raw),
            });
        }
        Ok(())
    }

    fn queue_files(&self, deliveries: Vec<Delivery>) -> Result<Vec<NewFile>> {
        let mut unmatched = Vec::new();
        for Delivery { folder: fid, entry: e, hash: sha, message_id: msgid, date, partial } in deliveries {
            self.db.execute(
                "INSERT INTO pending (folder_id, file, sha256, message_id, date, flags) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![fid, e.rel(), sha, msgid, date, e.flags()],
            )?;
            let pid = self.db.last_insert_rowid();
            unmatched.push(NewFile {
                pending: pid,
                folder: fid,
                entry: e,
                partial,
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
            let dest_base = Entry::from_rel(&file).base;
            let source = missing
                .iter()
                .position(|m| matches(m) && Entry::from_rel(&m.file).base == dest_base)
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
        let mut relink: HashMap<i64, Vec<Entry>> = HashMap::new();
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
                relink.entry(fid).or_default().push(e.clone());
                own_files.push((pid, fid, e, partial));
            } else if partial {
                partial_files.push((pid, fid, e));
            }
        }
        for (fid, files) in relink {
            self.relink_files(fid, Some(files))?;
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
        // Start with the partial index of pending moves. Otherwise SQLite can
        // walk every message under the writer lock for just one queued upload.
        let mut stmt = self.db.prepare(
            "SELECT m.folder_id, src.name, m.uid, dest.name, m.file, p.id
             FROM pending p
             CROSS JOIN messages m ON m.id = p.moved_from
             CROSS JOIN folders src ON src.id = m.folder_id
             CROSS JOIN folders dest ON dest.id = p.folder_id
             WHERE p.moved_from IS NOT NULL AND src.account = ?1 AND m.file IS NOT NULL",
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
        for m in missing {
            let dir = self.dir(m.folder)?;
            if !maildir::intact(&dir) {
                continue;  // A file disappearing mid-scan cannot confirm a deletion.
            }
            let file: Option<String> = self
                .db
                .query_row("SELECT file FROM messages WHERE id = ?1", [m.id], |r| r.get(0))
                .optional()?
                .flatten();
            if file.as_ref() == Some(&m.file) && !dir.join(&m.file).try_exists()? {
                out.deleted.push((m.folder, m.name, m.uid, m.id));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::{Duration, SystemTime}};

    const RAW: &[u8] = b"Subject: delivery\r\n\r\ntest message";

    fn fixture() -> Result<(tempfile::TempDir, Paths, Store, i64, PathBuf)> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths { data_dir: tmp.path().into(), config_file: tmp.path().join("config.toml") };
        let store = Store::open(&paths)?;
        let fid = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        store.set_folder_state(fid, FolderState { uidvalidity: 1, ..Default::default() })?;
        let dir = store.dir(fid)?;
        for sub in ["new", "cur"] {
            crate::platform::filesystem::test_directory(&dir.join(sub))?.set_modified(SystemTime::now() - Duration::from_secs(10))?;
        }
        store.scan("a")?;
        store.insert_headers(fid, &[
            parse_header(1, RAW, Some(1), RAW.len() as u32, 0),
            parse_header(2, RAW, Some(2), RAW.len() as u32, SEEN),
        ])?;
        Ok((tmp, paths, store, fid, dir))
    }

    #[test]
    fn rolled_back_batch_keeps_the_files_its_rows_name() -> Result<()> {
        let (_tmp, _, store, fid, dir) = fixture()?;
        store.store_partial(fid, 1, b"Subject: delivery\r\n\r\nplaceholder")?;
        let file = || store.db.query_row("SELECT file FROM messages WHERE folder_id = ?1 AND uid = 1", [fid], |r| r.get::<_, String>(0));
        let partial = dir.join(file()?);
        // Later message of same batch fails. Whole transaction rolls back.
        let failed: Result<()> = store.transaction(|s| {
            s.store_body(fid, 1, RAW)?;
            s.delete_uids(fid, &[1])?;
            anyhow::bail!("indexing failed")
        });
        assert!(failed.is_err() && partial.exists());
        assert!(store.scan("a")?.deleted.is_empty());
        store.store_body(fid, 1, RAW)?;
        assert!(!partial.exists() && dir.join(file()?).exists());
        Ok(())
    }

    #[test]
    fn scan_clears_forwarded_removed_from_filename() -> Result<()> {
        let (_tmp, _, store, fid, dir) = fixture()?;
        let id = store.ids_for_uids(fid, &[2])?[0];
        store.store_body(fid, 2, RAW)?;
        store.set_flag(id, FORWARDED, true)?;
        store.scan("a")?;
        let e = maildir::list(&dir)?.into_iter().find(|e| e.uid() == Some(2)).unwrap();
        assert_eq!(e.flags(), FORWARDED | SEEN);
        maildir::rename(&dir, &e, &e.with_flags(SEEN))?;
        store.scan("a")?;
        assert_eq!(store.row(id)?.unwrap().flags, SEEN);
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn own_deliveries_skip_comparison_but_external_edits_do_not() -> Result<()> {
        let (_tmp, _paths, store, fid, dir) = fixture()?;
        store.store_body(fid, 1, RAW)?;
        store.store_body(fid, 2, RAW)?; // same bytes, hard-linked into cur/
        let plan = store.prepare_scan("a")?;
        assert_eq!(plan.inspected, 0);
        assert!(plan.unknown.is_empty() && plan.deliveries.is_empty());
        store.scan("a")?;
        assert!(store.uploads("a")?.is_empty());

        let e = maildir::list(&dir)?.into_iter().find(|e| e.uid() == Some(1)).unwrap();
        maildir::rename(&dir, &e, &e.with_flags(FLAGGED))?;
        fs::write(dir.join("new/external"), b"Subject: External\r\n\r\nfrom elsewhere")?;
        let changes = store.scan("a")?;
        assert_eq!(changes.flagged, [fid]);
        assert!(changes.deleted.is_empty());
        assert_eq!(store.uploads("a")?.len(), 1);
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn flag_changes_across_connections_skip_folder_comparison() -> Result<()> {
        let (_tmp, paths, sync, fid, dir) = fixture()?;
        let ui = Store::open(&paths)?;
        sync.store_body(fid, 1, RAW)?;
        let id = sync.ids_for_uids(fid, &[1])?[0];
        ui.set_flag(id, SEEN, true)?;
        ui.set_flag(id, FLAGGED, true)?;
        ui.set_flag(id, FLAGGED, false)?;
        assert_eq!(sync.prepare_scan("a")?.inspected, 0);
        assert_eq!(sync.prepare_scan("a")?.inspected, 0);
        let pushes = sync.merge_flags(fid, &[(1, 0)], IdentityKind::Imap)?;
        let [(t, SEEN, 0)] = pushes.as_slice() else { panic!("{pushes:?}") };
        sync.ack(std::slice::from_ref(t), &EditDelta::Flags(SEEN, 0))?;
        sync.merge_flags(fid, &[(1, SEEN | FLAGGED)], IdentityKind::Imap)?;
        assert_eq!(sync.prepare_scan("a")?.inspected, 0);

        // An external rename right after our own edit is still reconciled.
        ui.set_flag(id, SEEN, false)?;
        let e = maildir::list(&dir)?.pop().unwrap();
        maildir::rename(&dir, &e, &e.with_flags(ANSWERED))?;
        assert_eq!(sync.scan("a")?.flagged, [fid]);
        assert_eq!(sync.row(id)?.unwrap().flags, ANSWERED);
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn rolled_back_flag_change_forces_reconciliation() -> Result<()> {
        let (_tmp, paths, sync, fid, _dir) = fixture()?;
        let ui = Store::open(&paths)?;
        sync.store_body(fid, 1, RAW)?;
        let id = sync.ids_for_uids(fid, &[1])?[0];
        sync.scan("a")?;
        let result: Result<()> = ui.transaction(|s| {
            s.set_flag(id, SEEN, true)?;
            anyhow::bail!("rollback")
        });
        assert_eq!(result.unwrap_err().to_string(), "rollback");
        assert_eq!(sync.scan("a")?.flagged, [fid]);
        assert_eq!(sync.row(id)?.unwrap().flags, SEEN);
        Ok(())
    }

    #[test]
    fn interleaved_external_changes_force_a_full_scan() -> Result<()> {
        let (_tmp, _paths, store, fid, dir) = fixture()?;
        store.store_body(fid, 1, RAW)?;
        let e = maildir::list(&dir)?.pop().unwrap();
        fs::remove_file(dir.join(e.rel()))?;
        fs::write(dir.join("new/local"), b"Subject: separate delivery\r\n\r\nother")?;
        store.store_body(fid, 2, RAW)?;
        let changes = store.scan("a")?;
        assert_eq!(changes.deleted, [(fid, "INBOX".into(), 1, store.ids_for_uids(fid, &[1])?[0])]);
        assert_eq!(store.uploads("a")?.len(), 1);
        Ok(())
    }

    #[test]
    fn uncommitted_delivery_needs_reconciliation() -> Result<()> {
        let (_tmp, _paths, store, fid, dir) = fixture()?;
        let result: Result<()> = store.transaction(|s| {
            s.store_body(fid, 1, RAW)?;
            anyhow::bail!("rollback")
        });
        assert_eq!(result.unwrap_err().to_string(), "rollback");
        assert_eq!(maildir::list(&dir)?.len(), 1);
        let plan = store.prepare_scan("a")?;
        assert_eq!(plan.inspected, 1);
        assert_eq!(plan.deliveries.len(), 1);
        Ok(())
    }

    #[test]
    fn reconciliation_finds_missed_deliveries_then_skips_idle_folders() -> Result<()> {
        let (_tmp, _, store, _, dir) = fixture()?;
        // No watcher is running. Both deliveries share one timestamp.
        fs::write(dir.join("new/first"), RAW)?;
        fs::write(dir.join("new/second"), b"Subject: second\r\n\r\nbody")?;
        crate::platform::filesystem::test_directory(&dir.join("new"))?.set_modified(SystemTime::now() - Duration::from_secs(5))?;
        store.scan("a")?;
        assert_eq!(store.uploads("a")?.len(), 2);
        // A stable follow-up pass records the stamp after queuing unknown files.
        store.scan("a")?;
        assert_eq!(store.uploads("a")?.len(), 2);
        assert_eq!(store.prepare_scan("a")?.inspected, 0);
        Ok(())
    }

    #[test]
    fn unchanged_scan_does_not_request_the_writer() -> Result<()> {
        let (_tmp, paths, store, _fid, _dir) = fixture()?;
        let other = Store::open(&paths)?;
        store.db.busy_timeout(Duration::ZERO)?;
        other.transaction(|_| {
            let changes = store.scan("a")?;
            assert!(changes.deleted.is_empty() && changes.moved.is_empty() && changes.flagged.is_empty());
            Ok(())
        })
    }

    #[test]
    fn planning_releases_the_writer_and_rejects_stale_results() -> Result<()> {
        let (_tmp, paths, store, _fid, dir) = fixture()?;
        let other = Store::open(&paths)?;
        other.db.busy_timeout(Duration::ZERO)?;
        fs::write(dir.join("new/external"), RAW)?;
        let tx = store.snapshot()?;
        let plan = store.prepare_scan("a")?;
        assert_eq!(plan.deliveries.len(), 1);
        // This write would fail immediately if comparison held the writer lock.
        other.set_state("a", "test", Some("changed"))?;
        let err = store.apply_scan("a", plan).expect_err("stale WAL snapshot");
        assert_eq!(err.downcast_ref::<rusqlite::Error>().unwrap().sqlite_error_code(),
                   Some(rusqlite::ErrorCode::DatabaseBusy));
        tx.rollback()?;
        assert!(store.uploads("a")?.is_empty());

        let tx = store.snapshot()?;
        let plan = store.prepare_scan("a")?;
        fs::rename(dir.join("cur"), dir.join("old"))?;
        fs::create_dir(dir.join("cur"))?;
        let err = store.apply_scan("a", plan).expect_err("replacement directory");
        assert!(err.is::<Changed>());
        tx.rollback()?;
        store.scan("a")?;
        assert_eq!(store.uploads("a")?.len(), 1);
        Ok(())
    }
}

#[cfg(test)]
mod reconciliation_tests;
