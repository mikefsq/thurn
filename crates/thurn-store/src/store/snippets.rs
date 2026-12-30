use super::*;
use std::io::Read;

impl Store {
    /// A missing row is different from a cached empty body. Never open mail here.
    pub fn snippets(&self, ids: &[i64]) -> Result<HashMap<i64, String>> {
        let mut out = HashMap::new();
        for batch in ids.chunks(256) {
            let marks = std::iter::repeat_n("?", batch.len())
                .collect::<Vec<_>>()
                .join(",");
            let mut query = self.db.prepare(&format!(
                "SELECT message,excerpt FROM message_snippets WHERE message IN ({marks})"
            ))?;
            for row in query.query_map(rusqlite::params_from_iter(batch), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })? {
                let (id, text): (i64, String) = row?;
                out.insert(id, crate::visible_text(&text).into_owned());
            }
        }
        Ok(out)
    }

    /// Fill gaps left by older indexes after scrolling stops. Never fetch mail,
    /// change download state, or hold a database transaction while parsing.
    pub fn backfill_snippets(&self, ids: &[i64]) -> Result<HashMap<i64, String>> {
        const LIMIT: u64 = 8 << 20;
        let mut pending = Vec::new();
        let mut query = self.db.prepare(
            "SELECT f.account,f.dir,m.file,coalesce(m.sha256,m.partial_sha256)
            FROM messages m JOIN folders f ON f.id=m.folder_id
            WHERE m.id=?1 AND m.file IS NOT NULL AND m.body_state IN (1,3)
            AND NOT EXISTS (SELECT 1 FROM message_snippets WHERE message=m.id)",
        )?;
        for &id in ids {
            let Some(((path, file), hash)) = query
                .query_row([id], |r| {
                    Ok((self.message_path(r)?, r.get::<_, Option<String>>(3)?))
                })
                .optional()?
            else {
                continue;
            };
            if !path
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= LIMIT)
            {
                continue;
            }
            let Ok(input) = std::fs::File::open(path) else {
                continue;
            };
            let mut raw = Vec::new();
            if input.take(LIMIT + 1).read_to_end(&mut raw).is_err()
                || raw.len() as u64 > LIMIT
                || hash.as_ref().is_some_and(|h| *h != sha_hex(&raw))
            {
                continue;
            }
            let mime = crate::attachments::PreviewMime::for_index(&raw);
            let excerpt = MessageParser::default()
                .parse(mime.raw())
                .and_then(|msg| {
                    msg.text_bodies().next()
                        .map(|text| thurn_render::preview_excerpt(&text))
                })
                .unwrap_or_default();
            pending.push((id, file, hash, excerpt));
        }
        if !pending.is_empty() {
            self.transaction(|s| {
                let mut put = s.db.prepare(
                    "INSERT OR IGNORE INTO message_snippets(message,excerpt)
                    SELECT id,?2 FROM messages WHERE id=?1 AND file=?3 AND body_state IN (1,3)
                    AND coalesce(sha256,partial_sha256) IS ?4",
                )?;
                for (id, file, hash, excerpt) in pending {
                    put.execute(params![id, excerpt, file, hash])?;
                }
                Ok(())
            })?;
        }
        self.snippets(ids)
    }
}

#[test]
fn snippets_follow_local_bodies() -> Result<()> {
    use super::test_util::*;
    let (_dir, mut s, f) = followup_store()?;
    add(&mut s, f, 1, &msg(1, "Subject"), 0);
    let id = s.ids_for_uids(f, &[1])?[0];
    assert_eq!(s.snippets(&[id])?[&id], "body 1 quarterly widgets");
    s.db.execute("DELETE FROM message_snippets", [])?;
    assert!(s.snippets(&[id])?.is_empty());
    assert_eq!(s.backfill_snippets(&[id])?[&id], "body 1 quarterly widgets");
    s.store_partial(f, 1, b"Subject: Hi\r\n\r\nPartial\r\n> old text")?;
    assert_eq!(s.snippets(&[id])?[&id], "Partial");
    let html = b"Content-Type: text/html\r\n\r\n<p>Hello   again</p>";
    s.store_body(f, 1, html)?;
    assert_eq!(s.snippets(&[id])?[&id], "Hello again");
    s.forget(f, 1)?;
    assert!(s.backfill_snippets(&[id])?.is_empty());
    Ok(())
}
