use super::*;

const BLOB_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Largest message downloaded into memory. Providers refuse mail far smaller than this.
const MAX_BLOB: usize = 512 << 20;

/// Reuse the HTTP client across blob downloads to avoid a TLS handshake per message.
#[derive(Clone)]
pub(crate) struct Downloader {
    http: reqwest::Client,
    client: Arc<Client>,
}

impl Downloader {
    pub(crate) fn new(client: &Client) -> Result<Self> {
        Ok(Self {
            http: Self::http_client(client.base.as_str(), client.headers.clone(), BLOB_IDLE_TIMEOUT)?,
            client: Arc::new(client.clone()),
        })
    }

    pub(super) fn parallel(&self) -> usize {
        self.client.session().core_capabilities().unwrap().max_concurrent_requests().clamp(1, PARALLEL_DOWNLOADS)
    }

    pub(super) fn http_client(base: &str, mut headers: reqwest::header::HeaderMap, idle: Duration) -> Result<reqwest::Client> {
        headers.remove(reqwest::header::CONTENT_TYPE);
        Ok(thurn_net::dav::service_http(&reqwest::Url::parse(base)?)?
            .default_headers(headers)
            .redirect(crate::secure_redirects())
            .tcp_keepalive(Duration::from_secs(60))
            .connect_timeout(idle)
            .read_timeout(idle)
            .build()?)
    }

    pub(crate) async fn get(&self, blob: &str) -> Result<Vec<u8>> {
        let session = self.client.current().await?;
        let url = session.download_url()
            .replace("{accountId}", &self.client.account)
            .replace("{blobId}", blob)
            .replace("{name}", "message.eml")
            .replace("{type}", "message%2Frfc822");
        let mut wait = Duration::from_secs(1);
        for attempt in 0..8 {
            let slot = self.client.gate.acquire().await;
            let started = Instant::now();
            let resp = self.http.get(&url).send().await.with_context(|| {
                format!("Waiting for download headers, 0 body bytes received in {:.1}s", started.elapsed().as_secs_f64())
            })?;
            self.client.gate.observe(&resp, attempt);
            if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt < 7 {
                continue;
            }
            if resp.status() == reqwest::StatusCode::BAD_REQUEST && attempt < 7 {
                // Back off when JMAP reports a concurrency or request limit.
                let body = thurn_net::dav::read_limited(resp, 1 << 20).await.context("Reading JMAP download error response")?;
                let body = String::from_utf8_lossy(&body);
                if body.contains("error:limit") {
                    self.client.gate.defer(wait);
                    drop(slot);
                    wait = (wait * 2).min(Duration::from_secs(60));
                    continue;
                }
                anyhow::bail!("download failed (400): {body}");
            }
            let mut resp = resp.error_for_status()?;
            let expected = resp.content_length();
            let mut body = Vec::new();
            let mut last_progress = Instant::now();
            while let Some(chunk) = resp.chunk().await.with_context(|| {
                let size = match expected {
                    Some(total) => format!("{} of {total} bytes", body.len()),
                    None => format!("{} bytes", body.len()),
                };
                let since = if body.is_empty() { "since response headers" } else { "since last body data" };
                format!("Download interrupted after {size}, {:.1}s {since}, {:.1}s total",
                    last_progress.elapsed().as_secs_f64(), started.elapsed().as_secs_f64())
            })? {
                if !chunk.is_empty() {
                    last_progress = Instant::now();
                    anyhow::ensure!(body.len() + chunk.len() <= MAX_BLOB, "The message is larger than {} MiB", MAX_BLOB >> 20);
                    body.extend_from_slice(&chunk);
                }
            }
            return Ok(body);
        }
        unreachable!()
    }
}

fn base64_lines(raw: &[u8]) -> Vec<u8> {
    use base64::Engine;
    let enc = base64::engine::general_purpose::STANDARD.encode(raw);
    let mut out = Vec::with_capacity(enc.len() + enc.len() / 38);
    for chunk in enc.as_bytes().chunks(76) {
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// Return whole-message downloads separately from assembled partials. Re-encode decoded leaves as
/// base64. Use raw JSON because multipart sizes can be null.
pub(super) async fn without_attachments(
    client: &Client,
    dl: &Downloader,
    rids: &[String],
    uid_of: &HashMap<String, u32>,
    limit: u64,
    mut received: impl FnMut(u32, &str, Result<Vec<u8>>) -> Result<()>,
) -> Result<Vec<(u32, String)>> {
    use crate::partial::{Node, Path};
    use serde_json::{Value, json};
    struct Part {
        blob: Option<String>,
        headers: Vec<u8>,
    }
    fn headers_of(v: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        for h in v["headers"].as_array().into_iter().flatten() {
            out.extend_from_slice(h["name"].as_str().unwrap_or("").as_bytes());
            out.push(b':');
            out.extend_from_slice(h["value"].as_str().unwrap_or("").as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out
    }
    fn walk(v: &Value, path: &mut Path, parts: &mut HashMap<Path, Part>) -> Node {
        parts.insert(path.clone(), Part { blob: v["blobId"].as_str().map(str::to_string), headers: headers_of(v) });
        let ty = v["type"].as_str().unwrap_or("text/plain").to_ascii_lowercase();
        match v["subParts"].as_array() {
            Some(subs) if ty.starts_with("multipart/") => {
                let boundary = v["headers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|h| h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case("content-type")))
                    .and_then(|h| {
                        let v = h["value"].as_str()?;
                        let at = v.to_ascii_lowercase().find("boundary=")? + 9;
                        let rest = &v[at..];
                        Some(match rest.strip_prefix('"') {
                            Some(q) => q.split('"').next().unwrap_or("").to_string(),
                            None => rest.split(|c: char| c == ';' || c.is_whitespace()).next().unwrap_or("").to_string(),
                        })
                    })
                    .unwrap_or_default();
                let mut children = vec![];
                for (i, c) in subs.iter().enumerate() {
                    path.push(i as u32 + 1);
                    children.push(walk(c, path, parts));
                    path.pop();
                }
                Node::Multipart { boundary, children }
            }
            _ => Node::Leaf {
                content_type: ty,
                attachment: v["disposition"].as_str().is_some_and(|d| d.eq_ignore_ascii_case("attachment")),
                size: v["size"].as_u64().unwrap_or(0),
            },
        }
    }

    let mut whole = vec![];
    let mut pending = rids;
    while !pending.is_empty() {
        let session = client.current().await?;
        let size = session.core_capabilities().context("Missing core capabilities")?.max_objects_in_get().clamp(1, GET_CHUNK);
        let chunk = &pending[..size.min(pending.len())];
        pending = &pending[chunk.len()..];
        let args = json!({
            "accountId": client.account, "ids": chunk,
            "properties": ["id", "blobId", "messageId", "bodyStructure"],
            "bodyProperties": ["partId", "blobId", "size", "headers", "type", "disposition", "subParts"],
        });
        let result: Value = metadata::read("Email/get", || {
            client.single(transport::MAIL, &client.account, "Email/get", &args, BLOB_IDLE_TIMEOUT)
        }).await?;
        anyhow::ensure!(result["accountId"] == client.account, "Unexpected account in Email/get response");
        for e in collections::array(&result, "list")? {
            let (Some(rid), Some(blob)) = (e["id"].as_str(), e["blobId"].as_str()) else { continue };
            let Some(&uid) = uid_of.get(rid) else { continue };
            let mut parts = HashMap::new();
            if e["bodyStructure"].is_null() {
                whole.push((uid, blob.to_string()));
                continue;
            }
            let root = walk(&e["bodyStructure"], &mut vec![], &mut parts);
            let Some(omit) = crate::partial::plan(&root, limit) else {
                whole.push((uid, blob.to_string()));
                continue;
            };
            let keep: Vec<(Path, String)> = crate::partial::sections(&root, &omit)
                .into_iter()
                .filter(|(_, mime)| !*mime)
                .filter_map(|(p, _)| Some((p.clone(), parts.get(&p)?.blob.clone()?)))
                .collect();
            let bodies = futures::stream::iter(keep)
                .map(|(p, b)| async move { dl.get(&b).await.map(|raw| (p, raw)) })
                .buffer_unordered(dl.parallel())
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .collect::<Result<HashMap<Path, Vec<u8>>>>();
            let bodies = match bodies {
                Ok(bodies) => bodies,
                Err(error) => { received(uid, blob, Err(error))?; continue; }
            };
            let kept: std::collections::HashSet<Path> = bodies.keys().cloned().collect();
            let mime = |p: &[u32]| -> Option<Vec<u8>> {
                let h = &parts.get(p)?.headers;
                if !kept.contains(p) {
                    return Some(h.clone());
                }
                // JMAP returns decoded bytes. Restore the transfer encoding for the reconstructed
                // MIME part.
                let text = String::from_utf8_lossy(h);
                let mut out: Vec<u8> = text
                    .split("\r\n")
                    .filter(|l| !l.is_empty() && !l.to_ascii_lowercase().starts_with("content-transfer-encoding:"))
                    .flat_map(|l| [l.as_bytes(), b"\r\n"].concat())
                    .collect();
                out.extend_from_slice(b"Content-Transfer-Encoding: base64\r\n\r\n");
                Some(out)
            };
            let body = |p: &[u32]| bodies.get(p).map(|b| base64_lines(b));
            let message_id = e["messageId"][0].as_str().unwrap_or(rid).to_string();
            // RFC 8621 uses the message headers for the root body part.
            let header = parts.get(&Vec::<u32>::new()).map(|p| p.headers.clone()).unwrap_or_default();
            match crate::partial::assemble(&header, &root, &omit, &message_id, &mime, &body) {
                Some(raw) => received(uid, blob, Ok(raw))?,
                None => whole.push((uid, blob.to_string())),
            }
        }
    }
    Ok(whole)
}

pub(super) struct DownloadedBody {
    pub(super) target: CapturedTarget,
    pub(super) blob: String,
    pub(super) result: Result<Vec<u8>>,
}

/// Keep only active requests across pages and mailbox checks. Dropping the
/// worker on disconnect cancels the requests, leaving their rows pending.
#[derive(Default)]
pub(super) struct Backfill {
    pub(super) ready: BodyBatch,
    pub(super) progress: OfflineProgress,
    pub(super) folder: Option<i64>,
    pub(super) active: HashSet<i64>,
    pub(super) previous_session: HashSet<i64>,
    pub(super) downloads: tokio::task::JoinSet<DownloadedBody>,
}

impl Backfill {
    fn start(&mut self, dl: &Downloader, target: CapturedTarget, blob: String) {
        let dl = dl.clone();
        self.active.insert(target.id);
        self.downloads.spawn(async move {
            let result = dl.get(&blob).await;
            DownloadedBody { target, blob, result }
        });
    }

    pub(super) async fn finish_one(&mut self, ctx: &Ctx, store: &mut Store, fid: i64, name: &str) -> Result<()> {
        let body = self.ready.wait(self.downloads.join_next(), ctx, store, fid, name, &mut self.progress)
            .await?.context("No active JMAP download")??;
        self.active.remove(&body.target.id);
        // Keep successful in-flight transfers across token renewal. A 401 from
        // an old request leaves its row pending for the new session to fetch.
        if self.previous_session.remove(&body.target.id) && body.result.as_ref().is_err_and(unauthorized) {
            return Ok(());
        }
        self.save(ctx, store, fid, name, body, false)
    }

    pub(super) fn save(&mut self, ctx: &Ctx, store: &mut Store, folder: i64, name: &str, body: DownloadedBody, partial: bool) -> Result<()> {
        let DownloadedBody { target, blob, result } = body;
        ctx.network.check()?;
        if !partial && let Ok(raw) = result {
            if self.ready.add(Body { target, raw: Some(raw), blob: Some(blob) }) {
                self.ready.commit(ctx, store, folder, name, &mut self.progress)?;
            }
            return Ok(());
        }
        // Partial assembly is sequential. Commit it and individual failures
        // immediately, including when credentials must be refreshed.
        self.ready.commit(ctx, store, folder, name, &mut self.progress)?;
        if target.folder != folder { return Ok(()); }
        let raw = match result {
            Ok(raw) => raw,
            Err(e) if unauthorized(&e) => return Err(e.context("JMAP body download")),
            Err(error) => {
                if let Some(stopped) = crate::sync::body_batch::record_failure(store, &target)? {
                    let reference = crate::logging::request_ref(&blob);
                    let action = if stopped { "paused until opened" } else { "deferred" };
                    let message = format!("JMAP body download {reference} {action}: {error:#}");
                    if crate::sync::network::interrupted(&error) { ctx.status(message); }
                    else { ctx.error(message); }
                }
                return Ok(());
            }
        };
        let attempts = store.transaction(|s| {
            if !s.still_current(&target)? { return Ok(None); }
            let Some(n) = s.pending_body_attempts(target.id, folder, target.uid)? else { return Ok(None) };
            s.store_partial(folder, target.uid, &raw)?;
            Ok(Some(n))
        })?;
        let Some(attempts) = attempts else { return Ok(()) };
        if attempts > 0 {
            let reference = crate::logging::request_ref(&blob);
            log::info!(account = ctx.acct.name.as_str(); "JMAP body download {reference} recovered after {attempts} failures ({} bytes)", raw.len());
        }
        ctx.downloaded(1, raw.len());
        self.progress.advance(ctx, name, 1);
        Ok(())
    }
}

/// Keep slots busy across metadata pages. A slow blob occupies one slot,
/// while the next page can start as soon as another slot is free.
pub(super) async fn fetch_bodies(ctx: &Ctx, client: &Client, dl: &Downloader, store: &mut Store, fid: i64, name: &str, queue: &mut Backfill) -> Result<usize> {
    ctx.network.check()?;
    let policy = &ctx.acct.sync;
    // A push can interrupt a page with every request slot occupied. Free one
    // before issuing another Email/get, even on a single-connection server.
    while queue.downloads.len() >= dl.parallel() {
        queue.finish_one(ctx, store, fid, name).await?;
        queue.ready.commit(ctx, store, fid, name, &mut queue.progress)?;
        store.flush()?;
        ctx.send(Event::Changed(fid));
    }
    let mut missing = store.downloads_due(fid, policy.bodies.since(), policy.max_body_size, BODY_BATCH + queue.active.len(), false)?;
    if missing.is_empty() && policy.attachments == crate::config::Attachments::All {
        missing.extend(store.downloads_due(fid, policy.bodies.since(), policy.max_body_size, BODY_BATCH + queue.active.len(), true)?);
    }
    missing.retain(|(_, id, _)| !queue.active.contains(id));
    missing.truncate(BODY_BATCH);
    let count = missing.len() + queue.active.len();
    if count == 0 {
        return Ok(0);
    }
    queue.folder = Some(fid);
    queue.progress.begin(ctx, store, fid, name, count, BODY_BATCH)?;
    let mut rids = Vec::new();
    let mut uid_of = HashMap::new();
    let more = missing.len() == BODY_BATCH && policy.attachments == crate::config::Attachments::All;
    let mut by_uid = HashMap::new();
    for (uid, id, _) in missing {
        let Some(t) = store.capture(id, IdentityKind::Remote)? else { continue };
        if t.folder != fid || t.uid != uid { continue; }
        uid_of.insert(t.rid()?.to_owned(), uid);
        rids.push(t.rid()?.to_owned());
        by_uid.insert(uid, t);
    }
    if rids.is_empty() && queue.active.is_empty() { return Ok(0); }
    let wanted = match policy.attachments {
        crate::config::Attachments::All => get_emails(client, &rids, &[Property::Id, Property::BlobId])
            .await?.iter().filter_map(|e| Some((*uid_of.get(e.id()?)?, e.blob_id()?.to_string()))).collect(),
        crate::config::Attachments::UpTo(limit) => without_attachments(client, dl, &rids, &uid_of, limit,
            |uid, blob, result| {
                let target = by_uid.remove(&uid).context("Unexpected JMAP body ID")?;
                let body = DownloadedBody { target, blob: blob.to_owned(), result };
                queue.save(ctx, store, fid, name, body, true)
            }).await?,
    };
    let mut wanted = wanted.into_iter();
    client.current().await?;
    let parallel = dl.parallel();
    loop {
        while queue.downloads.len() < parallel {
            let Some((uid, blob)) = wanted.next() else { break };
            let target = by_uid.remove(&uid).context("Unexpected JMAP body ID")?;
            queue.start(dl, target, blob);
        }
        if queue.downloads.is_empty() || (more && queue.downloads.len() < parallel) { break; }
        queue.finish_one(ctx, store, fid, name).await?;
    }
    for target in by_uid.into_values() {
        if queue.ready.add(Body { target, raw: None, blob: None }) {
            queue.ready.commit(ctx, store, fid, name, &mut queue.progress)?;
        }
    }
    queue.ready.commit(ctx, store, fid, name, &mut queue.progress)?;
    store.flush()?;
    ctx.send(Event::Changed(fid));
    Ok(count)
}

#[cfg(test)]
#[path = "bodies_tests.rs"]
mod tests;
