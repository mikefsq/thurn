//! Recover missing metadata from local headers without blocking the message list.
use super::{Priority, Store};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::io::{BufRead, BufReader, Read};

pub(super) fn read_header(path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut input = BufReader::new(file).take(256 * 1024);
    let mut header = Vec::new();
    loop {
        let start = header.len();
        if input.read_until(b'\n', &mut header)? == 0 {
            return Ok(None);
        }
        if matches!(&header[start..], b"\r\n" | b"\n") {
            return Ok(Some(header));
        }
    }
}

impl Store {
    pub fn start_header_backfill(
        accounts: Vec<String>,
        paths: crate::Paths,
        dirty: impl Fn() + Send + 'static,
    ) {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let result = Store::open(&paths).and_then(|store| {
                for account in accounts {
                    if let Some((folder, _)) = store.special_folder(&account, "sent")? {
                        loop {
                            match store.backfill_sent_headers(folder) {
                                Ok(0) => break,
                                Ok(_) => dirty(),
                                Err(e) => {
                                    log::warn!(account = account.as_str(); "Sent header index: {e:#}");
                                    break;
                                }
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                }
                while let Some(changed) = store.backfill_priorities()? {
                    if changed { dirty(); }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Ok(())
            });
            if let Err(e) = result {
                log::warn!("Message header index: {e:#}");
            }
        });
    }

    // Only databases upgraded from before priority support have a cursor.
    // Read files outside the transaction and only write non-normal priorities.
    pub(super) fn backfill_priorities(&self) -> Result<Option<bool>> {
        let Some(cursor) = self
            .db
            .query_row(
                "SELECT value FROM meta WHERE key='priority_cursor'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let rows = self.db.prepare_cached(
            "SELECT m.id, f.account, f.dir, m.file FROM messages m JOIN folders f ON f.id=m.folder_id
             WHERE m.id<=?1 AND m.body_state IN (1,3) AND m.file IS NOT NULL AND m.priority=0
             ORDER BY m.id DESC LIMIT 128"
        )?.query_map([cursor], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut priorities = Vec::new();
        for (id, account, dir, file) in &rows {
            let path = self.root(account).join(dir).join(file);
            let raw = match read_header(&path) {
                Ok(Some(raw)) => raw,
                Ok(None) => continue,
                Err(e) => {
                    log::warn!("Cannot read priority for message {id}: {e}");
                    continue;
                }
            };
            let priority = Priority::of(&raw);
            if priority != Priority::Normal {
                priorities.push((*id, file, priority));
            }
        }
        self.transaction(|s| {
            let mut update = s.db.prepare_cached(
                "UPDATE messages SET priority=?3 WHERE id=?1 AND file=?2 AND priority=0",
            )?;
            for (id, file, priority) in &priorities {
                update.execute(params![id, file, *priority as i8])?;
            }
            if rows.len() == 128 {
                s.db.execute(
                    "UPDATE meta SET value=min(value,?1) WHERE key='priority_cursor'",
                    [rows[127].0 - 1],
                )?;
            } else {
                s.db.execute("DELETE FROM meta WHERE key='priority_cursor'", [])?;
            }
            Ok(())
        })?;
        Ok(Some(!priorities.is_empty()))
    }
}
