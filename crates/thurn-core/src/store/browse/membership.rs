//! Cache membership per exact set of folders. A reply can belong to a
//! conversation in All Inboxes and be a singleton in the individual inbox.
//! Save one root ordering per scope. Date order works in both directions.
//! Read flags always come from the live snapshot.
use super::{Browse, SortKey, build_groups, edits::Edit, ids};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;
use std::time::Duration;

fn busy_reason(error: &anyhow::Error) -> Option<&'static str> {
    let rusqlite::Error::SqliteFailure(code, _) = error.downcast_ref::<rusqlite::Error>()? else {
        return None;
    };
    match code.extended_code {
        rusqlite::ffi::SQLITE_BUSY => Some("SQLITE_BUSY (5)"),
        rusqlite::ffi::SQLITE_BUSY_SNAPSHOT => Some("SQLITE_BUSY_SNAPSHOT (517)"),
        _ => None,
    }
}

/// Delay before replaying from the last committed list position. The caller
/// must release the entire read snapshot before waiting or trying again.
pub fn thread_patch_retry(error: &anyhow::Error, retries: usize) -> Option<Duration> {
    let reason = busy_reason(error)?;
    let Some(&ms) = [25, 75, 200].get(retries) else {
        log::debug!("Thread cache: {reason} after {retries} retries, rebuilding privately");
        return None;
    };
    log::debug!("Thread cache: {reason}, retry {} in {ms} ms", retries + 1);
    Some(Duration::from_millis(ms))
}

pub(in crate::store) const THREAD_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS thread_views(
    id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT UNIQUE NOT NULL, seq INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS thread_order(
    view_id INTEGER PRIMARY KEY REFERENCES thread_views ON DELETE CASCADE,
    seq INTEGER NOT NULL, revision INTEGER NOT NULL, ordering TEXT NOT NULL, n INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS thread_roots(
    view_id INTEGER NOT NULL REFERENCES thread_order ON DELETE CASCADE,
    pos INTEGER NOT NULL, id INTEGER NOT NULL,
    PRIMARY KEY(view_id,pos)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS thread_members(
    view_id INTEGER NOT NULL REFERENCES thread_views ON DELETE CASCADE,
    id INTEGER NOT NULL, root INTEGER NOT NULL, ord INTEGER NOT NULL, depth INTEGER NOT NULL,
    PRIMARY KEY(view_id,id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS thread_root_by_id ON thread_roots(view_id,id);
CREATE INDEX IF NOT EXISTS thread_by_root ON thread_members(view_id,root,ord);
CREATE TABLE IF NOT EXISTS thread_tokens(
    view_id INTEGER NOT NULL REFERENCES thread_views ON DELETE CASCADE,
    referrer INTEGER NOT NULL, token TEXT NOT NULL,
    PRIMARY KEY(view_id,referrer,token)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS thread_by_token ON thread_tokens(view_id,token);
CREATE TRIGGER IF NOT EXISTS thread_forget_folder BEFORE DELETE ON folders BEGIN
    DELETE FROM thread_views WHERE instr(','||scope||',', ','||old.id||',')>0;
END;";

pub(super) enum Publish {
    Build,
    Repair {
        view: i64,
        prior: i64,
        touched: HashSet<i64>,
    },
}

impl Browse {
    fn ordering(&self) -> String {
        if self.sort == SortKey::Date {
            "Date".to_owned()
        } else {
            format!("{:?}:{}", self.sort, self.ascending)
        }
    }

    // Read the published order and membership in place. Do not pin a WAL
    // snapshot across GTK events. A replaced order must never supply rows
    // for an old view, even if it has the same number of messages.
    fn reuse_order(&self, view: i64, prior: i64) -> Result<Option<usize>> {
        let ordering = self.ordering();
        let Some((n, first, ordering)) = self.saved_order(view, prior, &ordering)? else { return Ok(None) };
        self.attach_order(view, prior, n, first, &ordering)?;
        Ok(Some(n as usize))
    }

    fn attach_order(&self, view: i64, prior: i64, n: i64, first: i64, ordering: &str) -> Result<()> {
        let db = &self.store.db;
        let pos = if self.reverse_cached() { format!("{} - pos", 2 * first + n - 1) } else { "pos".into() };
        // Only optimistic read flags are private. Membership, tokens and
        // positions stay on disk. The ordering string is an internal enum.
        db.execute_batch(&format!("
            CREATE TEMP VIEW current_order AS SELECT view_id FROM main.thread_order
              WHERE view_id={view} AND seq={prior} AND ordering='{ordering}' AND n={n};
            CREATE TEMP VIEW roots AS SELECT {pos} AS pos,pos AS source_pos,id
              FROM main.thread_roots WHERE view_id=(SELECT view_id FROM current_order);
            CREATE TEMP TABLE IF NOT EXISTS read_edits(id INTEGER PRIMARY KEY,unread INTEGER NOT NULL);
            CREATE TEMP VIEW members AS SELECT c.id,c.root,c.ord,c.depth,
              coalesce((SELECT unread FROM read_edits WHERE id=c.id),
                       (SELECT (flags & 1)=0 FROM main.messages WHERE id=c.id),0) AS unread
              FROM main.thread_members c WHERE c.view_id=(SELECT view_id FROM current_order);
            CREATE TEMP VIEW groups AS SELECT root,count(*) AS n FROM members GROUP BY root;
        "))?;
        Ok(())
    }

    pub(super) fn reverse_cached(&self) -> bool {
        self.sort == SortKey::Date && self.ascending
    }

    // DateOffset distinguishes non-1-based positions from caches understood
    // by earlier binaries. They can rebuild these using the saved membership.
    fn saved_order(&self, view: i64, seq: i64, order: &str) -> Result<Option<(i64, i64, String)>> {
        Ok(self
            .store
            .db
            .query_row(
                "SELECT n,coalesce((SELECT min(pos) FROM thread_roots WHERE view_id=?1),1),ordering
             FROM thread_order WHERE view_id=?1 AND seq=?2
             AND (ordering=?3 OR (?3='Date' AND ordering='DateOffset'))
             AND (?3='Date' OR revision=?4)
             AND n=(SELECT count(*) FROM thread_roots WHERE view_id=?1)
             AND n=coalesce((SELECT max(pos) FROM thread_roots WHERE view_id=?1)
                           -(SELECT min(pos) FROM thread_roots WHERE view_id=?1)+1,0)",
                params![view, seq, order, self.revision],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    // Let the same bounded editor that handles live lists operate on one
    // persisted scope. All views and triggers are local to this connection.
    // The surrounding read transaction ensures a concurrent change makes
    // the write fail with BUSY_SNAPSHOT instead of publishing stale rows.
    fn patch_order(
        &self, view: i64, roots: usize, first: i64, changed: &HashSet<i64>, seq: i64, revision: i64,
    ) -> Result<Option<Edit>> {
        let db = &self.store.db;
        db.execute_batch("SAVEPOINT patch_order")?;
        let result = (|| -> Result<Option<Edit>> {
            if self.shared {
                // Swap the read views for the bounded editor inside the same
                // savepoint. Keep this connection's optimistic flags intact.
                db.execute_batch("DROP VIEW temp.groups; DROP VIEW temp.members;
                                  DROP VIEW temp.roots; DROP VIEW temp.current_order")?;
            }
            db.execute_batch(&format!("
                CREATE TEMP VIEW roots AS SELECT pos,id FROM main.thread_roots WHERE view_id={view};
                CREATE TEMP TRIGGER root_add INSTEAD OF INSERT ON roots BEGIN
                  INSERT INTO thread_roots VALUES({view},new.pos,new.id);
                END;
                CREATE TEMP TRIGGER root_move INSTEAD OF UPDATE ON roots BEGIN
                  UPDATE thread_roots SET pos=new.pos WHERE view_id={view} AND pos=old.pos;
                END;
                CREATE TEMP TRIGGER root_drop INSTEAD OF DELETE ON roots BEGIN
                  DELETE FROM thread_roots WHERE view_id={view} AND pos=old.pos;
                END;
                CREATE TEMP VIEW members AS SELECT id,root,ord,depth,0 AS unread FROM main.thread_members WHERE view_id={view};
                CREATE TEMP TRIGGER member_add INSTEAD OF INSERT ON members BEGIN
                  INSERT INTO thread_members VALUES({view},new.id,new.root,new.ord,new.depth);
                END;
                CREATE TEMP TRIGGER member_drop INSTEAD OF DELETE ON members BEGIN
                  DELETE FROM thread_members WHERE view_id={view} AND id=old.id;
                END;
                CREATE TEMP VIEW wanted AS SELECT token,referrer FROM main.thread_tokens WHERE view_id={view};
                CREATE TEMP TRIGGER token_add INSTEAD OF INSERT ON wanted BEGIN
                  DELETE FROM thread_tokens WHERE view_id={view} AND token=new.token;
                  INSERT INTO thread_tokens VALUES({view},new.referrer,new.token);
                END;
                CREATE TEMP TRIGGER token_drop INSTEAD OF DELETE ON wanted BEGIN
                  DELETE FROM thread_tokens WHERE view_id={view} AND referrer=old.referrer AND token=old.token;
                END;
                CREATE TEMP TABLE groups(root INTEGER PRIMARY KEY, n INTEGER NOT NULL);
            "))?;
            let Some(mut edit) = self.edit_order(changed, false, Some((roots, first)))? else {
                return Ok(None);
            };
            db.execute_batch(
                "DROP VIEW temp.roots; DROP VIEW temp.members; DROP VIEW temp.wanted; DROP TABLE temp.groups",
            )?;
            let order = if edit.first == 1 { "Date" } else { "DateOffset" };
            db.execute("UPDATE thread_views SET seq=?1 WHERE id=?2", params![seq, view])?;
            db.execute(
                "UPDATE thread_order SET seq=?1, revision=?2, ordering=?3, n=?4 WHERE view_id=?5",
                params![seq, revision, order, edit.roots as i64, view],
            )?;
            if self.shared {
                edit.messages = self.store.folder_count(&self.folders)?;
                self.attach_order(view, seq, edit.roots as i64, edit.first, order)?;
                if self.reverse_cached() {
                    std::mem::swap(&mut edit.splice.prefix, &mut edit.splice.suffix);
                }
            }
            Ok(Some(edit))
        })();
        if !matches!(result, Ok(Some(_))) {
            db.execute_batch("ROLLBACK TO patch_order; RELEASE patch_order")?;
            if let Err(err) = result {
                if busy_reason(&err).is_some() {
                    // Retrying inside this snapshot can never fix BUSY_SNAPSHOT.
                    return Err(err);
                }
                log::debug!("Falling back to a private thread order: {err}");
            }
            return Ok(None);
        }
        db.execute_batch("RELEASE patch_order")?;
        result
    }

    pub(super) fn patch_live_order(&self, changed: &HashSet<i64>, seq: i64, revision: i64) -> Result<Option<Edit>> {
        let db = &self.store.db;
        if self.sort != SortKey::Date || db.is_readonly(rusqlite::MAIN_DB)? {
            return Ok(None);
        }
        // current_order checks that another connection hasn't replaced this
        // generation. refresh_since holds the snapshot through publication.
        let view = db.query_row("SELECT view_id FROM current_order", [], |r| r.get(0))?;
        self.patch_order(view, self.roots, self.first, changed, seq, revision)
    }

    /// The visible rows depend on the persisted order until the UI detaches it.
    pub fn uses_shared_order(&self) -> bool {
        self.shared
    }

    /// The GUI checks this before restoring a parked list backed by the shared order.
    pub fn order_available(&self) -> bool {
        !self.shared || self.store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM current_order)", [], |r| r.get(0)
        ).unwrap_or(false)
    }

    pub(super) fn load_membership(&mut self, scope: &str) -> Result<(usize, Option<Publish>, Option<usize>)> {
        // Initial opens run on the list worker. Re-read both watermarks and
        // the published generation, including arrivals during the backoff.
        let mut retries = 0;
        loop {
            let error = match self.load_membership_once(scope, true) {
                Err(err) if busy_reason(&err).is_some() => err,
                result => return result,
            };
            self.store.db.execute_batch("ROLLBACK")?;
            let delay = thread_patch_retry(&error, retries);
            if let Some(delay) = delay {
                std::thread::sleep(delay);
            }
            self.store.db.execute_batch("BEGIN")?;
            self.seq = self.store.change_seq()?;
            self.revision = self.store.folder_revision(&self.folders)?;
            if delay.is_none() {
                return self.load_membership_once(scope, false);
            }
            retries += 1;
        }
    }

    fn load_membership_once(&self, scope: &str, patch: bool) -> Result<(usize, Option<Publish>, Option<usize>)> {
        let db = &self.store.db;
        let cached: Option<(i64, i64, Option<i64>)> = db.query_row(
            "SELECT v.id,v.seq,o.revision FROM thread_views v
             LEFT JOIN thread_order o ON o.view_id=v.id AND o.seq=v.seq WHERE v.scope=?1",
            [ids(&self.folders)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?;
        // Unrelated accounts can advance or prune the global change log.
        // An exact folder revision proves membership is still current.
        if let Some((view, prior, revision)) = cached
            && let Some(changed) = self.thread_changes(prior, revision)?
        {
            if changed.is_empty() && let Some(n) = self.reuse_order(view, prior)? {
                return Ok((self.store.folder_count(&self.folders)?.saturating_sub(n), None, Some(n)));
            }
            if patch && !changed.is_empty() && self.sort == SortKey::Date && !db.is_readonly(rusqlite::MAIN_DB)?
                && let Some((n, first, _)) = self.saved_order(view, prior, "Date")?
                && self.patch_order(view, n as usize, first, &changed, self.seq, self.revision)?.is_some()
            {
                let roots = self.reuse_order(view, self.seq)?.ok_or_else(|| anyhow::anyhow!("Missing repaired order"))?;
                return Ok((self.store.folder_count(&self.folders)?.saturating_sub(roots), None, Some(roots)));
            }
            self.create_positions()?;
            // Deleted/moved members still take part in the old group while
            // finding the affected conversations. Regroup drops them afterward.
            db.execute(
                "INSERT INTO temp.members
                SELECT c.id,c.root,c.ord,c.depth,coalesce((m.flags & 1)=0,0)
                FROM thread_members c LEFT JOIN messages m ON m.id=c.id WHERE c.view_id=?1",
                [view],
            )?;
            db.execute(
                "INSERT INTO temp.groups SELECT root,count(*) FROM temp.members GROUP BY root",
                [],
            )?;
            db.execute(
                "INSERT INTO temp.wanted SELECT token,referrer FROM thread_tokens WHERE view_id=?1",
                [view],
            )?;
            let touched = if changed.is_empty() {
                Some(HashSet::new())
            } else {
                self.regroup(&changed, false, None)?.map(|r| r.touched)
            };
            if let Some(touched) = touched {
                let folded = db.query_row("SELECT coalesce(sum(n-1),0) FROM temp.groups", [], |r| {
                    r.get::<_, i64>(0)
                })? as usize;
                return Ok((folded, Some(Publish::Repair { view, prior, touched }), None));
            }
            db.execute_batch("DELETE FROM temp.members; DELETE FROM temp.groups; DELETE FROM temp.wanted")?;
        } else {
            self.create_positions()?;
        }
        Ok((build_groups(&self.store, scope)?, Some(Publish::Build), None))
    }

    fn thread_changes(&self, prior: i64, revision: Option<i64>) -> Result<Option<HashSet<i64>>> {
        if self.seq == prior || revision == Some(self.revision) {
            return Ok(Some(HashSet::new()));
        }
        let db = &self.store.db;
        let oldest: Option<i64> = db.query_row("SELECT min(seq) FROM changes", [], |r| r.get(0))?;
        if self.seq < prior || oldest.is_none_or(|s| s > prior + 1) {
            return Ok(None);
        }
        let folders = ids(&self.folders);
        let sql = format!(
            "SELECT DISTINCT message FROM changes c
            WHERE seq>?1 AND kind IN ('position','thread')
            AND (old_folder IN ({folders}) OR EXISTS(
                SELECT 1 FROM messages m WHERE m.id=c.message AND m.folder_id IN ({folders})))
            LIMIT 65"
        );
        let changed = db
            .prepare(&sql)?
            .query_map([prior], |r| r.get(0))?
            .collect::<rusqlite::Result<HashSet<i64>>>()?;
        Ok((changed.len() <= 64).then_some(changed))
    }
}

impl Publish {
    // Publish only after releasing the read snapshot. Never hold the writer
    // lock while reading headers, building conversations or sorting the list.
    pub(super) fn publish(self, b: &mut Browse) -> Result<()> {
        let ordering = b.ordering();
        let db = &mut b.store.db;
        if db.is_readonly(rusqlite::MAIN_DB)? {
            return Ok(());
        }
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let scope = ids(&b.folders);
        let (view, patch) = match self {
            Self::Build => {
                // A folder could have disappeared (and its id been reused)
                // between the read and write transactions.
                let valid: bool = tx.query_row(
                    &format!(
                        "SELECT
                    (SELECT count(*) FROM folders WHERE id IN ({scope}))=?1 AND
                    (SELECT coalesce(sum(revision),0) FROM folder_revisions WHERE folder IN ({scope}))=?2"
                    ),
                    params![b.folders.len() as i64, b.revision],
                    |r| r.get(0),
                )?;
                if !valid {
                    return Ok(());
                }
                tx.execute("DELETE FROM thread_views WHERE scope=?1", [&scope])?;
                tx.execute(
                    "INSERT INTO thread_views(scope,seq) VALUES(?1,?2)",
                    params![scope, b.seq],
                )?;
                let view = tx.last_insert_rowid();
                tx.execute(
                    "DELETE FROM thread_views WHERE id IN (
                    SELECT id FROM thread_views ORDER BY seq DESC,id DESC LIMIT -1 OFFSET 32)",
                    [],
                )?;
                (view, Some((String::new(), String::new())))
            }
            Self::Repair {
                view,
                prior,
                touched,
            } => {
                if tx.execute(
                    "UPDATE thread_views SET seq=?1 WHERE id=?2 AND seq=?3",
                    params![b.seq, view, prior],
                )? == 0
                {
                    return Ok(());
                }
                if touched.is_empty() {
                    (view, None)
                } else {
                    let changed = ids(&touched.into_iter().collect::<Vec<_>>());
                    let members = format!(" WHERE id IN ({changed})");
                    let tokens = format!(" WHERE referrer IN ({changed})");
                    tx.execute(&format!("DELETE FROM thread_members{members} AND view_id=?1"), [view])?;
                    tx.execute(&format!("DELETE FROM thread_tokens{tokens} AND view_id=?1"), [view])?;
                    (view, Some((members, tokens)))
                }
            }
        };
        if let Some((members, tokens)) = patch {
            tx.execute(
                &format!("INSERT INTO thread_members SELECT ?1,id,root,ord,depth FROM temp.members{members}"),
                [view],
            )?;
            tx.execute(
            &format!(
                "INSERT INTO thread_tokens SELECT ?1,referrer,token FROM temp.wanted{tokens} ORDER BY referrer,token"
            ),
            [view],
        )?;
        }
        tx.execute("DELETE FROM thread_order WHERE view_id=?1", [view])?;
        tx.execute(
            "INSERT INTO thread_order VALUES(?1,?2,?3,?4,?5)",
            params![view, b.seq, b.revision, ordering, b.roots as i64],
        )?;
        // Canonical descending date order avoids a second copy for reverse sorting.
        if b.sort == SortKey::Date && b.ascending {
            tx.execute(
                "INSERT INTO thread_roots SELECT ?1,?2+1-pos,id FROM temp.roots ORDER BY pos DESC",
                params![view, b.roots as i64],
            )?;
        } else {
            tx.execute(
                "INSERT INTO thread_roots SELECT ?1,pos,id FROM temp.roots ORDER BY pos",
                [view],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Paths,
        store::{Store, browse::SortKey, parse_header},
    };

    #[test]
    fn thread_patch_replays_after_busy_and_stale_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let mut writer = Store::open(&paths)?;
        let folder = writer.upsert_folder("a", "INBOX", None, None, true)?;
        let make = |uid| parse_header(uid, b"Subject: Test\r\n\r\n", Some(uid as i64), 20, 1);
        let open = || Browse::new(Store::open_browser(&paths)?, &[folder], true, None, &[]);
        writer.insert_headers(folder, &[make(1)])?;
        drop(open()?);
        let mut view = open()?;
        assert!(view.shared);
        let original = view.snapshot();
        writer.insert_headers(folder, &[make(2)])?;

        // A concurrent writer has the WAL write lock. The old view must
        // still be usable while GTK waits, with no read transaction pinned.
        writer.transaction(|_| {
            let err = view.refresh_since(original.0, &HashSet::new()).err().expect("busy writer");
            assert_eq!(busy_reason(&err), Some("SQLITE_BUSY (5)"));
            assert!(thread_patch_retry(&err, 0).is_some());
            assert!(thread_patch_retry(&err, 3).is_none());
            assert!(view.store.db.is_autocommit());
            assert_eq!(view.snapshot(), original);
            assert_eq!(view.root_page(0, 1)?[0].id, 1);
            Ok(())
        })?;

        // This time another delivery commits between reading the change log
        // and attempting the write. The old snapshot cannot be upgraded.
        let tx = view.store.db.unchecked_transaction()?;
        assert!(view.order_available());
        let seq = view.store.change_seq()?;
        let revision = view.store.folder_revision(&[folder])?;
        writer.insert_headers(folder, &[make(3)])?;
        let err = view.patch_live_order(&HashSet::from([2]), seq, revision).err().expect("stale snapshot");
        assert_eq!(busy_reason(&err), Some("SQLITE_BUSY_SNAPSHOT (517)"));
        assert!(thread_patch_retry(&err, 1).is_some());
        tx.rollback()?;
        assert_eq!(view.snapshot(), original);
        let (next, _, splice) = view.refresh_since(original.0, &HashSet::new())?.expect("live patch");
        assert!(splice.is_some());
        assert_eq!(next, writer.change_seq()?);
        assert_eq!(view.root_page(0, 3)?.iter().map(|r| r.id).collect::<Vec<_>>(), [3, 2, 1]);
        assert_eq!(open()?.snapshot(), view.snapshot());
        assert!(view.order_available());

        // Sustained contention on an initial open must still yield a full
        // private list, without invalidating the currently visible order.
        writer.insert_headers(folder, &[make(4)])?;
        writer.transaction(|_| {
            let private = open()?;
            assert!(!private.shared);
            assert_eq!(private.messages, 4);
            assert_eq!(private.root_page(0, 1)?[0].id, 4);
            assert!(view.order_available());
            Ok(())
        })?;
        assert!(open()?.shared);
        Ok(())
    }

    #[test]
    fn shared_date_repairs_keep_positions_and_rollback_distant_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let mut writer = Store::open(&paths)?;
        let folder = writer.upsert_folder("a", "INBOX", None, None, true)?;
        let make = |uid: u32| {
            let mut h = parse_header(uid, b"Subject: Test\r\n\r\n", Some(uid as i64), 20, 1);
            h.message_id = Some(format!("id{uid}"));
            h
        };
        writer.insert_headers(folder, &(1..=5000).map(make).collect::<Vec<_>>())?;
        let open = |asc| {
            Browse::new(
                Store::open_browser(&paths)?,
                &[folder],
                true,
                Some((SortKey::Date, asc)),
                &[],
            )
        };
        drop(open(false)?);
        let old = open(false)?;
        writer.insert_headers(folder, &[make(5001), make(5002)])?;
        let reverse = open(true)?;
        assert!(reverse.shared && !old.order_available());
        assert_eq!(
            reverse.root_page(4999, 3)?.iter().map(|s| s.id).collect::<Vec<_>>(),
            [5000, 5001, 5002]
        );
        assert_eq!(reverse.locate(5002)?, Some((5001, 5002, None)));
        assert_eq!(reverse.neighbor(Some(5001), true, false, false)?, Some(5002));
        assert_eq!(open(false)?.first, -1);
        assert_eq!(
            writer
                .db
                .query_row("SELECT pos FROM thread_roots WHERE id=1", [], |r| r.get::<_, i64>(0))?,
            5000
        );
        let mut reply = make(5003);
        reply.refs = "id5001".into();
        writer.insert_headers(folder, &[reply])?;
        let mut patched = open(false)?;
        assert!(patched.shared);
        assert_eq!(patched.root_page(0, 1)?[0].count, 2);
        assert_eq!(patched.locate(5001)?, Some((0, 5003, Some(0))));
        assert_eq!(patched.neighbor(Some(5003), true, false, true)?, Some(5002));
        // Measure just the cache update, excluding the delivery itself.
        let seq = writer.change_seq()?;
        writer.insert_headers(folder, &[make(5004)])?;
        writer.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        let before = patched.store.db.total_changes();
        let (seq, _, span) = patched.refresh_since(seq, &HashSet::new())?.expect("live prepend");
        let written = patched.store.db.total_changes() - before;
        let wal = std::fs::metadata(paths.db().with_extension("db-wal"))?.len();
        eprintln!("5,000 roots: live prepend changed {written} rows, WAL {wal} bytes");
        assert_eq!(span.unwrap().suffix, 5002);
        assert!(written < 10, "rewrote {written} rows for a single arrival");
        assert_eq!(open(false)?.root_page(0, 1)?[0].id, 5004);
        writer.db.execute("DELETE FROM messages WHERE uid IN (5003,2500)", [])?;
        assert!(patched.refresh_since(seq, &HashSet::new())?.is_none());
        assert!(patched.order_available());
        assert_eq!(patched.locate(5001)?, Some((1, 5003, Some(0))));
        let fallback = open(false)?;
        assert!(!fallback.shared, "middle deletion exceeds the shift budget");
        let fresh = Browse::new(Store::open_reader(&paths)?, &[folder], true, None, &[-1])?;
        assert_eq!(fallback.message_ids()?, fresh.message_ids()?);
        assert_eq!(open(false)?.message_ids()?, fresh.message_ids()?);
        Ok(())
    }

    #[test]
    fn cached_sort_uses_live_flags_and_recovers_from_missing_positions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let mut writer = Store::open(&paths)?;
        let folder = writer.upsert_folder("a", "INBOX", None, None, true)?;
        let raw = b"Subject: Test\r\n\r\n";
        writer.insert_headers(
            folder,
            &[
                parse_header(1, raw, Some(1), 10, 0),
                parse_header(2, raw, Some(2), 10, 1),
            ],
        )?;
        let open = || {
            Browse::new(
                Store::open_browser(&paths)?,
                &[folder],
                true,
                Some((SortKey::Status, true)),
                &[],
            )
        };
        assert_eq!(open()?.root_page(0, 1)?[0].id, 1);
        let cached = open()?;
        let cache_kib: i64 = cached.store.db.pragma_query_value(Some("temp"), "cache_size", |r| r.get(0))?;
        assert_eq!(cache_kib, -128, "a live view should release its larger build cache");
        assert!(cached.shared);
        assert_eq!(cached.store.db.query_row(
            "SELECT count(*) FROM sqlite_temp_schema WHERE type='table' AND name IN ('roots','members','wanted','groups')",
            [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(cached.root_page(0, 1)?[0].id, 1);
        writer.db.execute("UPDATE messages SET flags=1-flags", [])?;
        assert_eq!(open()?.root_page(0, 1)?[0].id, 2);
        assert!(!cached.order_available());
        assert!(cached.root_page(0, 1)?.is_empty());
        writer.db.execute("DELETE FROM thread_roots WHERE pos=1", [])?;
        let repaired = open()?;
        assert_eq!(repaired.roots, 2);
        assert_eq!(repaired.root_page(0, 1)?[0].id, 2);
        Ok(())
    }

    #[test]
    fn shared_order_reads_live_flags_and_keeps_optimistic_edits_private() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
        let mut writer = Store::open(&paths)?;
        let folder = writer.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        let raw = b"Subject: Test\r\n\r\n";
        let mut headers = (1..=4).map(|uid| parse_header(uid, raw, Some(uid as i64), 50, 1)).collect::<Vec<_>>();
        headers[0].message_id = Some("parent".into());
        headers[2].refs = "parent".into();
        writer.insert_headers(folder, &headers)?;
        let open = |asc| Browse::new(Store::open_browser(&paths)?, &[folder], true, Some((SortKey::Date, asc)), &[]);
        drop(open(false)?);
        let mut view = open(false)?;
        let reverse = open(true)?;
        assert!(view.shared && reverse.shared);
        assert_eq!(view.message_ids()?, [4, 1, 3, 2]);
        assert_eq!(reverse.message_ids()?, [2, 1, 3, 4]);
        assert_eq!(reverse.locate(1)?, Some((1, 3, Some(0))));
        assert_eq!(reverse.root_page(2, 1)?[0].id, 4);
        assert_eq!(reverse.neighbor(Some(3), true, false, true)?, Some(4));
        assert_eq!(view.set_member_unread(1, true)?, Some((3, true)));
        assert!(view.root_page(1, 1)?[0].unread);
        assert!(!reverse.root_page(1, 1)?[0].unread);
        let seq = writer.change_seq()?;
        writer.set_flag(1, crate::store::SEEN, false)?;
        let (seq, rows, splice) = view.refresh_since(seq, &HashSet::new())?.unwrap();
        assert!(splice.is_none());
        assert_eq!(rows[0].id, 1);
        view.set_member_unread(1, true)?;
        assert!(reverse.root_page(1, 1)?[0].unread);
        assert_eq!(view.store.db.query_row("SELECT count(*) FROM read_edits", [], |r| r.get::<_, i64>(0))?, 0);
        writer.insert_headers(folder, &[parse_header(5, raw, Some(5), 50, 0)])?;
        view.set_member_unread(1, false)?;
        let (seq, _, span) = view.refresh_since(seq, &HashSet::new())?.expect("live insertion");
        let span = span.unwrap();
        assert_eq!((span.prefix, span.suffix), (0, 3));
        assert!(view.order_available() && !reverse.order_available());
        assert_eq!((view.messages, view.roots), (5, 4));
        assert_eq!(view.snapshot(), (seq, writer.folder_revision(&[folder])?));
        assert!(!view.root_page(2, 1)?[0].unread);
        let mut reverse = open(true)?;
        assert!(reverse.root_page(1, 1)?[0].unread);
        let mut reply = parse_header(6, raw, Some(6), 50, 0);
        reply.refs = "parent".into();
        writer.insert_headers(folder, &[reply])?;
        let (seq, _, span) = reverse.refresh_since(seq, &HashSet::new())?.expect("new thread representative");
        let span = span.unwrap();
        assert_eq!((span.prefix, span.suffix), (1, 0));
        assert_eq!(reverse.locate(1)?, Some((3, 6, Some(0))));
        assert_eq!((reverse.messages, reverse.roots), (6, 4));
        assert!(!view.order_available());
        writer.discard(6)?;
        let (_, _, span) = reverse.refresh_since(seq, &HashSet::new())?.expect("remove reply");
        assert!(span.is_some());
        assert_eq!(reverse.message_ids()?, [2, 1, 3, 4, 5]);
        assert_eq!(open(false)?.message_ids()?, [5, 4, 1, 3, 2]);
        Ok(())
    }

    #[test]
    fn cached_conversations_match_rebuild_across_reopens() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let mut writer = Store::open(&paths)?;
        let a = writer.upsert_folder("a", "INBOX", None, None, true)?;
        let b = writer.upsert_folder("b", "INBOX", None, None, true)?;
        let header = |i, refs: &str| {
            let mut h = parse_header(i, b"Subject: Test\r\n\r\n", Some(i as i64), 32, 0);
            h.message_id = Some(format!("id{i}"));
            h.refs = refs.into();
            h
        };
        writer.insert_headers(
            a,
            &[header(1, "id9"), header(2, "id9"), header(3, "id2"), header(4, "id8")],
        )?;
        writer.insert_headers(b, &[header(8, ""), header(10, "id8")])?;
        let combined = || Browse::new(Store::open_browser(&paths)?, &[b, a], true, None, &[]);
        let cached_id = |writer: &Store| {
            writer
                .db
                .query_row("SELECT id FROM thread_views WHERE scope=?1", [ids(&[a, b])], |r| {
                    r.get::<_, i64>(0)
                })
        };
        let original = combined()?;
        let id = cached_id(&writer)?;
        assert_eq!(original.groups()?.len(), 2);
        let isolated = Browse::new(Store::open_browser(&paths)?, &[a], true, None, &[])?;
        assert_eq!(isolated.groups()?.len(), 1);
        drop((original, isolated));
        for step in 0..7 {
            match step {
                0 => {
                    writer.db.execute("UPDATE messages SET flags=1", [])?;
                }
                1 => {
                    writer.insert_headers(a, &[header(9, "")])?;
                }
                2 => {
                    writer
                        .db
                        .execute("UPDATE messages SET refs='id8 id2' WHERE uid=3", [])?;
                }
                3 => {
                    writer.db.execute("DELETE FROM messages WHERE uid=3", [])?;
                }
                4 => {
                    writer
                        .db
                        .execute("UPDATE messages SET folder_id=?1,date=20 WHERE uid=8", [a])?;
                }
                5 => {
                    writer
                        .db
                        .execute("UPDATE messages SET message_id='other' WHERE uid=8", [])?;
                }
                _ => {
                    writer.db.execute("DELETE FROM messages WHERE uid IN (1,9,8)", [])?;
                    writer.prune_changes(1)?;
                }
            }
            // A nonempty hide list always bypasses persistence.
            let fresh = Browse::new(Store::open_browser(&paths)?, &[a, b], true, None, &[-1])?;
            let v = combined()?;
            if step < 6 {
                assert!(v.shared, "incremental update at step {step}");
                assert_eq!(cached_id(&writer)?, id);
            } else {
                assert_ne!(cached_id(&writer)?, id);
            }
            assert_eq!(v.groups()?, fresh.groups()?);
            assert_eq!(v.message_ids()?, fresh.message_ids()?);
            for slot in v.root_page(0, 20)? {
                let summary = (slot.count > 1).then_some((slot.id, slot.count));
                assert_eq!(v.thread_summary(slot.id)?, summary);
                for member in fresh.replies(slot.id, 0, slot.count)? {
                    assert_eq!(fresh.thread_summary(member.id)?, summary);
                    assert_eq!(v.thread_summary(member.id)?, summary);
                }
                let (pos, _, _) = fresh.locate(slot.id)?.unwrap();
                assert_eq!(slot.unread, fresh.root_page(pos, 1)?[0].unread);
            }
            let sorted = Browse::new(
                Store::open_reader(&paths)?,
                &[a, b],
                true,
                Some((SortKey::Date, true)),
                &[],
            )?;
            assert_eq!(sorted.roots, v.roots);
            let mut descending = v.root_page(0, 20)?.into_iter().map(|s| s.id).collect::<Vec<_>>();
            descending.reverse();
            assert_eq!(
                descending,
                sorted.root_page(0, 20)?.into_iter().map(|s| s.id).collect::<Vec<_>>()
            );
            let n: i64 = writer.db.query_row(
                "SELECT count(*) FROM thread_roots WHERE view_id=?1",
                [cached_id(&writer)?],
                |r| r.get(0),
            )?;
            assert_eq!(n as usize, v.roots);
        }
        writer.db.execute("DELETE FROM folders WHERE id=?1", [a])?;
        for table in [
            "thread_views",
            "thread_members",
            "thread_tokens",
            "thread_order",
            "thread_roots",
        ] {
            assert_eq!(
                writer
                    .db
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0))?,
                0
            );
        }
        Ok(())
    }
}
