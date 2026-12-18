//! The UID alone is reusable. Carry its owner across every network wait.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityKind {
    Imap,
    Remote,
    Graph,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteIdentity {
    Imap { uidvalidity: u32 },
    Remote { rid: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedTarget {
    pub id: i64,
    pub folder: i64,
    pub name: String,
    pub uid: u32,
    pub identity: RemoteIdentity,
}

impl CapturedTarget {
    pub(crate) fn rid(&self) -> Result<&str> {
        match &self.identity {
            RemoteIdentity::Remote { rid } => Ok(rid),
            _ => anyhow::bail!("Missing remote message ID"),
        }
    }

    pub(crate) fn epoch(&self) -> Result<u32> {
        match self.identity {
            RemoteIdentity::Imap { uidvalidity } if uidvalidity != 0 => Ok(uidvalidity),
            _ => anyhow::bail!("Missing IMAP UIDVALIDITY. Sync this folder first."),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum EditDelta {
    Flags(u8, u8),
    Keywords(Vec<String>, Vec<String>),
}

pub(crate) type KeywordEdit = (CapturedTarget, Vec<String>, Vec<String>);
type PendingCopy = (CapturedTarget, String, Option<(u32, u32)>);

impl Store {
    pub(super) fn capture_from(db: &Connection, id: i64, kind: IdentityKind) -> Result<Option<CapturedTarget>> {
        let mut q = db.prepare_cached(
            "SELECT m.folder_id, f.name, m.uid, f.uidvalidity, r.rid FROM messages m
             JOIN folders f ON f.id=m.folder_id LEFT JOIN remote_ids r ON r.folder_id=m.folder_id AND r.uid=m.uid
             WHERE m.id=?1",
        )?;
        Ok(q.query_row([id], |r| {
            let identity = if kind == IdentityKind::Imap {
                RemoteIdentity::Imap { uidvalidity: r.get(3)? }
            } else {
                let Some(rid) = r.get(4)? else { return Ok(None) };
                RemoteIdentity::Remote { rid }
            };
            Ok(Some(CapturedTarget {
                id,
                folder: r.get(0)?,
                name: r.get(1)?,
                uid: r.get(2)?,
                identity,
            }))
        })
        .optional()?
        .flatten())
    }

    pub fn capture(&self, id: i64, kind: IdentityKind) -> Result<Option<CapturedTarget>> {
        Self::capture_from(&self.db, id, kind)
    }

    pub fn capture_uids(&self, folder: i64, uids: &[u32], kind: IdentityKind) -> Result<HashMap<u32, CapturedTarget>> {
        let tx = self.db.unchecked_transaction()?;
        let mut targets = HashMap::new();
        for id in self.ids_for_uids(folder, uids)? {
            if let Some(t) = self.capture(id, kind)? {
                targets.insert(t.uid, t);
            }
        }
        tx.commit()?;
        Ok(targets)
    }

    pub(crate) fn still_current(&self, t: &CapturedTarget) -> Result<bool> {
        let kind = match t.identity {
            RemoteIdentity::Imap { .. } => IdentityKind::Imap,
            RemoteIdentity::Remote { .. } => IdentityKind::Remote,
        };
        Ok(self.capture(t.id, kind)?.as_ref() == Some(t))
    }

    pub fn store_body_for(&self, t: &CapturedTarget, raw: &[u8], partial: bool) -> Result<bool> {
        if self.db.is_autocommit() {
            return self.transaction(|s| s.store_body_for(t, raw, partial));
        }
        if !self.still_current(t)? {
            return Ok(false);
        }
        self.store_message(t.folder, t.uid, raw, partial)?;
        Ok(true)
    }

    /// Advance only the baseline covered by a successful server command.
    pub(crate) fn ack(&self, targets: &[CapturedTarget], delta: &EditDelta) -> Result<()> {
        if targets.is_empty() {
            return Ok(());
        }
        self.transaction(|s| {
            for t in targets {
                if !s.still_current(t)? {
                    continue;
                }
                match delta {
                    EditDelta::Flags(add, rem) => {
                        s.db.prepare_cached("UPDATE messages SET synced_flags=(synced_flags | ?2) & ~?3 WHERE id=?1")?
                            .execute(params![t.id, add, rem])?;
                    }
                    EditDelta::Keywords(add, rem) => {
                        let base: String =
                            s.db.query_row("SELECT synced_keywords FROM messages WHERE id=?1", [t.id], |r| r.get(0))?;
                        let mut set: std::collections::BTreeSet<_> = base.split_whitespace().collect();
                        set.extend(add.iter().map(String::as_str));
                        for k in rem {
                            set.remove(k.as_str());
                        }
                        let result = set.into_iter().collect::<Vec<_>>().join(" ");
                        s.db.execute("UPDATE messages SET synced_keywords=?2 WHERE id=?1", params![t.id, result])?;
                    }
                }
            }
            Ok(())
        })
    }
}

impl Store {
    pub(crate) fn copy_pending(&self, id: i64) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT EXISTS(SELECT 1 FROM imap_moves WHERE message=?1)", [id], |r| r.get(0))?)
    }

    /// Even a crash immediately after COPY must not allow an automatic retry.
    pub(crate) fn begin_copy(&self, t: &CapturedTarget, to: &str, explicit: bool) -> Result<bool> {
        self.transaction(|s| {
            anyhow::ensure!(s.still_current(t)?, "Source changed before COPY");
            Ok(s.db.execute(
                "INSERT INTO imap_moves(message,source,epoch,uid,destination,state) VALUES(?1,?2,?3,?4,?5,'copying')
                 ON CONFLICT(message) DO UPDATE SET destination=?5,state='copying',dest_epoch=NULL,dest_uid=NULL
                 WHERE state='held' AND ?6 AND source=?2 AND epoch=?3 AND uid=?4",
                params![t.id, t.name, t.epoch()?, t.uid, to, explicit],
            )? == 1)
        })
    }

    pub(crate) fn record_copy(&self, id: i64, location: Option<(u32, u32)>) -> Result<()> {
        let (epoch, uid) = location.unzip();
        let n = self.db.execute(
            "UPDATE imap_moves SET state=CASE WHEN ?2 IS NULL THEN 'held' ELSE 'copied' END,
            dest_epoch=?2,dest_uid=?3 WHERE message=?1",
            params![id, epoch, uid],
        )?;
        anyhow::ensure!(n == 1, "Source changed during COPY");
        Ok(())
    }

    pub(crate) fn unfinished_copies(&self, account: &str) -> Result<Vec<PendingCopy>> {
        let mut q = self.db.prepare(
            "SELECT j.message, m.folder_id, j.source, j.epoch, j.uid, j.destination, j.dest_epoch, j.dest_uid
             FROM imap_moves j JOIN messages m ON m.id=j.message JOIN folders f ON f.id=m.folder_id
             WHERE f.account=?1 AND j.state!='held'",
        )?;
        Ok(q.query_map([account], |r| {
            Ok((
                CapturedTarget {
                    id: r.get(0)?,
                    folder: r.get(1)?,
                    name: r.get(2)?,
                    uid: r.get(4)?,
                    identity: RemoteIdentity::Imap { uidvalidity: r.get(3)? },
                },
                r.get(5)?,
                r.get::<_, Option<u32>>(6)?.zip(r.get(7)?),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::maildir_tests::fixture;

    #[test]
    fn keyword_read_modify_write_excludes_a_second_writer() -> Result<()> {
        for merge in [false, true] {
            let (_dir, ctx, mut db, folder, _, _) = fixture();
            db.insert_headers(folder, &[parse_header(1, b"Subject: test\r\n\r\n", None, 20, 0)])?;
            let id = db.max_message_id()?;
            let other = Store::open(&ctx.paths)?;
            other.db.busy_timeout(std::time::Duration::ZERO)?;
            KEYWORD_PAUSE.set(Some(Box::new(move || {
                let err = other.set_keyword(id, "$b", true).unwrap_err();
                assert_eq!(
                    err.downcast_ref::<rusqlite::Error>().and_then(|e| e.sqlite_error_code()),
                    Some(rusqlite::ErrorCode::DatabaseBusy)
                );
            })));
            if merge {
                db.merge_keywords(folder, &[(1, "$a".into())], IdentityKind::Imap, |_| true)?;
            } else {
                db.set_keyword(id, "$a", true)?;
            }
            assert!(KEYWORD_PAUSE.take().is_none());
            Store::open(&ctx.paths)?.set_keyword(id, "$b", true)?;
            let tags: String = db.db.query_row("SELECT keywords FROM messages WHERE id=?1", [id], |r| r.get(0))?;
            assert_eq!(tags, "$a $b");
            let pending = db.merge_keywords(folder, &[], IdentityKind::Imap, |_| true)?;
            assert_eq!(pending[0].1, if merge { vec!["$b"] } else { vec!["$a", "$b"] });
        }
        Ok(())
    }

    #[test]
    fn graph_last_verb_and_local_only_tag_converge_without_writes() -> Result<()> {
        let (_dir, _, mut db, folder, _, _) = fixture();
        let uid = db.uid_for(folder, "r1")?;
        db.insert_headers(folder, &[parse_header(uid, b"Subject: test\r\n\r\n", None, 20, 0)])?;
        let id = db.max_message_id()?;
        db.set_keyword(id, "local", true)?;
        db.set_flag(id, ANSWERED | FORWARDED, true)?;
        let kind = IdentityKind::Graph;
        let t = db.capture(id, kind)?.unwrap();
        assert_eq!(db.merge_flags(folder, &[], kind)?, [(t.clone(), FORWARDED, 0)]);
        db.ack(&[t], &EditDelta::Flags(FORWARDED, 0))?;
        let before = db.db.total_changes();
        for _ in 0..2 {
            assert!(db.merge_flags(folder, &[(uid, FORWARDED)], kind)?.is_empty());
            assert!(
                db.merge_keywords(folder, &[(uid, String::new())], kind, |k| k != "local")?
                    .is_empty()
            );
        }
        assert_eq!(db.db.total_changes(), before);
        let state: (u8, u8, String, String) = db.db.query_row(
            "SELECT flags,synced_flags,keywords,synced_keywords FROM messages WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(state, (ANSWERED | FORWARDED, FORWARDED, "local".into(), String::new()));
        Ok(())
    }

    #[test]
    fn unrepresentable_maildir_flags_stay_local() -> Result<()> {
        for (kind, flag) in [(IdentityKind::Graph, DRAFT), (IdentityKind::Remote, DELETED)] {
            let (_dir, _, mut db, folder, _, _) = fixture();
            let uid = db.uid_for(folder, "r1")?;
            db.insert_headers(folder, &[parse_header(uid, b"Subject: test\r\n\r\n", None, 20, 0)])?;
            let id = db.max_message_id()?;
            db.set_flag(id, flag | SEEN, true)?;
            let pending = db.merge_flags(folder, &[], kind)?;
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].1, SEEN);
            db.ack(&[pending[0].0.clone()], &EditDelta::Flags(SEEN, 0))?;
            assert!(db.merge_flags(folder, &[(uid, SEEN)], kind)?.is_empty());
            assert_eq!(db.row(id)?.unwrap().flags, flag | SEEN);
        }
        Ok(())
    }

    #[test]
    fn changed_remote_id_invalidates_body_and_ack_even_on_same_row() -> Result<()> {
        let (_dir, _, mut db, folder, _, _) = fixture();
        let uid = db.uid_for(folder, "r1")?;
        db.insert_headers(folder, &[parse_header(uid, b"Subject: test\r\n\r\n", None, 20, 0)])?;
        let id = db.max_message_id()?;
        let old = db.capture(id, IdentityKind::Remote)?.unwrap();
        db.db
            .execute("UPDATE remote_ids SET rid='r2' WHERE folder_id=?1 AND uid=?2", params![folder, uid])?;
        assert!(!db.store_body_for(&old, b"Subject: stale\r\n\r\ntext", false)?);
        db.ack(&[old], &EditDelta::Flags(SEEN, 0))?;
        assert!(db.load_body(id)?.is_none());
        assert!(db.merge_flags(folder, &[], IdentityKind::Remote)?.is_empty());
        Ok(())
    }
}
