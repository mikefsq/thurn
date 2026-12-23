//! Local scheduling authority. Maildir and the server
//! can rebuild the message index, but neither can create an outbox entry.
use super::{Store, lock_account, sha_hex};
use crate::Paths;
use crate::model::mail::{DraftSchedule, DraftSource, MessageOrigin};
use crate::platform::{filesystem, permissions};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OptionalExtension, params};
use std::fs;
use std::path::{Path, PathBuf};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS outbox (
    account TEXT NOT NULL, draft_id TEXT NOT NULL, digest TEXT NOT NULL, send_at INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('scheduled','claimed','review','uncertain','accepted')),
    parent_account TEXT, parent_digest TEXT,
    answer_account TEXT, answer_folder TEXT, answer_id TEXT,
    sent_id TEXT, route TEXT, file_sent INTEGER NOT NULL DEFAULT 0,
    filed INTEGER NOT NULL DEFAULT 0, answered INTEGER NOT NULL DEFAULT 0, removed INTEGER NOT NULL DEFAULT 0,
    retry_at INTEGER NOT NULL DEFAULT 0,
    UNIQUE(parent_account, parent_digest), PRIMARY KEY(account, draft_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS outbox_due ON outbox(account,state,send_at);
CREATE TRIGGER IF NOT EXISTS outbox_state_changed AFTER UPDATE OF state ON outbox BEGIN
    INSERT INTO changes(message) SELECT m.id FROM messages m JOIN folders f ON f.id=m.folder_id
    WHERE m.message_id=new.draft_id AND f.account=new.account AND f.special='drafts';
END;
CREATE TRIGGER IF NOT EXISTS outbox_removed AFTER DELETE ON outbox BEGIN
    INSERT INTO changes(message) SELECT m.id FROM messages m JOIN folders f ON f.id=m.folder_id
    WHERE m.message_id=old.draft_id AND f.account=old.account AND f.special='drafts';
END;";

/// Work left after the server accepts a scheduled message.
pub(crate) enum CleanupStep { Filed, Answered, Removed }

impl Store {
    /// Scheduled sends and other local recovery records removed with an account.
    pub(crate) fn outbox_counts(&self, account: &str) -> Result<(i64, i64)> {
        Ok(self.db.query_row(
            "SELECT count(*) FILTER (WHERE state='scheduled'), count(*) FILTER (WHERE state!='scheduled')
             FROM outbox WHERE account=?1", [account], |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    /// Only list drafts with an active local schedule and unchanged contents.
    pub fn scheduled_messages(&self) -> Result<Vec<i64>> {
        let mut stmt = self.db.prepare(
            "SELECT m.id FROM outbox o JOIN messages m ON m.message_id=o.draft_id AND m.sha256=o.digest
             JOIN folders f ON m.folder_id=f.id AND f.account=o.account
             WHERE o.state='scheduled' AND f.special='drafts' AND m.body_state=1 ORDER BY o.send_at, m.id"
        )?;
        Ok(stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn outbox_status(
        &self,
        account: &str,
        key: Option<&str>,
        hash: Option<&str>,
        header: Option<DraftSchedule>,
    ) -> rusqlite::Result<Option<DraftSchedule>> {
        let row = self
            .db
            .query_row(
                "SELECT state, digest, send_at FROM outbox WHERE account=?1 AND draft_id=?2",
                params![account, key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)),
            )
            .optional()?;
        Ok(match row {
            Some((state, _, _)) if state == "claimed" => Some(DraftSchedule::Submitting),
            Some((state, _, _)) if state == "accepted" => Some(DraftSchedule::Accepted),
            Some((state, _, _)) if state == "uncertain" => Some(DraftSchedule::Uncertain),
            Some((state, digest, at))
                if state == "scheduled" && Some(digest.as_str()) == hash && header == Some(DraftSchedule::Scheduled(at)) =>
            {
                header
            }
            _ => header.map(|_| DraftSchedule::NeedsReview),
        })
    }

    /// Cancellation and a sender’s claim compete for the same write lock.
    /// Return the answered message, and the draft ID if an uncertain send left staged files.
    pub(crate) fn release_draft(&self, source: &DraftSource, id: i64, header: Option<DraftSchedule>,
        reviewed_uncertain: bool) -> Result<(Option<i64>, Option<String>)> {
        let released = self.durably(|s| {
            ensure!(
                s.source_draft(source)? == Some(id),
                "Draft changed or is incomplete. Download it and reopen it in Drafts."
            );
            let status = s.outbox_status(&source.account, source.message_id.as_deref(), Some(&source.digest), header)?;
            match status {
                Some(state @ (DraftSchedule::Submitting | DraftSchedule::Accepted)) => bail!("{}", state.notice().unwrap()),
                Some(DraftSchedule::Uncertain) if !reviewed_uncertain => bail!("{}", DraftSchedule::Uncertain.notice().unwrap()),
                _ => {}
            }
            let staged = match status {
                Some(DraftSchedule::Uncertain) => Some(source.message_id.clone().context("Missing outbox Message-ID")?),
                _ => None,
            };
            let answers = s.answer_target(&source.account, source.message_id.as_deref())?.1;
            s.db.execute(
                "DELETE FROM outbox WHERE account=?1 AND draft_id=?2 AND state IN ('scheduled','review','uncertain')",
                params![source.account, source.message_id],
            )?;
            Ok((answers, staged))
        })?;
        self.signal(Self::OUTBOX_SIGNAL);
        Ok(released)
    }

    /// Temporarily require full durability for this transaction.
    fn durably<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let old: i64 = self.db.pragma_query_value(None, "synchronous", |r| r.get(0))?;
        self.db.pragma_update(None, "synchronous", "FULL")?;
        let result = self.transaction(f);
        if let Err(e) = self.db.pragma_update(None, "synchronous", old) {
            log::warn!("could not restore the index's synchronous setting: {e}");
        }
        result
    }

    pub(crate) fn claim(&self, account: &str, key: &str) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE outbox SET state='claimed',retry_at=0 WHERE account=?1 AND draft_id=?2 AND state='scheduled'
               AND send_at<=?3 AND retry_at<=?3 AND EXISTS (SELECT 1 FROM messages m JOIN folders f ON f.id=m.folder_id
               WHERE f.account=outbox.account AND f.special='drafts' AND m.message_id=outbox.draft_id
               AND m.sha256=outbox.digest AND m.body_state=1)",
            params![account, key, jiff::Timestamp::now().as_second()],
        )? == 1)
    }

    /// Within the caller’s transaction, replace only schedules that can still be cancelled.
    pub(crate) fn register_schedule(&self, draft: &DraftSource, at: i64, answers: Option<i64>, replaces: Option<&DraftSource>) -> Result<()> {
        if let Some(parent) = replaces {
            let earlier: Option<(String, String, String)> = self
                .db
                .query_row(
                    "SELECT account, draft_id, state FROM outbox WHERE parent_account=?1 AND parent_digest=?2",
                    params![parent.account, parent.digest],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some((account, key, state)) = earlier {
                match state.as_str() {
                    "scheduled" | "review" => {
                        self.db.execute(
                            "DELETE FROM outbox WHERE account=?1 AND draft_id=?2 AND state=?3",
                            params![account, key, state],
                        )?;
                    }
                    "claimed" => bail!("This draft was already scheduled ({key}) and is being sent now. Check Sent before scheduling it again."),
                    "accepted" => bail!("This draft was already scheduled ({key}) and has been sent. Check Sent before scheduling it again."),
                    _ => bail!(
                        "This draft was already scheduled ({key}) and may have been sent. Check Sent and the outgoing server, then open that version in Drafts to release it."
                    ),
                }
            }
        }
        self.db.execute(
            "INSERT INTO outbox(account,draft_id,digest,send_at,state,answer_account,answer_folder,answer_id,parent_account,parent_digest)
            SELECT ?1,?2,?3,?4,'scheduled',f.account,f.name,m.message_id,?6,?7 FROM (SELECT 1)
            LEFT JOIN messages m ON m.id=?5 LEFT JOIN folders f ON f.id=m.folder_id",
            params![
                draft.account,
                draft.message_id,
                draft.digest,
                at,
                answers,
                replaces.map(|s| &s.account),
                replaces.map(|s| &s.digest)
            ],
        )?;
        Ok(())
    }

    pub(crate) fn source_draft(&self, source: &DraftSource) -> Result<Option<i64>> {
        let (count, id): (i64, Option<i64>) = self.db.query_row(
            "SELECT count(*), min(m.id)
            FROM messages m JOIN folders f ON f.id=m.folder_id WHERE f.account=?1 AND f.special='drafts'
            AND m.message_id IS ?2 AND m.sha256=?3 AND m.body_state=1",
            params![source.account, source.message_id, source.digest],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(count <= 1, "Several Drafts entries match this message");
        Ok(id)
    }

    /// Return the original Message-ID, matching row, and whether its folder awaits reindexing.
    /// Prefer the recorded folder before searching elsewhere in the account outside Drafts.
    pub(crate) fn answer_target(&self, account: &str, key: Option<&str>) -> Result<(Option<String>, Option<i64>, bool)> {
        Ok(self.db.query_row("SELECT o.answer_id, COALESCE((SELECT CASE WHEN count(*)=1 THEN min(m.id) END
                FROM messages m JOIN folders f ON f.id=m.folder_id WHERE f.account=o.answer_account AND f.name=o.answer_folder AND m.message_id=o.answer_id),
                (SELECT min(m.id) FROM messages m JOIN folders f ON f.id=m.folder_id
                WHERE f.account=o.answer_account AND f.special IS NOT 'drafts' AND m.message_id=o.answer_id)),
                EXISTS (SELECT 1 FROM folders f WHERE f.account=o.answer_account AND f.name=o.answer_folder AND f.uidvalidity=0)
                FROM outbox o WHERE account=?1 AND draft_id=?2",params![account,key],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?.unwrap_or_default())
    }

    /// Taking this lock must not discard anything before the deletion commits.
    pub(super) fn lock_outbox_for_removal(&self, paths: &Paths, account: &str) -> Result<super::AccountLock> {
        lock_account(&private_dir(paths)?, account)?.context("An outbox operation is in progress. Try again after it finishes.")
    }

    /// Only explicit purge may erase private copies retained after an uncertain send.
    pub(super) fn purge_outbox_files(&self, paths: &Paths, account: &str) -> Result<()> {
        let dir = private_dir(paths)?;
        let mut q = self.db.prepare("SELECT draft_id FROM outbox WHERE account=?1")?;
        for key in q.query_map([account], |r| r.get::<_, String>(0))? {
            let files = staged(&dir, account, &key?);
            if files.try_exists()? {
                fs::remove_dir_all(files)?;
            }
        }
        filesystem::sync_dir(&dir)?;
        Ok(())
    }

    pub(crate) fn save_scheduled(&self, draft: &DraftSource, at: i64, answers: Option<i64>, replaces: Option<&DraftSource>,
        raw: &[u8]) -> Result<Option<PathBuf>> {
        let saved = self.durably(|store| {
            if store.special_folder(&draft.account, "drafts")?.is_none() {
                return Ok(None);
            }
            store.register_schedule(draft, at, answers, replaces)?;
            store.deliver_local(&draft.account, "drafts", raw, super::DRAFT | super::SEEN)
        })?;
        if saved.is_some() { self.signal(Self::OUTBOX_SIGNAL); }
        Ok(saved)
    }

    /// Outbox state must survive power loss for the whole life of a delivery worker.
    pub(crate) fn require_durability(&self) -> Result<()> {
        Ok(self.db.pragma_update(None, "synchronous", "FULL")?)
    }

    /// A claim found at the start of a run belongs to an interrupted submission.
    pub(crate) fn hold_interrupted_sends(&self, account: &str) -> Result<bool> {
        Ok(self.db.execute("UPDATE outbox SET state='uncertain' WHERE account=?1 AND state='claimed'", [account])? > 0)
    }

    /// Accepted jobs and due schedules: (draft ID, digest, state, send time).
    pub(crate) fn due_outbox(&self, account: &str) -> Result<Vec<(String, String, String, i64)>> {
        let mut q = self.db.prepare(
            "SELECT draft_id,digest,state,send_at FROM outbox WHERE account=?1 AND
            (state='accepted' OR (state='scheduled' AND send_at<=?2 AND retry_at<=?2)) ORDER BY send_at",
        )?;
        Ok(q.query_map(params![account, jiff::Timestamp::now().as_second()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn hold_for_review(&self, account: &str, key: &str) -> Result<()> {
        self.db.execute("UPDATE outbox SET state='review' WHERE account=?1 AND draft_id=?2", params![account, key])?;
        Ok(())
    }

    pub(crate) fn hold_refused(&self, account: &str, key: &str) -> Result<()> {
        self.db.execute(
            "UPDATE outbox SET state='review' WHERE account=?1 AND draft_id=?2 AND state='claimed'",
            params![account, key],
        )?;
        Ok(())
    }

    /// Publish the deadline with the state transition. The original
    /// send_at must continue to match the signed-off draft bytes.
    pub(crate) fn retry_send(&self, account: &str, key: &str, at: i64) -> Result<()> {
        self.db.execute(
            "UPDATE outbox SET state='scheduled',retry_at=?3
             WHERE account=?1 AND draft_id=?2 AND state='claimed'",
            params![account, key, at],
        )?;
        Ok(())
    }

    pub(crate) fn hold_uncertain(&self, account: &str, key: &str) -> Result<()> {
        self.db.execute("UPDATE outbox SET state='uncertain' WHERE account=?1 AND draft_id=?2", params![account, key])?;
        Ok(())
    }

    pub(crate) fn accept_send(&self, account: &str, key: &str, route: &str, file_copy: bool,
        origin: Option<&MessageOrigin>, sent_id: &str) -> Result<()> {
        self.transaction(|s| {
            s.db.execute(
                "UPDATE outbox SET state='accepted', route=?3, file_sent=?4 WHERE account=?1 AND draft_id=?2",
                params![account, key, route, file_copy],
            )?;
            if let Some(origin) = origin {
                s.record_sent_action(origin, account, sent_id)?;
            }
            Ok(())
        })
    }

    pub(crate) fn set_sent_id(&self, source: &DraftSource, sent_id: &str) -> Result<()> {
        self.db.execute(
            "UPDATE outbox SET sent_id=?3 WHERE account=?1 AND draft_id=?2",
            params![source.account, source.message_id, sent_id],
        )?;
        Ok(())
    }

    /// Progress of an accepted send: (sent ID, file a copy, filed, answered, removed).
    pub(crate) fn send_progress(&self, account: &str, key: &str) -> Result<(String, bool, bool, bool, bool)> {
        Ok(self.db.query_row(
            "SELECT sent_id,file_sent,filed,answered,removed FROM outbox WHERE account=?1 AND draft_id=?2 AND state='accepted'",
            params![account, key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?)
    }

    pub(crate) fn finish_step(&self, account: &str, key: &str, step: CleanupStep) -> Result<()> {
        let sql = match step {
            CleanupStep::Filed => "UPDATE outbox SET filed=1 WHERE account=?1 AND draft_id=?2",
            CleanupStep::Answered => "UPDATE outbox SET answered=1 WHERE account=?1 AND draft_id=?2",
            CleanupStep::Removed => "UPDATE outbox SET removed=1 WHERE account=?1 AND draft_id=?2",
        };
        self.db.execute(sql, params![account, key])?;
        Ok(())
    }

    /// Rows for this draft in a folder: (all, with downloaded bytes).
    pub(crate) fn draft_copies(&self, folder: i64, key: &str) -> Result<(i64, i64)> {
        Ok(self.db.query_row(
            "SELECT count(*), coalesce(sum(body_state<>0),0) FROM messages WHERE folder_id=?1 AND message_id=?2",
            params![folder, key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    pub(crate) fn forget_accepted(&self, account: &str, key: &str) -> Result<()> {
        self.db.execute(
            "DELETE FROM outbox WHERE account=?1 AND draft_id=?2 AND state='accepted'",
            params![account, key],
        )?;
        Ok(())
    }
}

/// Claimed jobs need recovery, accepted jobs still need filing. Review and
/// uncertain jobs require explicit user action.
pub(crate) fn next_due(store: &Store, account: &str) -> Result<Option<i64>> {
    Ok(store.db.query_row(
        "SELECT min(CASE WHEN state='scheduled' THEN max(send_at,retry_at) ELSE 0 END)
         FROM outbox WHERE account=?1 AND state IN ('scheduled','claimed','accepted')",
        [account], |r| r.get(0),
    )?)
}

pub(crate) fn private_dir(paths: &Paths) -> Result<PathBuf> {
    let dir = paths.data_dir.join("outbox");
    permissions::private_dir().recursive(true).create(&dir)?;
    filesystem::sync_dir(&paths.data_dir)?;
    Ok(dir)
}

pub(crate) fn staged(dir: &Path, account: &str, key: &str) -> PathBuf {
    dir.join(sha_hex(format!("{account}\0{key}").as_bytes()))
}
