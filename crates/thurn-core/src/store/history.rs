//! A worker keeps one aggregate per address, independent of the number of
//! messages. Only changed senders need an indexed lookup. Newly arrived Sent
//! mail extends recipient statistics without reparsing the entire folder.
use super::Store;
use crate::compose::{Addr, parse_addrs};
use anyhow::Result;
use rusqlite::OptionalExtension;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct MailHistory {
    cursor: Option<i64>,
    sent_folders: Vec<i64>,
    senders: HashMap<String, (String, String, u32, i64)>,
    recipients: HashMap<String, (Addr, u32, i64)>,
}

impl MailHistory {
    pub fn entries(&self) -> impl Iterator<Item = (Option<String>, &str, bool, i64, u32)> {
        self.senders
            .values()
            .map(|(name, email, n, date)| (Some(name.clone()), email.as_str(), false, *date, *n))
            .chain(
                self.recipients
                    .values()
                    .map(|(a, n, date)| (a.name.clone(), a.email.as_str(), true, *date, *n)),
            )
    }

    fn add_sent(&mut self, recipients: &str, date: i64) {
        for a in parse_addrs(recipients) {
            let key = a.email.trim().to_ascii_lowercase();
            let (addr, count, last) = self.recipients.entry(key).or_insert_with(|| {
                (
                    Addr {
                        email: a.email.clone(),
                        name: None,
                    },
                    0,
                    0,
                )
            });
            if addr.name.is_none() {
                addr.name = a.name.filter(|n| !n.trim().is_empty() && !n.contains('@'));
            }
            *count += 1;
            *last = (*last).max(date);
        }
    }

    /// A failed read discards the cursor, so a partial update is never replayed.
    pub fn refresh(&mut self, store: &Store) -> Result<bool> {
        let db = &store.db;
        let tx = db.unchecked_transaction()?;
        let seq = store.change_seq()?;
        let prev = self.cursor.take();
        let sent = tx
            .prepare("SELECT id FROM folders WHERE special='sent' ORDER BY id")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        let oldest: Option<i64> = tx.query_row("SELECT min(seq) FROM changes", [], |r| r.get(0))?;
        let mut full = prev.is_none_or(|p| p > seq || (p != seq && oldest.is_none_or(|s| s > p + 1)));
        let mut reread_sent = sent != self.sent_folders;
        let mut senders = HashSet::new();
        let mut appended = Vec::new();
        if !full && prev != Some(seq) {
            // One message can have several changes in the interval. Read its
            // final address and keep former addresses for deletes/corrections.
            let mut q = tx.prepare(
                "SELECT c.message,c.kind,c.old_folder,c.old_sender,m.folder_id,m.sender_addr
                 FROM changes c LEFT JOIN messages m ON m.id=c.message
                 WHERE c.seq>?1 AND c.kind IN ('position','layout','thread','history') ORDER BY c.seq",
            )?;
            let mut rows = q.query([prev])?;
            let mut seen = HashSet::new();
            while let Some(row) = rows.next()? {
                if row.get_ref(1)?.as_str()? == "history" {
                    full = true;
                    break;
                }
                let id: i64 = row.get(0)?;
                let old: Option<i64> = row.get(2)?;
                let current: Option<i64> = row.get(4)?;
                if let Some(key) = row.get::<_, Option<String>>(3)? {
                    senders.insert(key);
                }
                if old.is_some_and(|f| sent.contains(&f)) {
                    reread_sent = true;
                }
                if !seen.insert(id) {
                    continue;
                }
                if seen.len() > 4096 {
                    full = true;
                    break;
                }
                if let Some(key) = row.get::<_, Option<String>>(5)?.filter(|a| !a.is_empty()) {
                    senders.insert(key.to_ascii_lowercase());
                }
                if current.is_some_and(|f| sent.contains(&f)) {
                    if row.get_ref(1)?.as_str()? == "position" && old.is_none() {
                        appended.push(id);
                    } else {
                        // Corrections to old Sent headers can remove the last
                        // occurrence of a recipient or change its latest date.
                        reread_sent = true;
                    }
                }
            }
        }
        let changed = full || reread_sent || !senders.is_empty() || !appended.is_empty();
        if full {
            self.senders = store
                .senders()?
                .into_iter()
                .map(|r| (r.1.to_ascii_lowercase(), r))
                .collect();
        } else {
            // A single key needs no GROUP BY (which builds a temporary
            // B-tree). Suppress the aggregate row when the last mail is gone.
            let mut q = tx.prepare(
                "SELECT max(sender),sender_addr,count(*),max(date) FROM messages
                 WHERE sender_addr!='' AND lower(sender_addr)=?1 HAVING count(*)>0",
            )?;
            for key in senders {
                let row = q
                    .query_row([&key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .optional()?;
                if let Some(r) = row {
                    self.senders.insert(key, r);
                } else {
                    self.senders.remove(&key);
                }
            }
        }
        if full || reread_sent {
            self.recipients.clear();
            for (recipients, date) in store.sent_recipients()? {
                self.add_sent(&recipients, date);
            }
        } else if !appended.is_empty() {
            let mut q = tx.prepare("SELECT recipients,date FROM messages WHERE id=?1")?;
            for id in appended {
                let (recipients, date): (String, i64) = q.query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
                self.add_sent(&recipients, date);
            }
        }
        tx.commit()?;
        self.sent_folders = sent;
        self.cursor = Some(seq);
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Paths, store::parse_header};

    #[test]
    fn incremental_history_matches_a_fresh_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            config_file: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
        };
        let mut store = Store::open(&paths)?;
        let inbox = store.upsert_folder("a", "Inbox", None, Some("inbox"), true)?;
        let sent = store.upsert_folder("a", "Sent", None, Some("sent"), true)?;
        let header = |uid| {
            parse_header(
                uid,
                b"From: Someone <sender@example.org>\r\nTo: First <first@example.org>\r\n\r\n",
                Some(uid as i64),
                2,
                0,
            )
        };
        let mut cache = MailHistory::default();
        let check = |cache: &mut MailHistory, store: &Store| -> Result<()> {
            let mut cold = MailHistory::default();
            cold.refresh(store)?;
            cache.refresh(store)?;
            assert_eq!(cache.senders, cold.senders);
            assert_eq!(cache.recipients, cold.recipients);
            Ok(())
        };
        store.insert_headers(inbox, &[header(1), header(2)])?;
        check(&mut cache, &store)?;
        store.set_flag(1, crate::store::SEEN, true)?;
        assert!(!cache.refresh(&store)?);
        store.insert_headers(sent, &[header(3), header(4)])?;
        check(&mut cache, &store)?;
        assert_eq!(cache.recipients["first@example.org"].1, 2);
        store
            .db
            .execute("UPDATE messages SET folder_id=?1 WHERE uid=1", [sent])?;
        check(&mut cache, &store)?;
        store.db.execute(
            "UPDATE messages SET sender_addr='other@example.org', recipients='second@example.org' WHERE uid=3",
            [],
        )?;
        check(&mut cache, &store)?;
        store.db.execute("DELETE FROM messages WHERE uid IN (1,3)", [])?;
        check(&mut cache, &store)?;
        assert!(!cache.senders.contains_key("other@example.org"));
        store.db.execute("UPDATE messages SET date=date+100", [])?;
        store.prune_changes(1)?;
        check(&mut cache, &store)?;
        store.db.execute("DELETE FROM folders WHERE id=?1", [sent])?;
        check(&mut cache, &store)?;
        assert!(cache.recipients.is_empty());
        Ok(())
    }
}
