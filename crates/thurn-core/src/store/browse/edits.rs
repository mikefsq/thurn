//! Bounded changes to a date-ordered view. The temporary tables can also be
//! transactional views over a saved date order. Returning None rolls back
//! the batch for a background load.
use super::{Browse, SortKey, write_groups};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};

/// The unchanged prefix and suffix of the root list, before and after a batch.
#[derive(Debug)]
pub struct Splice {
    pub prefix: usize,
    pub suffix: usize,
    // A surviving member identifies an open conversation even if the
    // message that represented it was deleted or moved away.
    pub survivors: HashMap<i64, i64>,
}

pub(super) struct Edit {
    pub first: i64,
    pub roots: usize,
    pub messages: usize,
    pub splice: Splice,
    budget: usize,
}

impl Edit {
    // The root positions are consecutive but needn't start at 1. Prepending
    // new mail or removing the first row costs one write regardless of size.
    fn shift(&mut self, db: &Connection, at: usize, insert: bool) -> Result<Option<i64>> {
        let after = self.roots - at - usize::from(!insert);
        let distance = at.min(after);
        if distance > self.budget {
            return Ok(None);
        }
        self.budget -= distance;
        self.splice.prefix = self.splice.prefix.min(at);
        self.splice.suffix = self.splice.suffix.min(after);
        let step = if insert { 1 } else { -1 };
        let (start, delta) = if at < after {
            let start = self.first;
            self.first -= step;
            (start, -step)
        } else {
            (self.first + (self.roots - after) as i64, step)
        };
        if distance > 0 {
            // Move through an unused range to avoid primary-key collisions.
            let scratch = self.first + self.roots as i64 + 2;
            let mut move_range = db.prepare_cached("UPDATE temp.roots SET pos=pos+?3 WHERE pos>=?1 AND pos<?2")?;
            move_range.execute(params![start, start + distance as i64, scratch - start])?;
            move_range.execute(params![scratch, scratch + distance as i64, start + delta - scratch])?;
        }
        self.roots = (self.roots as i64 + step) as usize;
        Ok(Some(self.first + at as i64))
    }

    fn insert(&mut self, db: &Connection, id: i64, date: i64, ascending: bool) -> Result<bool> {
        let mut probe =
            db.prepare_cached("SELECT m.date,r.id FROM temp.roots r JOIN messages m ON m.id=r.id WHERE r.pos=?1")?;
        let (mut lo, mut hi) = (0, self.roots);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let key: (i64, i64) = probe.query_row([self.first + mid as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if (key < (date, id)) == ascending {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let Some(pos) = self.shift(db, lo, true)? else {
            return Ok(false);
        };
        db.execute("INSERT INTO temp.roots(pos,id) VALUES (?1,?2)", [pos, id])?;
        Ok(true)
    }
}

pub(super) struct Regroup {
    affected: HashMap<i64, usize>,
    old_count: usize,
    survivors: HashMap<i64, i64>,
    keys: Vec<super::Key>,
    pub touched: HashSet<i64>,
}

impl Browse {
    /// During a cache repair, the old conversations exist but positions have
    /// not been assigned yet. A live view also needs the old root positions.
    pub(super) fn regroup(&self, changed: &HashSet<i64>, hide: bool, first: Option<i64>) -> Result<Option<Regroup>> {
        let db = &self.store.db;
        let mut affected = HashMap::new();
        let mut survivors = HashMap::new();
        let mut pending: Vec<_> = changed.iter().copied().collect();
        let mut visited = HashSet::new();
        let mut tokens = HashSet::new();
        let mut keys = Vec::new();
        let mut old_count = 0;
        // Pull in only the conversations touched by this batch. The reverse
        // reference handles siblings and parents delivered after their replies.
        let mut header = db.prepare_cached("SELECT date,message_id,refs,flags,folder_id FROM messages WHERE id=?1")?;
        let mut referring = db.prepare_cached("SELECT referrer FROM temp.wanted WHERE token=?1")?;
        let mut parent = db.prepare_cached("SELECT id,folder_id FROM messages WHERE message_id=?1 LIMIT 129")?;
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            if visited.len() > 128 {
                return Ok(None);
            }
            let previous = if let Some(first) = first {
                self.locate_from(id, first)?
            } else {
                let root = db
                    .prepare_cached("SELECT root FROM temp.members WHERE id=?1")?
                    .query_row([id], |r| r.get(0))
                    .optional()?
                    .unwrap_or(id);
                Some((0, root, None))
            };
            // A reference can still point to a pending removal. Only the
            // change log can introduce a message absent from the old view.
            if previous.is_none() && !changed.contains(&id) {
                continue;
            }
            if let Some((pos, root, _)) = previous
                && affected.insert(root, pos).is_none()
            {
                let siblings = self.replies(root, 0, 129)?;
                old_count += siblings.len().max(1);
                if old_count > 128 {
                    return Ok(None);
                }
                pending.extend(siblings.into_iter().map(|s| s.id));
            }
            if hide && changed.contains(&id) {
                continue;
            }
            let Some((date, mid, refs, flags, folder)) = header
                .query_row([id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, u8>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .optional()?
            else {
                continue;
            };
            if !self.folders.contains(&folder) {
                continue;
            }
            if self.threaded {
                for token in refs.split_whitespace().chain(mid.as_deref()) {
                    if !tokens.insert(token.to_owned()) {
                        continue;
                    }
                    if tokens.len() > 512 {
                        return Ok(None);
                    }
                    if let Some(other) = referring.query_row([token], |r| r.get(0)).optional()? {
                        pending.push(other);
                    }
                    let mut matches = parent.query([token])?;
                    let mut n = 0;
                    while let Some(r) = matches.next()? {
                        n += 1;
                        if n > 128 {
                            return Ok(None);
                        }
                        if self.folders.contains(&r.get(1)?) {
                            pending.push(r.get(0)?);
                        }
                    }
                }
            }
            if let Some((_, root, _)) = previous && root != id {
                survivors.insert(root, id);
            }
            keys.push((id, date, mid, refs, flags));
        }
        if affected.is_empty() && keys.is_empty() {
            return Ok(None);
        }
        for &root in affected.keys() {
            db.execute("DELETE FROM temp.groups WHERE root=?1", [root])?;
            db.execute("DELETE FROM temp.members WHERE root=?1", [root])?;
        }
        if self.threaded {
            let mut forget = db.prepare_cached("DELETE FROM temp.wanted WHERE referrer=?1")?;
            for id in &visited {
                forget.execute([id])?;
            }
            let mut remember = db.prepare_cached("INSERT OR REPLACE INTO temp.wanted VALUES(?1,?2)")?;
            for (id, _, _, refs, _) in &keys {
                for token in refs.split_whitespace() {
                    remember.execute(params![token, id])?;
                }
            }
            write_groups(&self.store, &mut keys)?;
        }
        Ok(Some(Regroup {
            affected,
            old_count,
            survivors,
            keys,
            touched: visited,
        }))
    }

    pub(super) fn edit(&self, changed: &HashSet<i64>, hide: bool) -> Result<Option<Edit>> {
        self.edit_order(changed, hide, None)
    }

    /// A saved order always runs newest first. Its message count is read
    /// from folder_counts after the edit, independently of the old snapshot.
    pub(super) fn edit_order(&self, changed: &HashSet<i64>, hide: bool, saved: Option<(usize, i64)>) -> Result<Option<Edit>> {
        if self.sort != SortKey::Date || changed.len() > 64 {
            return Ok(None);
        }
        let db = &self.store.db;
        let (roots, first) = saved.unwrap_or((self.roots, self.first));
        let Some(Regroup {
            affected,
            old_count,
            survivors,
            mut keys,
            ..
        }) = self.regroup(changed, hide, Some(first))?
        else {
            return Ok(None);
        };
        let mut edit = Edit {
            first,
            roots,
            messages: if saved.is_some() { 0 } else { self.messages - old_count + keys.len() },
            splice: Splice {
                prefix: roots,
                suffix: roots,
                survivors,
            },
            budget: 2048,
        };
        let mut removes: Vec<_> = affected.into_iter().collect();
        removes.sort_unstable_by_key(|&(_, pos)| std::cmp::Reverse(pos));
        for (root, pos) in removes {
            db.execute("DELETE FROM temp.roots WHERE id=?1", [root])?;
            if edit.shift(db, pos, false)?.is_none() {
                return Ok(None);
            }
        }
        // Insert newest last so a burst of recent mail grows from the edge.
        keys.sort_unstable_by_key(|k| (k.1, k.0));
        let mut child = db.prepare_cached("SELECT 1 FROM temp.members WHERE id=?1 AND root!=id")?;
        for (id, date, ..) in keys {
            if self.threaded && child.exists([id])? {
                continue;
            }
            if !edit.insert(db, id, date, saved.is_none() && self.ascending)? {
                return Ok(None);
            }
        }
        // GTK tries to match objects throughout a replaced range. Two
        // far-apart edits must not cause thousands of headers to be loaded.
        let unchanged = edit.splice.prefix + edit.splice.suffix;
        if (saved.is_none() || self.shared) && roots.max(edit.roots) - unchanged > 512 {
            return Ok(None);
        }
        Ok(Some(edit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Paths,
        store::{Store, parse_header},
    };

    #[test]
    fn distant_edits_roll_back_before_fallback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let mut store = Store::open(&paths)?;
        let folder = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        let rows = (1..=1100)
            .map(|id| parse_header(id, b"Subject: Test\r\n\r\n", Some(id as i64), 20, 0))
            .collect::<Vec<_>>();
        store.insert_headers(folder, &rows)?;
        let mut view = Browse::new(Store::open_reader(&paths)?, &[folder], false, None, &[])?;
        let original = view.message_ids()?;
        assert!(view.hide(&[1, 1100])?.is_none());
        assert_eq!(view.message_ids()?, original);
        assert_eq!(view.roots, 1100);
        assert!(view.hide(&[1100])?.is_some());
        assert_eq!(view.message_ids()?, original[1..]);
        assert!(view.hide(&[1100])?.is_none());
        Ok(())
    }

    #[test]
    fn edits_match_fresh_views_in_both_directions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let mut writer = Store::open(&paths)?;
        let folder = writer.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        let other = writer.upsert_folder("a", "Other", None, None, true)?;
        let header = |uid, date, refs: &str| {
            let mut h = parse_header(uid, b"Subject: Test\r\n\r\n", Some(date), 16, 0);
            h.message_id = Some(format!("id{uid}"));
            h.refs = refs.to_string();
            h
        };
        writer.insert_headers(folder, &(1..=250).map(|n| header(n, n as i64, "")).collect::<Vec<_>>())?;
        let build = |threaded, asc| {
            Browse::new(
                Store::open_reader(&paths)?,
                &[folder],
                threaded,
                Some((SortKey::Date, asc)),
                &[],
            )
        };
        let mut views = vec![];
        for threaded in [false, true] {
            for asc in [false, true] {
                views.push((threaded, asc, build(threaded, asc)?));
            }
        }
        let mut seq = writer.change_seq()?;
        for step in 0..7 {
            match step {
                0 => writer.insert_headers(
                    folder,
                    &[
                        header(251, 400, "id2"),
                        header(252, 401, "id999"),
                        header(253, 402, "id999"),
                    ],
                )?,
                1 => writer.insert_headers(folder, &[header(999, 190, ""), header(254, 400, "id2 id251")])?,
                2 => writer.insert_headers(folder, &[header(255, 403, "id254 id253")])?,
                3 => writer.db.execute("DELETE FROM messages WHERE uid IN (255,249,1)", [])?,
                4 => writer
                    .db
                    .execute("UPDATE messages SET folder_id=?1 WHERE uid IN (999,253,254)", [other])?,
                5 => writer
                    .db
                    .execute("UPDATE messages SET folder_id=?1 WHERE folder_id=?2", [folder, other])?,
                _ => writer
                    .db
                    .execute("UPDATE messages SET date=12 WHERE uid IN (12,101,220)", [])?,
            };
            for (threaded, asc, view) in &mut views {
                let expected = build(*threaded, *asc)?;
                let (_, _, splice) = view.refresh_since(seq, &HashSet::new())?.expect("incremental update");
                assert!(splice.is_some());
                assert_eq!(view.messages, expected.messages);
                assert_eq!(view.roots, expected.roots);
                assert_eq!(view.message_ids()?, expected.message_ids()?, "step {step}");
                assert_eq!(view.groups()?, expected.groups()?);
                for id in [1, 2, 3, 15, 250, 251, 252, 253, 254, 255, 256] {
                    assert_eq!(view.locate(id)?, expected.locate(id)?);
                    for forward in [false, true] {
                        assert_eq!(
                            view.neighbor(Some(id), forward, false, false)?,
                            expected.neighbor(Some(id), forward, false, false)?
                        );
                    }
                }
            }
            seq = writer.change_seq()?;
        }
        Ok(())
    }
}
