//! Small local commits for Graph and JMAP backfill. No SQLite transaction
//! spans a network wait. Interactive fetches bypass this buffer.
use super::{Ctx, OfflineProgress, Store};
use anyhow::Result;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const MAX_MESSAGES: usize = 8;
const MAX_BYTES: usize = 2 << 20;
const MAX_WAIT: Duration = Duration::from_millis(400);

pub(crate) struct Body {
    pub target: crate::store::CapturedTarget,
    pub raw: Option<Vec<u8>>, // None: skipped by policy or no longer available
    pub blob: Option<String>, // JMAP retry diagnostics
}

#[derive(Default)]
pub(crate) struct BodyBatch {
    bodies: Vec<Body>,
    bytes: usize,
    deadline: Option<Instant>,
}

impl BodyBatch {
    pub fn add(&mut self, body: Body) -> bool {
        self.deadline
            .get_or_insert_with(|| Instant::now() + MAX_WAIT);
        self.bytes += body.raw.as_ref().map_or(0, Vec::len);
        self.bodies.push(body);
        self.bodies.len() >= MAX_MESSAGES || self.bytes >= MAX_BYTES
    }

    /// Keep the next transfer running while committing earlier arrivals on time.
    pub async fn wait<T>(
        &mut self,
        request: impl Future<Output = T>,
        ctx: &Ctx,
        store: &mut Store,
        folder: i64,
        name: &str,
        progress: &mut OfflineProgress,
    ) -> Result<T> {
        tokio::pin!(request);
        if let Some(deadline) = self.deadline {
            if let Ok(result) = timeout_at(deadline, &mut request).await {
                return Ok(result);
            }
            self.commit(ctx, store, folder, name, progress)?;
        }
        Ok(request.await)
    }

    pub fn commit(
        &mut self,
        ctx: &Ctx,
        store: &Store,
        folder: i64,
        name: &str,
        progress: &mut OfflineProgress,
    ) -> Result<()> {
        if self.bodies.is_empty() {
            return Ok(());
        }
        let mut recovered = Vec::new();
        let count = store.transaction(|s| {
            let mut count = 0;
            for body in &self.bodies {
                // Recheck identity under the write lock. Another fetch or a
                // move can have completed while this batch was filling.
                let t = &body.target;
                if t.folder != folder || !s.still_current(t)? { continue; }
                let Some(attempts) = s.pending_body_attempts(t.id, folder, t.uid)?
                else {
                    continue;
                };
                if let Some(raw) = &body.raw {
                    s.store_body(folder, t.uid, raw)?;
                    if attempts > 0
                        && let Some(blob) = &body.blob
                    {
                        recovered.push((crate::logging::request_ref(blob), attempts, raw.len()));
                    }
                } else {
                    s.mark_body_unavailable(folder, &[t.uid])?;
                }
                count += 1;
            }
            Ok(count)
        })?;
        for (reference, attempts, bytes) in recovered {
            log::info!(account = ctx.acct.name.as_str(); "JMAP body download {reference} recovered after {attempts} failures ({bytes} bytes)");
        }
        if self.bytes > 0 {
            ctx.downloaded(self.bodies.iter().filter(|b| b.raw.is_some()).count(), self.bytes);
        }
        self.bodies.clear();
        self.bytes = 0;
        self.deadline = None;
        if count > 0 {
            progress.advance(ctx, name, count);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::parse_header, sync::maildir_tests::fixture};

    const RAW: &[u8] = b"Subject: Backfill\r\nFrom: a@example.org\r\n\r\nplatypus\r\n";

    #[tokio::test]
    async fn batches_release_on_size_or_time_and_preserve_interactive_reads() -> Result<()> {
        let (_dir, ctx, mut store, folder, _, _events) = fixture();
        let headers = (1..=MAX_MESSAGES as u32 + 1)
            .map(|uid| parse_header(uid, RAW, None, RAW.len() as u32, 0))
            .collect::<Vec<_>>();
        store.insert_headers(folder, &headers)?;
        let reader = Store::open_reader(&ctx.paths)?;
        let mut pending =
            store.pending_downloads(folder, None, i64::MAX as u64, MAX_MESSAGES + 1)?;
        let (last, last_id) = pending.pop().unwrap();
        let mut batch = BodyBatch::default();
        let mut progress = OfflineProgress::default();
        let body = |_, message| Body {
            target: reader.capture(message, crate::store::IdentityKind::Imap).unwrap().unwrap(),
            raw: Some(RAW.to_vec()),
            blob: None,
        };
        for (i, &(uid, message)) in pending.iter().enumerate() {
            assert_eq!(batch.add(body(uid, message)), i + 1 == MAX_MESSAGES);
        }
        assert!(reader.load_body(pending[0].1)?.is_none());
        let interactive = b"Subject: Backfill\r\n\r\ninteractive\r\n";
        store.store_body(folder, pending[0].0, interactive)?;
        batch.commit(&ctx, &store, folder, "INBOX", &mut progress)?;
        assert_eq!(progress.processed, MAX_MESSAGES - 1);
        assert_eq!(
            reader.load_body(pending[0].1)?.as_deref(),
            Some(interactive.as_slice())
        );
        assert_eq!(reader.load_body(pending[1].1)?.as_deref(), Some(RAW));

        assert!(!batch.add(body(last, last_id)));
        // A slow next request must not delay the preceding result.
        let slow = async {
            tokio::time::sleep(MAX_WAIT * 2).await;
            42
        };
        assert_eq!(
            batch
                .wait(slow, &ctx, &mut store, folder, "INBOX", &mut progress)
                .await?,
            42
        );
        assert_eq!(reader.load_body(last_id)?.as_deref(), Some(RAW));
        assert_eq!(progress.processed, MAX_MESSAGES);
        assert!(batch.add(Body {
            raw: Some(vec![0; MAX_BYTES]),
            ..body(last, last_id)
        }));
        Ok(())
    }

    #[test]
    fn body_indexing_keeps_substring_search_current() -> Result<()> {
        let (_dir, _ctx, mut store, folder, _, _events) = fixture();
        store.insert_headers(folder, &[parse_header(1, RAW, None, RAW.len() as u32, 0)])?;
        store.store_body(folder, 1, RAW)?;
        assert_eq!(store.search("subject:ckfil", None, 10)?.len(), 1);
        assert_eq!(store.search("platypus", None, 10)?.len(), 1);
        let with_file = b"Subject: Backfill\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=agenda.pdf\r\n\r\ncontent\r\n--x--\r\n";
        store.store_body(folder, 1, with_file)?;
        assert_eq!(store.search("filename:genda", None, 10)?.len(), 1);
        store.store_body(folder, 1, RAW)?;
        assert!(store.search("filename:genda", None, 10)?.is_empty());
        Ok(())
    }
}
