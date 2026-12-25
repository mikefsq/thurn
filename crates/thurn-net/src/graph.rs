//! Shared Graph HTTP transport. Credentials belong to a session, never to the pool.
pub use crate::config::graph_endpoint::base;
pub(crate) use crate::config::graph_endpoint::fixture_token;
#[cfg(test)] use crate::config::graph_endpoint::resolve;
use anyhow::{Context, Result, bail};
use serde_json::Value;
#[cfg(test)] use serde_json::json;
use std::time::Duration;

/// Build a `/me/...` address. IDs are percent-encoded and cannot leave their segment.
pub fn endpoint(parts: &[&str]) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(&base())?;
    let mut path = url.path_segments_mut().map_err(|_| anyhow::anyhow!("Invalid Graph endpoint"))?;
    path.pop_if_empty().push("me");
    for part in parts {
        // The URL parser drops tabs and newlines, so ".\t." would become "..".
        anyhow::ensure!(!matches!(*part, "" | "." | "..") && !part.chars().any(char::is_control), "Invalid Graph identifier");
        path.push(part);
    }
    drop(path);
    Ok(url)
}

/// Address saved as a cached object's identity. Saved rows hold the raw ID, so
/// refuse an ID that encoding would change.
pub fn object_url(kind: &str, id: &str) -> Result<String> {
    let url = String::from(endpoint(&[kind, id])?);
    anyhow::ensure!(url.ends_with(&format!("/{id}")), "Invalid Graph identifier");
    Ok(url)
}

/// POST is a mutation unless the caller declares a read-only operation
/// (an all-GET batch or an availability query).
#[derive(Clone, Copy)]
pub enum Operation { Get, ReadPost, Post, Patch, Delete }

impl Operation {
    fn method(self) -> reqwest::Method {
        use reqwest::Method;
        match self {
            Self::Get => Method::GET,
            Self::ReadPost | Self::Post => Method::POST,
            Self::Patch => Method::PATCH,
            Self::Delete => Method::DELETE,
        }
    }

    fn replayable(self) -> bool { matches!(self, Self::Get | Self::ReadPost | Self::Delete) }
}

use crate::transfer;
const API_TOTAL: Duration = Duration::from_secs(60);
const READ_IDLE: Duration = Duration::from_secs(60);
/// Largest Graph JSON response read into memory.
const MAX_RESPONSE: u64 = 128 << 20;

#[derive(Clone, Copy, PartialEq)]
enum Transfer { Api, Delta, Download, Upload, Batch(usize) }

mod budget;

#[derive(Debug)]
pub struct RenewalFailed;
impl std::fmt::Display for RenewalFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Graph token renewal failed") }
}

pub struct Graph {
    origin: String,
    http: reqwest::Client,
    token: std::sync::RwLock<String>,
    budget: std::sync::Arc<budget::Budget>,
    background: bool,
    mail_account: Option<(Box<crate::config::Account>, crate::Paths)>,
}

fn http_error(method: &reqwest::Method, url: &str, status: reqwest::StatusCode, detail: &str) -> anyhow::Error {
    let message = match status {
        reqwest::StatusCode::PRECONDITION_FAILED => return anyhow::Error::msg(status).context(Conflict::Changed),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            format!("Microsoft 365 refused access ({status}). Sign in again in Account Settings → Servers.")
        }
        s if s.is_redirection() => format!("{method} {url}: Microsoft Graph answered with a redirect ({status}), which thurn doesn't follow"),
        _ => format!("{method} {url}: {status} {}", detail.chars().take(300).collect::<String>()),
    };
    anyhow::Error::msg(status).context(message)
}

/// Only send the token to URLs matching the configured Graph origin.
pub fn on_graph(url: &str, base: &str) -> bool {
    match (reqwest::Url::parse(url), reqwest::Url::parse(base)) {
        (Ok(u), Ok(b)) => crate::dav::require_https(&u).is_ok() && u.origin() == b.origin(),
        _ => false,
    }
}

/// Treat an empty success body as a valid Graph response.
fn reply_body(text: &str) -> Result<Value> {
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(text).context("the reply isn't valid JSON")
}

/// Parse one page and validate its continuation before following it.
fn page(v: Value) -> Result<(Vec<Value>, Option<String>)> {
    let Value::Object(mut m) = v else { bail!("the listing reply isn't a JSON object") };
    let Some(Value::Array(items)) = m.remove("value") else { bail!("the listing reply has no list of entries") };
    if items.iter().any(|i| i["id"].as_str().is_none_or(|id| id.trim().is_empty())) {
        bail!("a listed entry has no id");
    }
    let next = match m.remove("@odata.nextLink") {
        None | Some(Value::Null) => None,
        Some(Value::String(u)) if on_graph(&u, &base()) => Some(u),
        Some(other) => bail!("the listing continues at an unexpected address: {other}"),
    };
    Ok((items, next))
}

pub fn is_not_found(error: &anyhow::Error) -> bool {
    error.downcast_ref::<reqwest::StatusCode>() == Some(&reqwest::StatusCode::NOT_FOUND)
}

/// Reject redirects because HTTP 307 and 308 can forward private request bodies to another host.
fn client(base: &str) -> Result<reqwest::Client> {
    Ok(crate::dav::service_http(&reqwest::Url::parse(base)?)?
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(60))
        .user_agent(concat!("thurn/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

// Report the type of request without emitting IDs, filters, or cursor URLs.
fn resource(url: &str) -> &'static str {
    let path = url.split('?').next().unwrap_or_default();
    if path.ends_with("/$batch") { "batch" }
    else if path.ends_with("/messages/delta") { "message delta" }
    else if path.ends_with("/calendarView/delta") { "calendar delta" }
    else if path.ends_with("/calendars") { "calendar list" }
    else if path.contains("/todo/") { "tasks" }
    else if path.contains("/contact") { "contacts" }
    else if path.contains("/attachments") { "attachments" }
    else if path.contains("/events") || path.contains("/calendar") { "events" }
    else if path.contains("/messages") { "messages" }
    else if path.contains("/mailFolders") { "folders" }
    else { "other" }
}

fn batch_delay(reply: &Value) -> Option<Duration> {
    reply["responses"].as_array()?.iter().filter_map(|r| {
        if !matches!(r["status"].as_u64(), Some(429 | 503)) { return None; }
        let header = r["headers"].as_object().and_then(|h| h.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after")).map(|(_, v)| v));
        if let Some(sec) = header.and_then(Value::as_u64) { return Some(Duration::from_secs(sec)); }
        Some(crate::retry::server_delay(header.and_then(Value::as_str), 0))
    }).max()
}

#[test]
fn batch_honors_longest_throttle_even_on_http_success() {
    assert_eq!(batch_delay(&json!({"responses":[
        {"status":200},{"status":429,"headers":{"Retry-After":"91"}},
        {"status":429,"headers":{"retry-after":125}},{"status":404}
    ]})), Some(Duration::from_secs(125)));
    assert_eq!(batch_delay(&json!({"responses":[{"status":429}]})), Some(Duration::from_secs(2)));
}

static HTTP: std::sync::LazyLock<Result<reqwest::Client, String>> =
    std::sync::LazyLock::new(|| client(&base()).map_err(|e| format!("{e:#}")));

impl Graph {
    pub fn new(token: String) -> Result<Graph> {
        let token = fixture_token()?.unwrap_or(token);
        let origin = base();
        Ok(Graph {
            http: HTTP.clone().map_err(anyhow::Error::msg)?,
            origin,
            token: token.into(),
            budget: Default::default(), background: false, mail_account: None,
        })
    }

    /// Scope scheduling to the mailbox, independent of OAuth scope or token.
    pub fn for_account(acct: &crate::config::Account, token: String) -> Result<Self> {
        let mut g = Self::new(token)?;
        let user = acct.user();
        g.budget = budget::shared(if user.is_empty() { &acct.name } else { user }, &acct.name);
        Ok(g)
    }

    pub fn background(mut self) -> Self {
        self.background = true;
        self
    }

    pub async fn for_mail(acct: &crate::config::Account, paths: &crate::Paths) -> Result<Self> {
        let mut client = Self::for_account(acct, crate::oauth::graph_mail_token(acct, paths).await?)?;
        client.mail_account = Some((Box::new(acct.clone()), paths.clone()));
        Ok(client)
    }

    /// Retry refused requests. An ambiguous failure must never replay a mutation.
    pub async fn call(&self, op: Operation, url: &str, body: Option<&Value>, if_match: Option<&str>) -> Result<(reqwest::StatusCode, Value)> {
        if matches!(op, Operation::ReadPost) && url.ends_with("/$batch") {
            let batch = body.context("Empty Graph batch")?;
            let count = batch["requests"].as_array().map_or(0, Vec::len);
            anyhow::ensure!((1..=20).contains(&count), "Invalid Graph batch size");
            let body = Some(("application/json", serde_json::to_vec(batch)?));
            let response = self.request_with_prefer(op, url, body, if_match, Transfer::Batch(count)).await?;
            // Publish a sub-request's cooldown before other work can take its slots.
            let _permit = response.extensions().get::<std::sync::Arc<budget::Permit>>().cloned();
            let reply = Self::decode(response, op, url).await?;
            if let Some(delay) = batch_delay(&reply.1) {
                self.budget.defer(delay);
                log::warn!(account = self.budget.account.as_str(); "Graph batch throttled: operations={count} cooldown_s={}", delay.as_secs());
            }
            return Ok(reply);
        }
        let body = match body {
            Some(b) => Some(("application/json", serde_json::to_vec(b)?)),
            None => None,
        };
        self.call_raw(op, url, body, if_match).await
    }

    /// Accept an explicit content type for non-JSON requests.
    pub async fn call_raw(&self, op: Operation, url: &str, body: Option<(&str, Vec<u8>)>, if_match: Option<&str>) -> Result<(reqwest::StatusCode, Value)> {
        let resp = self.request(op, url, body, if_match).await?;
        Self::decode(resp, op, url).await
    }

    async fn decode(resp: reqwest::Response, op: Operation, url: &str) -> Result<(reqwest::StatusCode, Value)> {
        let method = op.method();
        let status = resp.status();
        let bytes = transfer::read_body(resp, READ_IDLE, MAX_RESPONSE).await
            .with_context(|| format!("{method} {url}"))?
            .with_context(|| format!("{method} {url}: the response is larger than {} MiB", MAX_RESPONSE >> 20))?;
        let text = String::from_utf8_lossy(&bytes);
        Ok((status, reply_body(&text).with_context(|| format!("{method} {url}"))?))
    }

    pub async fn download_response(&self, url: &str) -> Result<reqwest::Response> {
        self.request_with_prefer(Operation::Get, url, None, None, Transfer::Download).await
    }

    pub async fn download(&self, url: &str, file: &mut tokio::fs::File) -> Result<()> {
        let mut response = self.download_response(url).await?;
        while let Some(chunk) = transfer::chunk(&mut response, READ_IDLE).await? {
            tokio::io::AsyncWriteExt::write_all(file, &chunk).await?;
        }
        Ok(())
    }

    pub(crate) async fn request(&self, op: Operation, url: &str, body: Option<(&str, Vec<u8>)>, if_match: Option<&str>) -> Result<reqwest::Response> {
        let kind = if matches!(body, Some(("text/plain", _))) { Transfer::Upload } else { Transfer::Api };
        self.request_with_prefer(op, url, body, if_match, kind).await
    }

    pub async fn mail_delta_page(&self, url: &str) -> Result<Value> {
        let response = self.request_with_prefer(Operation::Get, url, None, None, Transfer::Delta).await?;
        let bytes = transfer::read_body(response, READ_IDLE, MAX_RESPONSE).await.with_context(|| format!("GET {url}"))?
            .with_context(|| format!("GET {url}: the response is larger than {} MiB", MAX_RESPONSE >> 20))?;
        serde_json::from_slice(&bytes).with_context(|| format!("GET {url}"))
    }

    async fn request_with_prefer(&self, op: Operation, url: &str, body: Option<(&str, Vec<u8>)>, if_match: Option<&str>, kind: Transfer) -> Result<reqwest::Response> {
        anyhow::ensure!(on_graph(url, &self.origin), "{url} isn't a Microsoft Graph address; the sign-in isn't sent there");
        let method = op.method();
        let body = body.map(|(mime, data)| (mime, bytes::Bytes::from(data)));
        let mut renewed = false;
        let cost = if let Transfer::Batch(count) = kind { count } else { 1 };
        let scan = matches!(kind, Transfer::Delta | Transfer::Batch(_)) || self.background && matches!(op, Operation::Get | Operation::ReadPost);
        let account = self.budget.account.as_str();
        let resource = resource(url);
        for attempt in 0..6 {
            let permit = self.budget.acquire(cost, scan).await;
            crate::sync_stats::record(account, "Graph", cost as u64, 0, 0, false);
            log::debug!(account; "Graph {method} resource={resource} attempt={}", attempt + 1);
            let token = self.token.read().unwrap().clone();
            let mut req = self.http.request(method.clone(), url).bearer_auth(&token);
            if self.mail_account.is_some() { req = req.header("Prefer", "IdType=\"ImmutableId\""); }
            if kind == Transfer::Delta { req = req.header("Prefer", "odata.maxpagesize=100"); }
            if url.contains("/calendarView/delta?") { req = req.header("Prefer", "odata.maxpagesize=500"); }
            if let Some((mime, bytes)) = &body {
                req = req.header("Content-Type", *mime);
                if kind != Transfer::Upload { req = req.body(bytes.clone()); }
            }
            if let Some(e) = if_match { req = req.header("If-Match", e); }
            let result = match kind {
                Transfer::Upload => transfer::send_upload(req, body.as_ref().unwrap().1.clone(),
                    transfer::UPLOAD_STALL, transfer::RESPONSE_WAIT).await,
                Transfer::Download => tokio::time::timeout(API_TOTAL, req.send()).await
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "Graph response timed out"))?.map_err(Into::into),
                _ => req.timeout(API_TOTAL).send().await.map_err(Into::into),
            };
            let resp = match result {
                Err(e) if attempt < 5 && e.downcast_ref::<reqwest::Error>()
                    .is_some_and(|e| e.is_connect() || kind != Transfer::Download && op.replayable() && (e.is_timeout() || e.is_request())) => {
                    drop(permit);
                    let delay = crate::retry::connect_delay(attempt);
                    log::warn!(account; "Graph {method} resource={resource} retry; reason=transport failure delay_ms={}", delay.as_millis());
                    tokio::time::sleep(delay).await;
                    continue;
                }
                result => result.with_context(|| format!("{method} {url}"))?,
            };
            let status = resp.status();
            // A baseline of a large mailbox can outlive its access token.
            if status == reqwest::StatusCode::UNAUTHORIZED && let Some((acct, paths)) = &self.mail_account {
                drop(resp);
                drop(permit);
                if !renewed && attempt < 5 {
                    let fresh = crate::oauth::graph_mail_token_except(acct, paths, &token).await
                        .context(RenewalFailed)?;
                    if fresh != token {
                        *self.token.write().unwrap() = fresh;
                        renewed = true;
                        continue;
                    }
                }
                return Err(anyhow::Error::msg(status).context(format!(
                    "Microsoft rejected the sign-in for {}. Sign in again in Account Settings → Servers.", acct.label())));
            }
            if matches!(status.as_u16(), 429 | 503) {
                let header = resp.headers().get("retry-after").and_then(|h| h.to_str().ok());
                let wait = crate::retry::server_delay(header, attempt);
                self.budget.defer(wait);
                let retry = attempt < 5 && (status.as_u16() == 429 || op.replayable());
                log::warn!(account; "Graph {method} resource={resource} status={} attempt={}/6 operations={cost} cooldown_s={} retry_after={} retry={retry}",
                    status.as_u16(), attempt + 1, wait.as_secs(), header.is_some());
                if retry { continue; }
            }
            if !status.is_success() {
                let text = tokio::time::timeout(READ_IDLE, resp.text()).await.ok().and_then(Result::ok).unwrap_or_default();
                let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                // Error descriptions and proxy pages can echo private request data.
                let code = v["error"]["code"].as_str().filter(|s| s.len() <= 80
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')));
                return Err(http_error(&method, url, status, code.unwrap_or_default()));
            }
            let mut resp = resp;
            resp.extensions_mut().insert(permit);
            return Ok(resp);
        }
        bail!("{url}: the server kept asking to wait")
    }

    /// A malformed page invalidates the entire listing.
    pub async fn pages(&self, first: String) -> Result<Vec<Value>> {
        let mut out = vec![];
        self.visit_pages(first, |items| {
            out.extend(items);
            Ok(false)
        }).await?;
        Ok(out)
    }

    /// Return early on a match, retaining only one page during a lookup.
    pub async fn visit_pages(&self, first: String, mut matched: impl FnMut(Vec<Value>) -> Result<bool>) -> Result<bool> {
        let mut visited = std::collections::HashSet::new();
        let mut next = Some(first);
        while let Some(url) = next {
            anyhow::ensure!(visited.insert(url.clone()), "Graph listing repeated a page");
            let (_, v) = self.call(Operation::Get, &url, None, None).await?;
            let (items, more) = page(v).with_context(|| format!("GET {url}"))?;
            if matched(items)? { return Ok(true); }
            next = more;
        }
        Ok(false)
    }
}

#[derive(Debug, PartialEq)]
pub enum Conflict { Changed, Unverifiable }

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Changed => "The item changed on the server. Sync and try again.",
            Self::Unverifiable => "Cannot verify the Exchange version. Sync again or explicitly overwrite the server version (--overwrite).",
        })
    }
}
impl std::error::Error for Conflict {}

#[cfg(any(test, feature = "test-support"))]
pub mod testing;

#[cfg(test)]
mod tests {
    use super::*;
    use super::testing::after_accept;

    async fn second_unauthorized(acct: &crate::config::Account, paths: &crate::Paths) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}/v1.0", listener.local_addr()?);
        let graph = Graph {
            http: client(&origin)?,
            origin: origin.clone(),
            token: String::from("access").into(),
            budget: Default::default(), background: false, mail_account: Some((Box::new(acct.clone()), paths.clone())),
        };
        let server = tokio::spawn(async move {
            for token in ["access", "fresh"] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await?);
                }
                assert!(String::from_utf8(request).unwrap().contains(&format!("Bearer {token}")));
                socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            }
            Ok::<_, std::io::Error>(())
        });
        let err = graph.download_response(&format!("{origin}/me")).await.unwrap_err();
        assert!(err.to_string().contains("Sign in again"), "{err:#}");
        assert!(crate::retry::needs_sign_in(&err));
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn api_deadline_includes_reading_the_response() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}/v1.0", listener.local_addr()?);
        let graph = Graph {
            http: client(&origin)?,
            origin: origin.clone(),
            token: String::from("test").into(),
            budget: Default::default(), background: false, mail_account: None,
        };
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await?);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{").await?;
            Ok::<_, std::io::Error>(socket)
        });
        let mut response = graph.request(Operation::Get, &format!("{origin}/me"), None, None).await?;
        let mut socket = server.await??;
        assert_eq!(response.chunk().await?.as_deref(), Some(&b"{"[..]));
        for _ in 0..2 {
            // Paused time can jump to the request deadline while the kernel
            // is still delivering the next byte. Resume before real TCP I/O.
            tokio::time::pause();
            tokio::time::advance(API_TOTAL / 3).await;
            tokio::time::resume();
            socket.write_all(b" ").await?;
            assert_eq!(response.chunk().await?.as_deref(), Some(&b" "[..]));
        }
        // Past the total deadline, but less than one timeout since the last
        // byte. Bound the wait so an idle-only timeout cannot pass this test.
        tokio::time::pause();
        tokio::time::advance(API_TOTAL / 2).await;
        let result = tokio::time::timeout(Duration::from_secs(1), response.chunk()).await
            .context("Graph API deadline did not cover the full response body")?;
        assert!(result.unwrap_err().is_timeout());
        Ok(())
    }

    #[tokio::test]
    async fn graph_mime_upload_uses_progress_deadlines() -> Result<()> {
        transfer::testing::check_upload(async |url, bytes| {
            let origin = url.split_once("/me/").unwrap().0.to_owned();
            let graph = Graph { http: client(&origin)?, origin, token: "test".to_owned().into(), budget: Default::default(), background: false, mail_account: None };
            graph.call_raw(Operation::Post, &url, Some(("text/plain", bytes)), None).await?;
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn retry_only_safe_operations_after_acceptance() {
        use Operation::*;
        for status in [503, 0] {
            for op in [Get, ReadPost, Delete] { after_accept(op, status).await.unwrap(); }
            for op in [Post, Patch] {
                let err = after_accept(op, status).await.unwrap_err();
                assert!(!crate::delivery::not_sent(&err));
            }
        }
        after_accept(Post, 429).await.unwrap();
    }

    #[test]
    fn ids_stay_in_their_path_segment() {
        let id = "AAMkAGI2_TG-93+x/AAA=";
        assert_eq!(endpoint(&["events", id, "accept"]).unwrap().as_str(), format!("{}/me/events/AAMkAGI2_TG-93+x%2FAAA=/accept", base()));
        for bad in ["", ".", "..", ".\t.", "a\nb"] {
            assert!(endpoint(&["events", bad, "accept"]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn saved_addresses_keep_the_raw_id() {
        let id = "AAMkAGI2TG93AAA_-x+y.z~0==";
        assert_eq!(object_url("events", id).unwrap(), format!("{}/me/events/{id}", base()));
        for bad in ["", ".", "..", "a/b", "../messages/x", "a?b", "a#b", "a\\b", "%2e%2e", "a\tb"] {
            assert!(object_url("events", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn fixture_resolution() {
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let pair = |url: &str, token: &str| resolve(Some(url.into()), Some(token.into()), Some(dir));
        let local = "http://127.0.0.1:1234/v1.0";
        assert!(matches!(resolve(None, None, None), Ok(None)));
        assert!(pair(local, "fixture").is_err());
        std::fs::write(dir.join(".thurn-fixture-profile"), []).unwrap();
        assert!(resolve(Some(local.into()), None, Some(dir)).is_err());
        assert!(resolve(None, Some("fixture".into()), Some(dir)).is_err());
        assert!(pair(local, " ").is_err());
        for url in ["https://evil.example/", "http://graph.microsoft.com.evil/", "http://user:pw@127.0.0.1/",
                    "file://localhost/a", "http://localhost:8080/?query", "http://localhost@evil.example"] {
            assert!(pair(url, "fixture").is_err());
        }
        for url in [local, "https://localhost:8000", "http://[::1]", "http://127.2.3.4"] {
            let fixture = pair(url, "fixture").unwrap().unwrap();
            assert_eq!((fixture.base.as_str(), fixture.token.as_str()), (url, "fixture"));
        }
    }

    #[test]
    fn deletion_requires_an_actual_not_found_status() {
        use reqwest::{Method, StatusCode};
        let failed = http_error(&Method::DELETE, "https://example.org/404", StatusCode::BAD_GATEWAY, "404 in the detail");
        assert!(!is_not_found(&failed));
        let gone = http_error(&Method::DELETE, "https://example.org/event", StatusCode::NOT_FOUND, "");
        assert!(is_not_found(&gone));
    }

    /// A cross-origin 307 must fail before the request body reaches the second host.
    #[tokio::test]
    async fn redirects_are_not_followed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_url = format!("http://{}/v1.0/me/sendMail", other.local_addr().unwrap());
        let graph = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1.0/me/sendMail", graph.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut c, _) = graph.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = c.read(&mut buf).await.unwrap();
            let reply = format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {other_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            c.write_all(reply.as_bytes()).await.unwrap();
        });
        let resp = client(&url).unwrap().post(&url).bearer_auth("secret").body("Bcc: hidden@example.org\r\n\r\nprivate").send().await.unwrap();
        let status = resp.status();
        assert_eq!(status.as_u16(), 307);
        server.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(300), other.accept()).await.is_err(), "the redirect was followed");
        let e = http_error(&reqwest::Method::POST, &url, status, "");
        assert!(format!("{e:#}").contains("redirect"), "{e:#}");
        assert!(!is_not_found(&e));
    }

    #[test]
    fn credentials_only_go_to_the_graph_origin() {
        let b = "https://graph.microsoft.com/v1.0";
        assert!(on_graph("https://graph.microsoft.com/v1.0/me/contacts?$skiptoken=x", b));
        assert!(on_graph("https://GRAPH.microsoft.com:443/v1.0/me/events", b));
        for foreign in [
            "https://evil.example/v1.0/me/contacts",
            "http://graph.microsoft.com/v1.0/me/contacts",
            "https://graph.microsoft.com:8443/v1.0/me/contacts",
            "https://graph.microsoft.com.evil.example/v1.0",
            "https://graph.microsoft.com@evil.example/v1.0",
            "/v1.0/me/contacts",
            "not a url",
        ] {
            assert!(!on_graph(foreign, b), "{foreign}");
        }
        assert!(on_graph("http://127.0.0.1:8099/v1.0/me", "http://127.0.0.1:8099/v1.0"));
        assert!(!on_graph("http://graph.example.org/me", "http://graph.example.org"));
        assert!(!on_graph("http://127.0.0.1:8100/v1.0/me", "http://127.0.0.1:8099/v1.0"));
    }

    #[test]
    fn listing_pages_must_be_complete_and_valid() {
        let next = format!("{}/me/contacts?$skip=2", base());
        let (items, more) = page(json!({"value": [{"id": "a"}, {"id": "b"}], "@odata.nextLink": next})).unwrap();
        assert_eq!((items.len(), more.as_deref()), (2, Some(next.as_str())));
        let (items, more) = page(json!({"value": []})).unwrap();
        assert!(items.is_empty() && more.is_none());
        // Missing entries differ from an explicitly empty final page.
        assert!(page(Value::Null).is_err());
        assert!(page(json!({})).is_err());
        assert!(page(json!({"value": {}})).is_err());
        assert!(page(json!({"value": [{"id": "a"}, {"displayName": "no id"}]})).is_err());
        assert!(page(json!({"value": [{"id": ""}]})).is_err());
        assert!(page(json!({"value": [], "@odata.nextLink": 5})).is_err());
        assert!(page(json!({"value": [], "@odata.nextLink": "https://evil.example/v1.0/me/contacts"})).is_err());
        assert_eq!(reply_body("").unwrap(), Value::Null);
        assert_eq!(reply_body(" \r\n").unwrap(), Value::Null);
        assert!(reply_body("{\"value\": [").is_err());
        assert!(reply_body("<html>proxy error</html>").is_err());
    }

    // Both tests need a fresh process: the endpoint and the vault are process globals.
    fn in_child(test: &str, key: &str, value: &str, set: impl FnOnce(&mut std::process::Command)) -> Result<()> {
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.args(["--exact", test]).env(key, value).env("NO_PROXY", "*").env("no_proxy", "*");
        set(&mut cmd);
        let run = cmd.output()?;
        assert!(run.status.success() && String::from_utf8_lossy(&run.stdout).contains("1 passed"), "{run:?}");
        Ok(())
    }

    const MICROSOFT: &str = r#"
        [[account]]
        name = "test"
        [[account.identity]]
        address = "me@example.test"
        [account.graph]
        receive = true
        [account.auth]
        method = "oauth2"
        provider = "microsoft"
        client_id = "test-client"
    "#;

    #[test]
    fn overrides_precede_credential_io() -> Result<()> {
        const CASE: &str = "THURN_TEST_GRAPH_CLIENT_CASE";
        let Ok(case) = std::env::var(CASE) else {
            let home = thurn_base::platform::permissions::temp_dir(&std::env::temp_dir(), "thurn-graph-")?;
            std::fs::write(home.path().join(".thurn-fixture-profile"), [])?;
            for case in ["url", "token", "both"] {
                in_child("graph::tests::overrides_precede_credential_io", CASE, case, |cmd| {
                    cmd.env("THURN_HOME", home.path()).env_remove("THURN_GRAPH_URL").env_remove("THURN_GRAPH_TOKEN");
                    if case != "token" { cmd.env("THURN_GRAPH_URL", "http://localhost:8888/v1.0"); }
                    if case != "url" { cmd.env("THURN_GRAPH_TOKEN", "test-only"); }
                })?;
            }
            return Ok(());
        };
        let cfg: crate::config::Config = toml::from_str(MICROSOFT)?;
        let paths = crate::Paths::discover()?;
        let valid = case == "both";
        assert_eq!(Graph::new("unused".into()).is_ok(), valid);
        // Without a Tokio runtime the blocking token loader would panic.
        use std::task::{Context, Poll, Waker};
        match std::pin::pin!(Graph::for_mail(&cfg.accounts[0], &paths)).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(graph) => assert_eq!(graph.is_ok(), valid),
            Poll::Pending => panic!("unexpected credential I/O"),
        }
        assert!(!thurn_auth::secrets::credentials_read());
        Ok(())
    }

    #[test]
    fn second_unauthorized_asks_for_sign_in() -> Result<()> {
        use crate::oauth::store_key::{self, Key};
        const CHILD: &str = "THURN_TEST_GRAPH_UNAUTHORIZED";
        if std::env::var_os(CHILD).is_none() {
            return in_child("graph::tests::second_unauthorized_asks_for_sign_in", CHILD, "1", |_| {});
        }
        let home = tempfile::tempdir()?;
        let paths = crate::Paths { config_file: home.path().join("config.toml"), data_dir: home.path().join("data") };
        std::fs::create_dir_all(&paths.data_dir)?;
        std::fs::write(&paths.config_file, MICROSOFT)?;
        let cfg = crate::config::Config::load(&paths.config_file)?;
        let acct = &cfg.accounts[0];
        thurn_auth::secrets::open_vault(&paths, "fixture password".to_owned().into(), true)?;
        let main = Key::primary(&acct.name);
        let token = |access: &str, expires: i64| serde_json::from_value(
            json!({"access_token": access, "refresh_token": "r", "expires_at": expires}));
        let held = store_key::lock(&paths)?;
        held.save(&main, token("access", 0)?)?;
        // Another worker already renewed the rejected token.
        held.save(&main.graph("m")?, token("fresh", i64::MAX)?)?;
        drop(held);
        tokio::runtime::Runtime::new()?.block_on(second_unauthorized(acct, &paths))
    }
}
