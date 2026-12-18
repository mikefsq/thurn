//! Unthreaded date order is the messages_by_date index. Between GTK refreshes,
//! undo just the position changes since the displayed snapshot. Keeping a read
//! transaction open for the lifetime of the view would prevent WAL checkpoints.
use super::{Browse, Row, Slot, Splice, ids};
use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

type Key = (i64, i64); // date, id

#[derive(Default, Clone)]
pub(super) struct Flat {
    pub(super) hidden: HashSet<i64>,
    // Adjacent pages use a range seek, even deep in a combined inbox.
    cursor: Arc<Mutex<Option<(usize, Key, usize, Key)>>>,
}

#[derive(Default)]
struct Delta {
    before: Vec<Key>,
    after: Vec<Key>,
}

impl Browse {
    fn current_key(&self, id: i64) -> Result<Option<Key>> {
        let row: Option<(i64, i64)> = self
            .store
            .db
            .prepare_cached("SELECT folder_id,date FROM messages WHERE id=?1")?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(row
            .filter(|(folder, _)| self.folders.contains(folder))
            .map(|(_, d)| (d, id)))
    }

    fn delta(&self) -> Result<Option<Delta>> {
        let mut d = Delta::default();
        let db = &self.store.db;
        if self.store.change_seq()? == self.seq || self.store.folder_revision(&self.folders)? == self.revision {
            return Ok(Some(d));
        }
        let oldest: Option<i64> = db.query_row("SELECT min(seq) FROM changes", [], |r| r.get(0))?;
        if oldest.is_none_or(|first| first > self.seq + 1) {
            return Ok(None);
        }
        // For repeated moves the first old location and final location suffice.
        let mut stmt = db.prepare_cached(
            "SELECT message,old_folder,old_date FROM changes WHERE seq>?1 AND kind='position' ORDER BY seq",
        )?;
        let mut rows = stmt.query([self.seq])?;
        let mut seen = HashSet::new();
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            if !seen.insert(id) {
                continue;
            }
            if seen.len() > 4096 {
                return Ok(None);
            }
            let old = match row.get::<_, Option<i64>>(1)? {
                // A hidden row had no position in the displayed snapshot. Even a
                // same-date move between two included folders must insert it again.
                Some(folder) if self.folders.contains(&folder) && !self.flat.hidden.contains(&id) => Some((row.get(2)?, id)),
                _ => None,
            };
            let new = self.current_key(id)?;
            if old != new {
                d.before.extend(old);
                d.after.extend(new);
            }
            if d.before.len().max(d.after.len()) > 512 {
                return Ok(None);
            }
        }
        Ok(Some(d))
    }

    fn exclusions(&self, d: &Delta) -> String {
        let skip: Vec<_> = self
            .flat
            .hidden
            .iter()
            .copied()
            .chain(d.after.iter().chain(&d.before).map(|k| k.1))
            .collect();
        if skip.is_empty() {
            String::new()
        } else {
            format!(" AND id NOT IN ({})", ids(&skip))
        }
    }

    fn old_key(&self, d: &Delta, id: i64) -> Result<Option<Key>> {
        if let Some(key) = d.before.iter().find(|k| k.1 == id) {
            return Ok(Some(*key));
        }
        if self.flat.hidden.contains(&id) || d.after.iter().any(|k| k.1 == id) {
            return Ok(None);
        }
        self.current_key(id)
    }

    // Rank among the rows shared by both versions. Counting a covering index
    // avoids reading or allocating any headers before the requested position.
    fn rank(&self, d: &Delta, (date, id): Key) -> Result<usize> {
        let op = if self.ascending { "<" } else { ">" };
        let sql = format!(
            "SELECT count(*) FROM messages WHERE folder_id IN ({}) AND (date,id) {op} (?1,?2){}",
            ids(&self.folders),
            self.exclusions(d)
        );
        Ok(self
            .store
            .db
            .prepare_cached(&sql)?
            .query_row([date, id], |r| r.get::<_, i64>(0))? as usize)
    }

    pub(super) fn flat_locate(&self, id: i64) -> Result<Option<(usize, i64, Option<usize>)>> {
        let _tx = self.store.db.unchecked_transaction()?;
        let d = self.delta()?.context("mailbox needs a refresh")?;
        let Some(key) = self.old_key(&d, id)? else {
            return Ok(None);
        };
        let extra = d
            .before
            .iter()
            .filter(|&&k| if self.ascending { k < key } else { k > key })
            .count();
        Ok(Some((self.rank(&d, key)? + extra, id, None)))
    }

    // One ordered scan per folder lets SQLite merge All Inboxes lazily. An
    // IN predicate with ORDER BY would sort every matching row before LIMIT.
    fn scan(
        &self,
        d: &Delta,
        asc: bool,
        anchor: Option<Key>,
        unread: bool,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Key>> {
        let (op, dir) = if asc { (">", "ASC") } else { ("<", "DESC") };
        let mut filter = String::new();
        if let Some((date, id)) = anchor {
            filter += &format!(" AND (date,id) {op} ({date},{id})");
        }
        let flags = if unread { " AND (flags & 1)=0" } else { "" };
        let skip = self.exclusions(d);
        let mut parts = Vec::new();
        if self.folders.len() >= 500 {
            parts.push(format!(
                "SELECT date,id FROM messages AS page WHERE folder_id IN ({}){skip}{filter}{flags}",
                ids(&self.folders)
            ));
        } else {
            for folder in &self.folders {
                parts.push(format!(
                    "SELECT date,id FROM messages AS page WHERE folder_id={folder}{skip}{filter}{flags}"
                ));
            }
        }
        if !d.before.is_empty() {
            let values = d
                .before
                .iter()
                .map(|(date, id)| format!("({date},{id})"))
                .collect::<Vec<_>>()
                .join(",");
            if unread {
                filter += " AND EXISTS (SELECT 1 FROM messages u WHERE u.id=page.id AND (u.flags & 1)=0)";
            }
            parts.push(format!("SELECT date,id FROM (SELECT column1 AS date,column2 AS id FROM (VALUES {values})) AS page WHERE 1{filter}"));
        }
        if parts.is_empty() {
            return Ok(vec![]);
        }
        let sql = format!(
            "{} ORDER BY date {dir},id {dir} LIMIT ?1 OFFSET ?2",
            parts.join(" UNION ALL ")
        );
        Ok(self
            .store
            .db
            .prepare(&sql)?
            .query_map([limit as i64, offset as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(super) fn flat_ids(&self) -> Result<Vec<i64>> {
        // Explicit bulk actions may request the whole list. Avoid filling the
        // header cache or allocating a Slot for every message.
        let _tx = self.store.db.unchecked_transaction()?;
        let d = self.delta()?.context("mailbox needs a refresh")?;
        Ok(self
            .scan(&d, self.ascending, None, false, 0, self.roots)?
            .into_iter()
            .map(|k| k.1)
            .collect())
    }

    pub(super) fn flat_page(&self, pos: usize, limit: usize) -> Result<Vec<Slot>> {
        let limit = limit.min(self.roots.saturating_sub(pos));
        if limit == 0 {
            return Ok(vec![]);
        }
        let _tx = self.store.db.unchecked_transaction()?;
        let d = self.delta()?.context("mailbox needs a refresh")?;
        let (backwards, anchor, offset) = match *self.flat.cursor.lock().unwrap() {
            Some((_, _, end, key)) if pos == end => (false, Some(key), 0),
            Some((start, key, _, _)) if pos + limit == start => (true, Some(key), 0),
            _ if pos > self.roots / 2 => (true, None, self.roots - pos - limit),
            _ => (false, None, pos),
        };
        let mut rows = self.scan(&d, self.ascending != backwards, anchor, false, offset, limit)?;
        if backwards {
            rows.reverse();
        }
        if let (Some(&first), Some(&last)) = (rows.first(), rows.last()) {
            *self.flat.cursor.lock().unwrap() = Some((pos, first, pos + rows.len(), last));
        }
        Ok(rows
            .into_iter()
            .map(|(_, id)| Slot {
                id,
                depth: 0,
                count: 1,
                unread: false,
            })
            .collect())
    }

    pub(super) fn flat_neighbor(&self, id: Option<i64>, forward: bool, unread: bool) -> Result<Option<i64>> {
        let _tx = self.store.db.unchecked_transaction()?;
        let d = self.delta()?.context("mailbox needs a refresh")?;
        let anchor = id.map(|id| self.old_key(&d, id)).transpose()?.flatten();
        Ok(self
            .scan(&d, self.ascending == forward, anchor, unread, 0, 1)?
            .first()
            .map(|k| k.1))
    }

    fn flat_span(&self, d: &Delta) -> Result<Option<(usize, Splice)>> {
        let keys = d.before.iter().chain(&d.after);
        let Some(&low) = keys.clone().min() else {
            return Ok(None);
        };
        let high = *keys.max().unwrap();
        let (first, last) = if self.ascending { (low, high) } else { (high, low) };
        let common = self.roots - d.before.len();
        let roots = common + d.after.len();
        let prefix = self.rank(d, first)?;
        let end = if first == last { prefix } else { self.rank(d, last)? };
        let suffix = common - end;
        if roots.max(self.roots) - prefix - suffix > 512 {
            return Ok(None);
        }
        Ok(Some((roots, Splice { prefix, suffix, survivors: Default::default() })))
    }

    pub(super) fn flat_visibility(&mut self, ids: &[i64], hide: bool) -> Result<Option<Splice>> {
        if hide && ids.len() + self.flat.hidden.len() > 512 {
            return Ok(None);
        }
        let tx = self.store.db.unchecked_transaction()?;
        if self.store.change_seq()? != self.seq {
            return Ok(None);
        }
        let mut d = Delta::default();
        let mut seen = HashSet::new();
        for &id in ids {
            if seen.insert(id) && self.flat.hidden.contains(&id) != hide {
                let keys = if hide { &mut d.before } else { &mut d.after };
                keys.extend(self.current_key(id)?);
            }
        }
        let Some((roots, span)) = self.flat_span(&d)? else {
            return Ok(None);
        };
        drop(tx);
        self.flat.hidden.extend(d.before.iter().map(|k| k.1));
        for key in d.after { self.flat.hidden.remove(&key.1); }
        self.flat.cursor = Default::default();
        self.roots = roots;
        self.messages = roots;
        Ok(Some(span))
    }

    pub(super) fn flat_refresh(&mut self, cached: &HashSet<i64>) -> Result<Option<(i64, Vec<Row>, Option<Splice>)>> {
        let tx = self.store.db.unchecked_transaction()?;
        let newest = self.store.change_seq()?;
        if newest == self.seq {
            return Ok(Some((newest, vec![], None)));
        }
        let revision = self.store.folder_revision(&self.folders)?;
        if self.revision == revision {
            self.seq = newest;
            return Ok(Some((newest, vec![], None)));
        }
        if newest < self.seq || newest - self.seq > 4096 {
            return Ok(None);
        }
        let Some(d) = self.delta()? else { return Ok(None) };
        let mut rows = Vec::new();
        let mut stmt = tx.prepare_cached("SELECT DISTINCT message FROM changes WHERE seq>?1")?;
        for id in stmt.query_map([self.seq], |r| r.get::<_, i64>(0))? {
            let id = id?;
            if cached.contains(&id)
                && !d.before.iter().any(|k| k.1 == id)
                && let Some(row) = self.store.row(id)?
            {
                rows.push(row);
                if rows.len() > 512 {
                    return Ok(None);
                }
            }
        }
        // Once a move is confirmed the id must be eligible if it moves back.
        let mut confirmed = Vec::new();
        for &id in &self.flat.hidden {
            if self.current_key(id)?.is_none() {
                confirmed.push(id);
            }
        }
        let span = if d.before.is_empty() && d.after.is_empty() {
            None
        } else {
            let Some((roots, span)) = self.flat_span(&d)? else {
                return Ok(None);
            };
            self.flat.cursor = Default::default();
            self.roots = roots;
            self.messages = roots;
            Some(span)
        };
        for id in confirmed.into_iter().chain(d.after.iter().map(|k| k.1)) {
            self.flat.hidden.remove(&id);
        }
        self.seq = newest;
        self.revision = revision;
        Ok(Some((newest, rows, span)))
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
    fn hidden_row_returns_after_failure_or_move_within_the_view() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
        let mut db = Store::open(&paths)?;
        let a = db.upsert_folder("a", "INBOX", None, None, true)?;
        let b = db.upsert_folder("b", "INBOX", None, None, true)?;
        let headers = (1..=3).map(|i| parse_header(i, b"Subject: test\r\n\r\n", Some(i as i64), 16, 0)).collect::<Vec<_>>();
        db.insert_headers(a, &headers)?;
        let mut v = Browse::new(Store::open_reader(&paths)?, &[a,b], false, Some((SortKey::Date, true)), &[])?;
        let ids = v.message_ids()?;
        let id = ids[1];
        assert!(v.hide(&[id])?.is_some());
        assert_eq!(v.roots, 2);
        assert!(v.unhide(&[id, id])?.is_some());
        assert_eq!(v.message_ids()?, ids);
        assert_eq!(v.roots, 3);
        for sql in ["UPDATE messages SET folder_id=?1 WHERE id=?2", "UPDATE messages SET date=?1+100 WHERE id=?2"] {
            assert!(v.hide(&[id])?.is_some());
            db.db.execute(sql, [b, id])?;
            assert_eq!(v.message_ids()?, [ids[0], ids[2]]);
            assert!(v.refresh_since(v.seq, &HashSet::new())?.unwrap().2.is_some());
            assert_eq!(v.roots, 3);
            assert!(v.flat.hidden.is_empty());
        }
        assert_eq!(v.message_ids()?, [ids[0], ids[2], id]);
        Ok(())
    }

    #[test]
    fn combined_pages_are_stable_until_refresh() -> Result<()> {
        for ascending in [true, false] {
            let dir = tempfile::tempdir()?;
            let paths = Paths {
                data_dir: dir.path().into(),
                config_file: dir.path().join("config.toml"),
            };
            let mut db = Store::open(&paths)?;
            let a = db.upsert_folder("a", "INBOX", None, None, true)?;
            let b = db.upsert_folder("b", "INBOX", None, None, true)?;
            let other = db.upsert_folder("b", "Other", None, None, true)?;
            let header = |i| parse_header(i, b"Subject: Demo\r\n\r\n", Some((i / 3) as i64), 16, (i % 2) as u8);
            let rows = (1..=120).map(header).collect::<Vec<_>>();
            db.insert_headers(a, &rows)?;
            db.insert_headers(b, &rows)?;
            db.insert_headers(other, &[header(999)])?;
            let mut v = Browse::new(
                Store::open_reader(&paths)?,
                &[b, a, b],
                false,
                Some((SortKey::Date, ascending)),
                &[5],
            )?;
            assert!(!v.store.db.table_exists(Some(rusqlite::TEMP_DB), c"roots")?);
            let expected = || -> Result<Vec<i64>> {
                let mut all = db
                    .db
                    .prepare("SELECT id FROM messages WHERE folder_id IN (?1,?2) AND id!=5 ORDER BY date,id")?
                    .query_map([a, b], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if !ascending {
                    all.reverse();
                }
                Ok(all)
            };
            let original = expected()?;
            let seq = v.seq;
            let page = |v: &Browse, at| -> Result<Vec<_>> { Ok(v.root_page(at, 40)?.iter().map(|s| s.id).collect()) };
            assert_eq!(page(&v, 40)?, original[40..80]);
            db.db.execute("UPDATE messages SET folder_id=?1 WHERE id=241", [a])?;
            db.db
                .execute("UPDATE messages SET folder_id=?1 WHERE id=241", [other])?;
            db.db
                .execute("UPDATE messages SET folder_id=?1 WHERE id=111", [other])?;
            db.db.execute("UPDATE messages SET date=130 WHERE id=89", [])?;
            db.db.execute("UPDATE messages SET date=31 WHERE id=89", [])?;
            db.db.execute("DELETE FROM messages WHERE id=128", [])?;
            db.db.execute(
                "INSERT INTO messages(folder_id,uid,date,sender,recipients,subject,size) VALUES(?1,999,90,'','','',1)",
                [b],
            )?;
            for at in [80, 40, 0, 199] {
                assert_eq!(page(&v, at)?, original[at..at + 40]);
            }
            assert_eq!(v.message_ids()?, original);
            for id in [89, 111, 128, 145] {
                let i = original.iter().position(|x| *x == id).unwrap();
                assert_eq!(v.locate(id)?, Some((i, id, None)));
                assert_eq!(v.neighbor(Some(id), true, false, false)?, Some(original[i + 1]));
                assert_eq!(v.neighbor(Some(id), false, false, false)?, Some(original[i - 1]));
            }
            let (_, _, span) = v.refresh_since(seq, &Default::default())?.unwrap();
            let span = span.unwrap();
            let new = expected()?;
            assert_eq!(&original[..span.prefix], &new[..span.prefix]);
            assert_eq!(
                &original[original.len() - span.suffix..],
                &new[new.len() - span.suffix..]
            );
            assert_eq!(v.message_ids()?, new);
            assert_eq!(v.neighbor(None,true,true,false)?,db.db.query_row(&format!("SELECT id FROM messages WHERE folder_id IN (?1,?2) AND id!=5 AND (flags & 1)=0 ORDER BY date {0},id {0} LIMIT 1", if ascending {"ASC"} else {"DESC"}),[a,b],|r|r.get(0)).optional()?);
            assert!(v.hide(&[10])?.is_some());
            db.db.execute("UPDATE messages SET folder_id=?1 WHERE id=10", [other])?;
            assert!(v.refresh_since(v.seq, &Default::default())?.unwrap().2.is_none());
            assert_eq!(v.message_ids()?, expected()?);
            db.db.execute("UPDATE messages SET folder_id=?1 WHERE id=10", [a])?;
            assert!(v.refresh_since(v.seq, &Default::default())?.unwrap().2.is_some());
            assert_eq!(v.message_ids()?, expected()?);
        }
        Ok(())
    }
}
