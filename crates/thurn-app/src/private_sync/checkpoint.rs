//! Checkpoints use the ordinary v1 format, so existing readers can bootstrap
//! from them. Retire only the exact immutable input set after read-back.
use super::*;
const THRESHOLD: usize = 64;

impl Sync<'_> {
    pub(super) async fn compact(
        &mut self,
        area: &str,
        log: &mut Log,
        check: &mut checks::Check,
        index: &mut checks::Index,
        now: i64,
        force: bool,
    ) -> Result<()> {
        if log.seen.len() < 2
            || !force
                && (log.seen.len() < THRESHOLD
                    || !checks::expired(now, check.checkpoint, checks::DAY))
        {
            return Ok(());
        }
        ensure!(
            log.pending.is_empty(),
            "Finish pending uploads before checkpointing"
        );
        let old = log.seen.clone();
        let mut checkpoint = Log {
            heads: log.heads.clone(),
            pending: log.heads.keys().cloned().collect(),
            ..Default::default()
        };
        let mut parts = Vec::new();
        while !checkpoint.pending.is_empty() {
            let part = checkpoint.batch(area, 16 * 1024 * 1024 - 1024)?;
            for key in part.changes.keys() {
                checkpoint.pending.remove(key);
            }
            parts.push(part);
        }
        if parts.is_empty() || parts.len() >= old.len() {
            return Ok(());
        }
        (self.report)(Progress::Checkpoint);
        index.dirty(self, area)?;
        let mut saved = BTreeSet::new();
        for part in parts {
            let plain = secrets::MasterPassword::new(serde_json::to_string(&part)?);
            let bytes = secrets::seal_backup(&self.password, plain.as_bytes())?;
            let id = self.storage.put_change(self.paths, area, &bytes).await?;
            let remote = self.storage.get_change(area, &id).await?;
            ensure!(
                decode(&self.password, area, &remote)? == part.changes,
                "Checkpoint validation failed"
            );
            saved.insert(id);
        }
        // Persist the verified checkpoint time even if deletion is denied.
        // Otherwise each background retry could add yet another checkpoint.
        check.checkpoint = now;
        check.sent += saved.len();
        checks::write(self.db, &checks::Check::key(&self.target, area), check)?;
        // A concurrent writer can create new objects at any point. Never
        // delete by prefix, age or a second listing.
        for id in old.difference(&saved) {
            self.storage.retire_change(area, id).await?;
        }
        check.retired += old.difference(&saved).count();
        log.seen = saved;
        log::info!(
            "Private sync {area}: checkpoint verified, {} batches replaced by {}",
            old.len(),
            log.seen.len()
        );
        Ok(())
    }
}
