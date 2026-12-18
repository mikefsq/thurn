use super::*;

impl Store {
    pub(crate) fn uid_for_existing(&self, folder: i64, rid: &str) -> Result<Option<u32>> {
        Ok(self.db.query_row(
            "SELECT uid FROM remote_ids WHERE folder_id=?1 AND rid=?2",
            params![folder, rid], |r| r.get(0),
        ).optional()?)
    }

    /// The per-folder number for a remote message id, assigned on first sight.
    pub fn uid_for(&self, folder: i64, rid: &str) -> Result<u32> {
        if let Some(uid) = self.uid_for_existing(folder, rid)? {
            return Ok(uid);
        }
        let next: u32 = self.db.query_row(
            "SELECT COALESCE(MAX(uid), 0) + 1 FROM remote_ids WHERE folder_id = ?1",
            [folder],
            |r| r.get(0),
        )?;
        self.db.execute("INSERT INTO remote_ids (folder_id, uid, rid) VALUES (?1, ?2, ?3)", params![folder, next, rid])?;
        Ok(next)
    }

    pub fn rid_for(&self, folder: i64, uid: u32) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT rid FROM remote_ids WHERE folder_id = ?1 AND uid = ?2", params![folder, uid], |r| r.get(0))
            .optional()?)
    }

    pub(crate) fn remote_email_ids(&self, account: &str) -> Result<HashSet<String>> {
        let mut stmt = self.db.prepare(
            "SELECT DISTINCT r.rid FROM remote_ids r JOIN folders f ON f.id = r.folder_id WHERE f.account = ?1",
        )?;
        Ok(stmt.query_map([account], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Every (folder id, uid) holding this remote message (JMAP mail can sit
    /// in several mailboxes at once).
    pub fn rows_for_rid(&self, account: &str, rid: &str) -> Result<Vec<(i64, u32)>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT r.folder_id, r.uid FROM remote_ids r JOIN folders f ON f.id = r.folder_id
             JOIN messages m ON m.folder_id = r.folder_id AND m.uid = r.uid
             WHERE f.account = ?1 AND r.rid = ?2",
        )?;
        let rows = stmt.query_map(params![account, rid], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn forget_remote_id(&self, account: &str, rid: &str) -> Result<()> {
        self.db.execute(
            "DELETE FROM remote_ids WHERE rid = ?2 AND folder_id IN (SELECT id FROM folders WHERE account = ?1)",
            params![account, rid],
        )?;
        Ok(())
    }

    pub fn drop_rid(&self, folder: i64, uid: u32) -> Result<()> {
        self.db.execute("DELETE FROM remote_ids WHERE folder_id = ?1 AND uid = ?2", params![folder, uid])?;
        Ok(())
    }
}
