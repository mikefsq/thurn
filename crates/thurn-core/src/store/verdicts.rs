use super::*;

impl Store {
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
}

impl Store {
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

    /// Keep warnings visible until the background checker replaces them.
    /// Only v2 generated false conflicts for supplemental fields. Scan the
    /// checks table once, without opening every file in the Maildir.
    pub(crate) fn queue_auth_conflicts(&self) -> Result<()> {
        let queued: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key='auth_v2_conflicts_queued')", [], |r| r.get(0))?;
        if queued { return Ok(()); }
        self.transaction(|s| {
            s.db.execute(
                "INSERT OR IGNORE INTO pending_checks(message,date)
                 SELECT c.message,m.date FROM checks c CROSS JOIN messages m ON m.id=c.message
                 WHERE c.auth_version=2 AND instr(c.findings,?1)>0 AND m.body_state IN (1,3)",
                [crate::checks::AUTH_CONFLICT])?;
            s.db.execute("INSERT OR IGNORE INTO meta(key,value) VALUES('auth_v2_conflicts_queued',1)", [])?;
            Ok(())
        })
    }

    /// Gmail can also label a submitted message Inbox or All Mail. A shared
    /// Message-ID alone does not prove it is the copy in this account's Sent.
    pub(crate) fn has_sent_copy(&self, id: i64) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages m JOIN folders f ON f.id=m.folder_id
             JOIN messages copy ON copy.sha256=m.sha256
             JOIN folders sent ON sent.id=copy.folder_id AND sent.account=f.account
             WHERE m.id=?1 AND m.sha256<>'' AND sent.special='sent')", [id], |r| r.get(0))?)
    }

    /// A missing file should neither erase an existing warning nor stall the queue.
    pub(crate) fn skip_missing_check(&self, id: i64) -> Result<()> {
        self.db.execute("DELETE FROM pending_checks WHERE message=?1", [id])?;
        Ok(())
    }

    /// Messages awaiting checks: (id, sender, date), newest first.
    pub fn unchecked(&self, limit: usize) -> Result<Vec<(i64, String, i64)>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT q.message, m.sender_addr, q.date FROM pending_checks q
             CROSS JOIN messages m ON m.id = q.message
             ORDER BY q.date DESC, q.message DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests;
