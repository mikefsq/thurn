//! Sync mail with JMAP (RFC 8620 and RFC 8621). One connection covers all folders. State
//! tokens identify changes and EventSource delivers notifications. A message in multiple
//! mailboxes has one index row and one hard link per mailbox, with folder-local
//! numbering.

pub(crate) mod collections;
mod metadata;
mod transport;

pub use transport::Client;

use crate::config::{Account, Auth, Window};
use crate::store::{self, Header, Store};
use crate::sync::body_batch::{Body, BodyBatch};
use crate::store::{CapturedTarget, EditDelta, IdentityKind};
use crate::sync::{Cmd, Ctx, Event, Kick, OfflineProgress, Remote, backoff, push, push_local};
use crate::{Paths, oauth};
use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use jmap_client::client::Credentials;
use jmap_client::core::{changes::ChangesRequest, get::GetRequest, query::QueryRequest, set::SetRequest};
use jmap_client::{email::import::EmailImportRequest, email_submission::EmailSubmission, identity::Identity, mailbox::Mailbox};
use jmap_client::core::query::{Filter, QueryResponse};
use jmap_client::core::response::{EmailGetResponse, EmailSetResponse, IdentityGetResponse, MailboxGetResponse, MailboxSetResponse};
use jmap_client::email::{Email, EmailAddress, Header as MailHeader, HeaderValue, Property};
use jmap_client::event_source::PushNotification;
use jmap_client::mailbox::Role;
use jmap_client::{Get, Method, Set};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::{Instant, sleep, sleep_until};

const GET_CHUNK: usize = 400;
const QUERY_PAGE: usize = 1000;
const BODY_BATCH: usize = 200;
/// Upper bound for concurrent blob downloads (JMAP has one request per
/// message); the server's advertised maxConcurrentRequests wins if lower.
const PARALLEL_DOWNLOADS: usize = 16;
const STATE_KEY: &str = "jmap.email";
const VERIFIED_KEY: &str = "jmap.membership_verified";

static PRIORITY_HEADERS: LazyLock<[MailHeader; 3]> = LazyLock::new(||
    ["X-Priority", "Importance", "Priority"].map(|name| MailHeader::as_text(name, false)));
static HEADER_PROPS: LazyLock<Vec<Property>> = LazyLock::new(|| [
    Property::Id,
    Property::MailboxIds,
    Property::Keywords,
    Property::ReceivedAt,
    Property::SentAt,
    Property::Size,
    Property::From,
    Property::To,
    Property::Cc,
    Property::Subject,
    Property::MessageId,
    Property::InReplyTo,
    Property::References,
    Property::Attachments,
].into_iter().chain(PRIORITY_HEADERS.iter().cloned().map(Property::Header)).collect());

pub async fn connect(acct: &Account, paths: &Paths) -> Result<Client> {
    acct.require_mail()?;
    let client = session(acct, paths).await?;
    anyhow::ensure!(!client.account.is_empty(), "JMAP session has no primary mail account");
    require_capability(&client, "urn:ietf:params:jmap:mail")?;
    Ok(client)
}

fn unauthorized(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<jmap_client::Error>() {
        Some(jmap_client::Error::Server(status)) => status.split_whitespace().next() == Some("401"),
        Some(jmap_client::Error::Problem(problem)) => problem.status() == Some(401),
        Some(jmap_client::Error::Transport(e)) => e.status() == Some(reqwest::StatusCode::UNAUTHORIZED),
        _ => error.downcast_ref::<reqwest::Error>().and_then(|e| e.status()) == Some(reqwest::StatusCode::UNAUTHORIZED),
    }
}

fn bearer(client: &Client) -> Option<&str> {
    client.headers.get(reqwest::header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

fn sign_in_error(error: anyhow::Error) -> anyhow::Error {
    if unauthorized(&error) {
        error.context("JMAP rejected the credentials. Check the account sign-in in Settings.")
    } else { error }
}

pub(crate) fn server_url(base: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(base).context("Invalid JMAP server URL")?;
    thurn_dav::require_https(&url)?;
    anyhow::ensure!(url.path().trim_end_matches('/').is_empty() && url.query().is_none() && url.fragment().is_none(),
        "Enter the JMAP server base URL, e.g. https://api.fastmail.com");
    Ok(url)
}

fn check_endpoint(base: &reqwest::Url, endpoint: &str) -> Result<()> {
    // An authenticated session may advertise regional HTTPS endpoints.
    // Plain HTTP must stay on the original loopback server.
    let url = reqwest::Url::parse(endpoint)?;
    thurn_dav::require_https(&url)?;
    anyhow::ensure!(url.scheme() == "https" || url.origin() == base.origin(), "Insecure JMAP endpoint");
    Ok(())
}

pub(crate) async fn session(acct: &Account, paths: &Paths) -> Result<Client> {
    acct.check_oauth_mail()?;
    server_url(acct.jmap_base().context("No JMAP server configured")?)?;
    let creds = match &acct.auth {
        Auth::Password { .. } => Credentials::basic(acct.user(), &crate::imap::password(acct).await?),
        Auth::Token { .. } => Credentials::bearer(crate::imap::password(acct).await?),
        Auth::Oauth2 { .. } => {
            let token = oauth::access_token(acct, paths).await?;
            match session_with_credentials(acct, Credentials::bearer(token.clone())).await {
                Err(e) if unauthorized(&e) => {
                    let fresh = oauth::access_token_except(acct, paths, Some(&token)).await?;
                    return session_with_credentials(acct, Credentials::bearer(fresh)).await.map_err(sign_in_error);
                }
                result => return result,
            }
        }
    };
    session_with_credentials(acct, creds).await
}

pub(crate) async fn session_with_credentials(acct: &Account, creds: Credentials) -> Result<Client> {
    crate::ensure_crypto();
    let base = server_url(acct.jmap_base().context("No JMAP server configured")?)?;
    Client::discover(base, creds).await
}

pub(crate) fn require_capability(client: &Client, capability: &str) -> Result<()> {
    let session = client.session();
    let supported = session.account(&client.account)
        .is_some_and(|account| account.capability(capability).is_some());
    anyhow::ensure!(supported, "JMAP account does not advertise {capability}");
    Ok(())
}

async fn import(client: &Client, raw: Vec<u8>, mailbox: &str, keywords: &[&str], received_at: Option<i64>) -> Result<String> {
    let blob = client.upload(raw).await?.take_blob_id();
    let mut r = client.request(Method::ImportEmail, EmailImportRequest::new);
    let i = r.args.email(blob).mailbox_ids([mailbox]).keywords(keywords.iter().copied());
    if let Some(t) = received_at {
        i.received_at(t);
    }
    let id = i.create_id();
    let e = r.send_single::<jmap_client::email::import::EmailImportResponse>().await?.created(&id)?;
    Ok(e.id().context("server returned no email id")?.to_string())
}

async fn email_one(client: &Client, id: &str, props: &[Property]) -> Result<Option<Email<Get>>> {
    Ok(get_emails(client, &[id.to_string()], props).await?.pop())
}

/// JMAP set members can only be true. Removing one requires a JSON null patch.
fn membership_patch<'a>(property: &str, add: impl IntoIterator<Item = &'a str>, remove: impl IntoIterator<Item = &'a str>) -> Value {
    let mut patch = serde_json::Map::new();
    for (key, value) in add.into_iter().map(|k| (k, Value::Bool(true))).chain(remove.into_iter().map(|k| (k, Value::Null))) {
        let escaped = key.replace('~', "~0").replace('/', "~1");
        patch.insert(format!("{property}/{escaped}"), value);
    }
    Value::Object(patch)
}

async fn email_destroy(client: &Client, id: &str) -> Result<()> {
    let mut r = client.request(Method::SetEmail, SetRequest::<Email<Set>>::new);
    r.args.destroy([id]);
    Ok(r.send_single::<EmailSetResponse>().await?.destroyed(id)?)
}

fn flags_of(keywords: &[&str]) -> u8 {
    keywords.iter().fold(0, |acc, k| {
        acc | match k.to_ascii_lowercase().as_str() {
            "$seen" => store::SEEN,
            "$forwarded" => store::FORWARDED,
            "$answered" => store::ANSWERED,
            "$flagged" => store::FLAGGED,
            "$draft" => store::DRAFT,
            _ => 0,
        }
    })
}

/// The keywords that are tags (not flags thurn keeps as bits), sorted.
fn tags_of(keywords: &[&str]) -> String {
    let mut v: Vec<&str> = keywords
        .iter()
        .copied()
        .filter(|k| !["$seen", "$answered", "$flagged", "$draft", "$forwarded"].contains(&k.to_ascii_lowercase().as_str()))
        .collect();
    v.sort_unstable();
    v.dedup();
    v.join(" ")
}

fn keywords_of(flags: u8) -> Vec<&'static str> {
    [(store::SEEN, "$seen"), (store::ANSWERED, "$answered"), (store::FLAGGED, "$flagged"), (store::DRAFT, "$draft"), (store::FORWARDED, "$forwarded")]
        .iter()
        .filter(|(f, _)| flags & f != 0)
        .map(|(_, k)| *k)
        .collect()
}

#[test]
fn jmap_dates_keep_distinct_sent_and_received_seconds() {
    let email: Email<Get> = serde_json::from_str(r#"{
        "header:Importance:asText": "high",
        "sentAt": "2026-11-01T01:30:00-04:00",
        "receivedAt": "2026-11-01T06:30:00Z"
    }"#).unwrap();
    let header = header_of(&email, 1);
    let sent = "2026-11-01T05:30:00Z".parse::<jiff::Timestamp>().unwrap();
    assert_eq!(header.priority, crate::compose::Priority::High);
    assert_eq!(header.date, sent.as_second());
    assert_eq!(header.received, sent.as_second() + 3600);
}

fn header_of(e: &Email<Get>, uid: u32) -> Header {
    let fmt = |a: &EmailAddress| match a.name() {
        Some(n) if !n.is_empty() => format!("{n} <{}>", a.email()),
        _ => a.email().to_string(),
    };
    let sender = e
        .from()
        .and_then(|f| f.first())
        .map(|a| a.name().filter(|n| !n.is_empty()).unwrap_or(a.email()).to_string())
        .unwrap_or_default();
    let recipients = e.to().into_iter().flatten().chain(e.cc().into_iter().flatten()).map(fmt).collect::<Vec<_>>().join(", ");
    // The JMAP accessors already return Unix seconds.
    let received = e.received_at();
    let [x, importance, priority] = PRIORITY_HEADERS.each_ref().map(|header| match e.header(header) {
        Some(HeaderValue::AsText(s)) => Some(s.as_str()),
        _ => None,
    });
    Header {
        priority: crate::compose::Priority::from_fields(x, importance, priority),
        uid,
        date: crate::store::list_date(e.sent_at(), received),
        received: received.unwrap_or(0),
        sender_addr: e.from().and_then(|f| f.first()).map(|a| a.email().to_string()).unwrap_or_default(),
        attachments: e
            .attachments()
            .into_iter()
            .flatten()
            .map(|p| crate::store::AttInfo {
                name: crate::attachments::safe_name(p.name().unwrap_or("")),
                content_type: p.content_type().unwrap_or("application/octet-stream").to_ascii_lowercase(),
                size: p.size() as u64,
            })
            .collect(),
        sender,
        recipients,
        subject: e.subject().unwrap_or("").to_string(),
        message_id: e.message_id().and_then(|m| m.first()).cloned(),
        in_reply_to: e.in_reply_to().and_then(|ids| match ids { [id] => Some(id.clone()), _ => None }),
        refs: {
            let mut v: Vec<String> = e.references().map(|r| r.to_vec()).unwrap_or_default();
            if let Some(irt) = e.in_reply_to().and_then(|r| r.last())
                && !v.contains(irt)
            {
                v.push(irt.clone());
            }
            v.join(" ")
        },
        size: e.size() as u32,
        flags: flags_of(&e.keywords()),
        keywords: tags_of(&e.keywords()),
    }
}

async fn get_emails(client: &Client, ids: &[String], props: &[Property]) -> Result<Vec<Email<Get>>> {
    let mut out = Vec::with_capacity(ids.len());
    let mut pages = EmailPages::new(ids);
    while let Some((_, mut page)) = pages.next(client, props).await? {
        out.extend(page.take_list());
    }
    Ok(out)
}

// Present each result with its exact input IDs, irrespective of batch size.
// A page is applied to the index before requesting the next batch.
struct EmailPages<'a> {
    remaining: &'a [String],
    buffered: std::vec::IntoIter<(&'a [String], EmailGetResponse)>,
}

impl<'a> EmailPages<'a> {
    fn new(ids: &'a [String]) -> Self {
        Self { remaining: ids, buffered: Default::default() }
    }

    async fn next(&mut self, client: &impl EmailReader, props: &[Property]) -> Result<Option<(&'a [String], EmailGetResponse)>> {
        if self.buffered.len() == 0 && !self.remaining.is_empty() {
            self.buffered = client.pages(self.remaining, props).await?.into_iter();
        }
        let page = self.buffered.next();
        if let Some((chunk, _)) = &page {
            self.remaining = &self.remaining[chunk.len()..];
        }
        Ok(page)
    }
}

type EmailChanges = jmap_client::core::changes::ChangesResponse<Email<Get>>;

trait EmailReader {
    async fn pages<'a>(&self, ids: &'a [String], props: &[Property]) -> Result<Vec<(&'a [String], EmailGetResponse)>> {
        let chunk = &ids[..ids.len().min(GET_CHUNK)];
        Ok(vec![(chunk, self.get_page(chunk, props).await?)])
    }
    async fn changes(&self, state: &str) -> jmap_client::Result<EmailChanges>;
    async fn get_page(&self, ids: &[String], props: &[Property]) -> Result<EmailGetResponse>;
    async fn mailbox_ids(&self, mailbox: &str, since: Option<i64>) -> Result<Vec<String>>;
}

impl EmailReader for Client {
    // At most two pages in memory, even for a very large mailbox. Recheck
    // limits at each boundary in case the server changed its Session.
    async fn pages<'a>(&self, ids: &'a [String], props: &[Property]) -> Result<Vec<(&'a [String], EmailGetResponse)>> {
        let session = metadata::read("Session", || self.current()).await?;
        let core = session.core_capabilities().context("Missing JMAP core capabilities")?;
        let size = core.max_objects_in_get().clamp(1, GET_CHUNK);
        let (first, rest) = ids.split_at(size.min(ids.len()));
        if rest.is_empty() || core.max_calls_in_request() < 2 {
            return Ok(vec![(first, self.get_page(first, props).await?)]);
        }
        let second = &rest[..size.min(rest.len())];
        let args = |slice: &[String]| {
            let mut r = self.request(Method::GetEmail, GetRequest::<Email<Set>>::new);
            r.args.ids(slice.iter().cloned()).properties(props.iter().cloned());
            ("Email/get", r.args)
        };
        let (a, b) = metadata::read("Email/get", || {
            self.get_pair(transport::MAIL, &self.account, args(first), args(second))
        }).await?;
        Ok(vec![(first, a), (second, b)])
    }

    async fn changes(&self, state: &str) -> jmap_client::Result<EmailChanges> {
        let mut r = self.request(Method::ChangesEmail, |p| ChangesRequest::new(p, state.to_owned()));
        r.args.max_changes(GET_CHUNK);
        r.send_single().await
    }

    async fn get_page(&self, ids: &[String], props: &[Property]) -> Result<EmailGetResponse> {
        metadata::read("Email/get", || {
            let mut r = self.request(Method::GetEmail, GetRequest::<Email<Set>>::new);
            r.args.ids(ids.iter().cloned()).properties(props.iter().cloned());
            r.send_single::<EmailGetResponse>()
        }).await
    }

    /// All message ids in a mailbox (inside the window), newest first.
    async fn mailbox_ids(&self, mailbox: &str, since: Option<i64>) -> Result<Vec<String>> {
        consistent_listing(|position| metadata::read("Email/query", move || {
            let mut r = self.request(Method::QueryEmail, QueryRequest::<Email<Set>>::new);
            let q = &mut r.args;
            match since {
                Some(t) => q.filter(Filter::and([
                    jmap_client::email::query::Filter::in_mailbox(mailbox),
                    jmap_client::email::query::Filter::after(t),
                ])),
                None => q.filter(jmap_client::email::query::Filter::in_mailbox(mailbox)),
            };
            q.sort([jmap_client::email::query::Comparator::received_at().descending()])
                .position(position as i32)
                .limit(QUERY_PAGE);
            r.send_single::<QueryResponse>()
        })).await
    }

}

/// Full listings attempted before giving up on a mailbox that keeps changing.
const LISTING_ATTEMPTS: usize = 3;

/// Restart pagination when queryState changes. If retries run out, leave memberships intact until
/// a consistent listing is available.
async fn consistent_listing<F: Future<Output = Result<QueryResponse>>>(mut page: impl FnMut(usize) -> F) -> Result<Vec<String>> {
    'attempt: for _ in 0..LISTING_ATTEMPTS {
        let mut ids = Vec::new();
        let mut query_state: Option<String> = None;
        loop {
            let resp = page(ids.len()).await?;
            if *query_state.get_or_insert_with(|| resp.query_state().to_owned()) != resp.query_state() {
                continue 'attempt;
            }
            let got = resp.ids();
            ids.extend(got.iter().cloned());
            if got.is_empty() || resp.limit().is_some_and(|limit| got.len() < limit) { return Ok(ids); }
        }
    }
    anyhow::bail!("Mailbox listing kept changing during pagination ({LISTING_ATTEMPTS} attempts); will retry next sync")
}

/// Every mailbox on the server for the Subscriptions window: (name, mailbox
/// id, subscribed).
pub(crate) async fn all_mailboxes(acct: &Account, paths: &Paths) -> Result<Vec<(String, String, bool)>> {
    let client = connect(acct, paths).await?;
    let r = client.request(Method::GetMailbox, GetRequest::<Mailbox<Set>>::new);
    let boxes = r.send_single::<MailboxGetResponse>().await?.take_list();
    let by_id: HashMap<&str, &jmap_client::mailbox::Mailbox<Get>> = boxes.iter().filter_map(|m| Some((m.id()?, m))).collect();
    let mut out = vec![];
    for m in &boxes {
        let Some(id) = m.id() else { continue };
        let mut parts = vec![m.name().unwrap_or("?").to_string()];
        let mut cur = m.parent_id();
        while let Some(p) = cur.and_then(|p| by_id.get(p)) {
            parts.insert(0, p.name().unwrap_or("?").to_string());
            cur = p.parent_id();
            if parts.len() > 32 {
                break;
            }
        }
        let name = if m.role() == Role::Inbox { "INBOX".to_string() } else { parts.join("/") };
        out.push((name, id.to_string(), m.is_subscribed() || m.role() == Role::Inbox));
    }
    Ok(out)
}

/// Subscribe or unsubscribe mailboxes (by mailbox id).
pub(crate) async fn set_subscribed(acct: &Account, paths: &Paths, changes: &[(String, bool)]) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let client = connect(acct, paths).await?;
    let mut r = client.request(Method::SetMailbox, SetRequest::<Mailbox<Set>>::new);
    let set = &mut r.args;
    for (id, on) in changes {
        set.update(id).is_subscribed(*on);
    }
    r.send_single::<jmap_client::core::response::MailboxSetResponse>().await?;
    Ok(())
}

/// Mirror the mailbox list into folders. Returns (folder id, name, mailbox id), INBOX first.
async fn sync_mailboxes(ctx: &Ctx, client: &Client, store: &mut Store) -> Result<Vec<(i64, String, String)>> {
    let mut boxes = metadata::read("Mailbox/get", || {
        let r = client.request(Method::GetMailbox, GetRequest::<Mailbox<Set>>::new);
        r.send_single::<MailboxGetResponse>()
    }).await?;
    mirror_mailboxes(ctx, store, boxes.take_list())
}

fn mirror_mailboxes(ctx: &Ctx, store: &Store, boxes: Vec<jmap_client::mailbox::Mailbox<Get>>) -> Result<Vec<(i64, String, String)>> {
    let locks = ctx.paths.data_dir.join("maildir-sync");
    crate::platform::permissions::private_dir().recursive(true).create(&locks)?;
    let _lock = store::lock_account(&locks, &ctx.acct.name)?.context("Another Maildir update is in progress")?;
    store.resume_jmap_renames()?;
    let by_id: HashMap<&str, &jmap_client::mailbox::Mailbox<Get>> = boxes.iter().filter_map(|m| Some((m.id()?, m))).collect();
    let path = |m: &jmap_client::mailbox::Mailbox<Get>| {
        let mut parts = vec![m.name().unwrap_or("?").to_string()];
        let mut cur = m.parent_id();
        while let Some(p) = cur.and_then(|p| by_id.get(p)) {
            parts.insert(0, p.name().unwrap_or("?").to_string());
            cur = p.parent_id();
            if parts.len() > 32 {
                break;
            }
        }
        parts.join("/")
    };
    let mut out = Vec::new();
    let mut keep = Vec::new();
    let named = |m: &jmap_client::mailbox::Mailbox<Get>| if m.role() == Role::Inbox { "INBOX".to_string() } else { path(m) };
    // An explicit folder mapping overrides the role reported by the server.
    let roles: Vec<(String, Option<&str>)> = boxes
        .iter()
        .map(|m| {
            let name = named(m);
            let special = match m.role() {
                Role::Inbox => Some("inbox"),
                Role::Sent => Some("sent"),
                Role::Drafts => Some("drafts"),
                Role::Trash => Some("trash"),
                Role::Junk => Some("junk"),
                Role::Archive => Some("archive"),
                _ => None,
            };
            let role = ctx.acct.folders.role(&name, special);
            (name, role)
        })
        .collect();
    // Apply the subscription filter consistently to display and sync.
    let subscribed: std::collections::HashSet<String> = boxes.iter().filter(|m| m.is_subscribed()).map(named).collect();
    let skip = if crate::actions::subscribed_only(store, &ctx.acct.name) { crate::actions::unsubscribed(&roles, &subscribed) } else { Default::default() };
    let names: HashMap<_, _> = boxes.iter().zip(&roles).filter_map(|(m, (name, _))| Some((m.id()?, name.as_str()))).collect();
    anyhow::ensure!(names.len() == boxes.len(), "Mailbox/get returned missing or duplicate mailbox IDs");
    let paths: HashSet<_> = names.values().map(|name| crate::maildir::folder_dir(&ctx.acct.name, name, Some("/"))).collect();
    anyhow::ensure!(paths.len() == boxes.len(), "Multiple JMAP mailboxes map to the same Maildir");
    // A new mailbox may reuse a deleted mailbox's name. Retire its old ID
    // before resolving renames or looking up any new folder by name.
    let retired: HashSet<_> = store.remote_folders(&ctx.acct.name)?.into_iter()
        .filter(|(_, _, rid)| !names.contains_key(rid.as_str())).map(|(fid, _, _)| fid).collect();
    if !retired.is_empty() {
        let remaining: Vec<_> = store.folders()?.into_iter()
            .filter(|f| f.account == ctx.acct.name && !retired.contains(&f.id)).map(|f| f.id).collect();
        store.retain_folders(&ctx.acct.name, &remaining, &HashSet::new())?;
    }
    store.rename_jmap_folders(&ctx.acct.name, &names)?;
    for (m, (name, special)) in boxes.iter().zip(&roles) {
        let Some(id) = m.id() else { continue };
        if ctx.acct.sync.exclude.contains(name) || skip.contains(name.as_str()) {
            continue;
        }
        let fid = store.upsert_folder(&ctx.acct.name, name, Some("/"), *special, true)?;
        store.set_folder_remote(fid, id)?;
        let mut state = store.folder_state(fid)?;
        let total = m.total_emails().try_into()?;
        if state.server_exists != total {
            state.server_exists = total;
            store.set_folder_state(fid, state)?;
        }
        keep.push(fid);
        out.push((fid, name.clone(), id.to_string()));
    }
    store.retain_folders(&ctx.acct.name, &keep, &skip)?;  // Unsubscribing preserves locally cached mail.
    store.record_inventory(&ctx.acct, skip.is_empty(), keep.iter().copied())?;
    out.sort_by_key(|(_, n, _)| n != "INBOX");
    Ok(out)
}

/// Bring the index up to date: full listing the first time, then only what
/// changed since the saved state.
async fn sync_emails<R: Remote>(
    ctx: &Ctx,
    client: &impl EmailReader,
    remote: &mut R,
    store: &mut Store,
    folders: &[(i64, String, String)],
) -> Result<()> {
    let acct = &ctx.acct.name;
    // Email/changes cannot supply the unchanged history outside a previous window.
    let window = format!("{:?}", ctx.acct.sync.headers);
    if store.state(acct, "jmap.window")?.as_deref() != Some(&window) {
        let previous = store.state(acct, "jmap.window")?;
        let mut relist = previous.is_some();
        if previous.is_none() && ctx.acct.sync.headers == Window::All {
            for (fid, _, _) in folders {
                if store.folder_state(*fid)?.server_exists as usize > store.indexed_count(*fid)? {
                    relist = true;
                    break;
                }
            }
        }
        if relist { store.set_state(acct, VERIFIED_KEY, None)?; }
        store.set_state(acct, "jmap.window", Some(&window))?;
    }
    let state = match store.state(acct, STATE_KEY)? {
        Some(s) if store.state(acct, VERIFIED_KEY)?.is_some() => s,
        _ => return full_sync(ctx, client, remote, store, folders).await,
    };
    let fid_of: HashMap<&str, i64> = folders.iter().map(|(f, _, m)| (m.as_str(), *f)).collect();
    let mut state = state;
    loop {
        ctx.network.check()?;
        let changes = metadata::read("Email/changes", || client.changes(&state));
        let ch = match ctx.network.read(changes).await {
            Ok(ch) => ch,
            Err(e) if matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Method(m))
                if *m.error() == jmap_client::core::error::MethodErrorType::CannotCalculateChanges) => {
                ctx.status("server can't list changes since last sync; full resync");
                return full_sync(ctx, client, remote, store, folders).await;
            }
            Err(e) => return Err(e),
        };
        let mut updates = EmailUpdates::default();
        for rid in ch.destroyed() {
            remove_email(ctx, store, rid)?;
        }
        let ids: Vec<String> = ch.created().iter().chain(ch.updated()).cloned().collect();
        let mut pages = EmailPages::new(&ids);
        while let Some((chunk, page)) = ctx.network.read(pages.next(client, &HEADER_PROPS)).await? {
            updates.apply_page(ctx, store, &fid_of, chunk, page, true)?;
        }
        updates.merge(ctx, remote, store, folders).await?;
        state = ch.new_state().to_string();
        store.set_state(acct, STATE_KEY, Some(&state))?;
        if !ch.has_more_changes() {
            break;
        }
    }
    // Local flag changes (UI or another Maildir client) not yet pushed.
    for (fid, name, mbid) in folders {
        ctx.network.check()?;
        // List new mailboxes in full because Email/changes omits unchanged messages.
        if store.folder_state(*fid)?.uidvalidity == 0 {
            if ctx.acct.sync.headers == Window::None {
                mark_listed(store, *fid)?;
            } else {
                list_mailbox(ctx, client, store, *fid, name, mbid, ctx.acct.sync.headers.since()).await?;
            }
        }
        let flags = store.merge_flags(*fid, &[], IdentityKind::Remote)?;
        let tags = store.merge_keywords(*fid, &[], IdentityKind::Remote, |_| true)?;
        push(remote, store, flags, tags).await?;
    }
    store.flush()?;
    Ok(())
}

/// Use a nonzero UIDVALIDITY sentinel to mark a completed JMAP listing for the Maildir scanner.
fn mark_listed(store: &Store, fid: i64) -> Result<()> {
    let mut st = store.folder_state(fid)?;
    if st.uidvalidity == 0 {
        st.uidvalidity = 1;
        store.set_folder_state(fid, st)?;
    }
    Ok(())
}

/// Reconcile the current window plus any older messages already in the cache.
async fn full_sync<R: Remote>(ctx: &Ctx, client: &impl EmailReader, remote: &mut R, store: &mut Store,
                              folders: &[(i64, String, String)]) -> Result<()> {
    let since = match ctx.acct.sync.headers {
        Window::None => return Ok(()),
        w => w.since(),
    };
    // Capture the baseline before listing. Publish it only after every request,
    // local change and flag push succeeds. Later changes replay from this point.
    let state = ctx.network.read(client.get_page(&[], &[Property::Id])).await?.state().to_owned();
    let cached = store.remote_email_ids(&ctx.acct.name)?;
    let fid_of = folders.iter().map(|(f, _, m)| (m.as_str(), *f)).collect();
    let mut new_ids = HashSet::new();
    let mut fresh = Vec::new();
    let mut updates = EmailUpdates::default();
    for (fid, name, mbid) in folders {
        ctx.network.check()?;
        if store.folder_state(*fid)?.uidvalidity == 0 {
            fresh.push(*fid);
        }
        let ids = ctx.network.read(client.mailbox_ids(mbid, since)).await?;
        let ids: Vec<_> = ids.into_iter().filter(|id| !cached.contains(id) && new_ids.insert(id.clone())).collect();
        let mut pages = EmailPages::new(&ids);
        while let Some((chunk, page)) = ctx.network.read(pages.next(client, &HEADER_PROPS)).await? {
            updates.apply_page(ctx, store, &fid_of, chunk, page, true)?;
            if ids.len() > chunk.len() {
                ctx.status(format!("{name}: headers {}/{}", ids.len() - pages.remaining.len(), ids.len()));
            }
        }
        ctx.status(format!("{name}: listed"));
    }
    // Absence from a date-limited query does not establish deletion. Request
    // current memberships and keywords, fetching headers only for new rows.
    let cached: Vec<_> = cached.into_iter().collect();
    let mut pages = EmailPages::new(&cached);
    let props = &[Property::Id, Property::MailboxIds, Property::Keywords];
    while let Some((chunk, page)) = ctx.network.read(pages.next(client, props)).await? {
        let need_headers = updates.apply_page(ctx, store, &fid_of, chunk, page, false)?;
        let mut missing = EmailPages::new(&need_headers);
        while let Some((part, page)) = ctx.network.read(missing.next(client, &HEADER_PROPS)).await? {
            updates.apply_page(ctx, store, &fid_of, part, page, true)?;
        }
    }
    for fid in fresh {
        store.relink(fid)?;
        mark_listed(store, fid)?;
    }
    updates.merge(ctx, remote, store, folders).await?;
    store.flush()?;
    store.transaction(|s| {
        s.set_state(&ctx.acct.name, STATE_KEY, Some(&state))?;
        // One complete pass also repairs folders left partly populated by earlier releases.
        s.set_state(&ctx.acct.name, VERIFIED_KEY, Some("1"))
    })
}

#[derive(Default)]
struct EmailUpdates {
    flags: HashMap<i64, Vec<(u32, u8)>>,
    tags: HashMap<i64, Vec<(u32, String)>>,
}

fn remove_email(ctx: &Ctx, store: &mut Store, rid: &str) -> Result<()> {
    for (fid, uid) in store.rows_for_rid(&ctx.acct.name, rid)? {
        store.delete_uids(fid, &[uid])?;
        ctx.send(Event::Changed(fid));
    }
    store.forget_remote_id(&ctx.acct.name, rid)
}

fn validate_page(ids: &[String], page: &EmailGetResponse) -> Result<()> {
    let mut expected: HashSet<_> = ids.iter().map(String::as_str).collect();
    for rid in page.not_found() {
        anyhow::ensure!(expected.remove(rid.as_str()), "Unexpected Email/get notFound ID");
    }
    for email in page.list() {
        let rid = email.id().context("Missing Email/get ID")?;
        anyhow::ensure!(expected.remove(rid), "Unexpected Email/get ID");
        anyhow::ensure!(!email.mailbox_ids().is_empty(), "Missing mailbox memberships for {rid}");
    }
    anyhow::ensure!(expected.is_empty(), "Incomplete Email/get response");
    Ok(())
}

impl EmailUpdates {
    /// A membership-only response can remove rows or refresh their flags.
    /// Defer an email with a new membership until its headers are available.
    fn apply_page(&mut self, ctx: &Ctx, store: &mut Store, folders: &HashMap<&str, i64>,
                  ids: &[String], mut page: EmailGetResponse, headers: bool) -> Result<Vec<String>> {
        validate_page(ids, &page)?;
        for rid in page.not_found() { remove_email(ctx, store, rid)?; }
        let mut removed = Vec::new();
        let mut need_headers = Vec::new();
        let mut added: HashMap<i64, Vec<Header>> = HashMap::new();
        for email in page.take_list() {
            let rid = email.id().context("Missing Email/get ID")?;
            let memberships = email.mailbox_ids();
            let want: Vec<_> = memberships.into_iter().filter_map(|m| folders.get(m).copied()).collect();
            let have = store.rows_for_rid(&ctx.acct.name, rid)?;
            if !headers && want.iter().any(|fid| !have.iter().any(|(f, _)| f == fid)) {
                need_headers.push(rid.to_owned());
                continue;
            }
            for (fid, uid) in &have {
                if !want.contains(fid) {
                    removed.push((*fid, *uid));
                }
            }
            for fid in want {
                if let Some((_, uid)) = have.iter().find(|(f, _)| *f == fid) {
                    self.flags.entry(fid).or_default().push((*uid, flags_of(&email.keywords())));
                    self.tags.entry(fid).or_default().push((*uid, tags_of(&email.keywords())));
                } else {
                    let uid = store.uid_for(fid, rid)?;
                    added.entry(fid).or_default().push(header_of(&email, uid));
                }
            }
        }
        for (fid, headers) in added {
            store.insert_headers(fid, &headers)?;
            ctx.send(Event::Changed(fid));
        }
        // Index new memberships first. An interrupted retry can still find an
        // older message by its cached ID even when it moved outside the window.
        for (fid, uid) in removed {
            store.delete_uids(fid, &[uid])?;
            store.drop_rid(fid, uid)?;
            ctx.send(Event::Changed(fid));
        }
        Ok(need_headers)
    }

    async fn merge<R: Remote>(mut self, ctx: &Ctx, remote: &mut R, store: &mut Store,
                              folders: &[(i64, String, String)]) -> Result<()> {
        for (fid, _, _) in folders {
            ctx.network.check()?;
            if let Some(tags) = self.tags.remove(fid) {
                let pushes = store.merge_keywords(*fid, &tags, IdentityKind::Remote, |_| true)?;
                push(remote, store, vec![], pushes).await?;
            }
            if let Some(flags) = self.flags.remove(fid) {
                let pushes = store.merge_flags(*fid, &flags, IdentityKind::Remote)?;
                push(remote, store, pushes, vec![]).await?;
                ctx.send(Event::Changed(*fid));
            }
        }
        Ok(())
    }
}

/// Populate a newly included mailbox and relink its pre-existing Maildir files.
async fn list_mailbox(ctx: &Ctx, client: &impl EmailReader, store: &mut Store, fid: i64, name: &str,
                      mbid: &str, since: Option<i64>) -> Result<()> {
    let ids = ctx.network.read(client.mailbox_ids(mbid, since)).await?;
    let total = ids.len();
    let mut pages = EmailPages::new(&ids);
    while let Some((chunk, mut page)) = ctx.network.read(pages.next(client, &HEADER_PROPS)).await? {
        validate_page(chunk, &page)?;
        let emails = page.take_list();
        let mut headers = Vec::with_capacity(emails.len());
        for e in &emails {
            if e.mailbox_ids().contains(&mbid) && let Some(rid) = e.id() {
                headers.push(header_of(e, store.uid_for(fid, rid)?));
            }
        }
        store.insert_headers(fid, &headers)?;
        if total > chunk.len() {
            ctx.status(format!("{name}: headers {}/{total}", total - pages.remaining.len()));
        }
        ctx.send(Event::Changed(fid));
    }
    if total > 0 {
        store.relink(fid)?;
    }
    mark_listed(store, fid)
}

const BLOB_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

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

    fn parallel(&self) -> usize {
        self.client.session().core_capabilities().unwrap().max_concurrent_requests().clamp(1, PARALLEL_DOWNLOADS)
    }

    fn http_client(base: &str, mut headers: reqwest::header::HeaderMap, idle: Duration) -> Result<reqwest::Client> {
        headers.remove(reqwest::header::CONTENT_TYPE);
        Ok(thurn_dav::service_http(&reqwest::Url::parse(base)?)?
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
            let started = Instant::now();
            let resp = self.http.get(&url).send().await.with_context(|| {
                format!("Waiting for download headers, 0 body bytes received in {:.1}s", started.elapsed().as_secs_f64())
            })?;
            if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt < 7 {
                sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
                continue;
            }
            if resp.status() == reqwest::StatusCode::BAD_REQUEST && attempt < 7 {
                // Back off when JMAP reports a concurrency or request limit.
                let body = resp.text().await.context("Reading JMAP download error response")?;
                if body.contains("error:limit") {
                    sleep(wait).await;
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
async fn without_attachments(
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

struct DownloadedBody {
    target: CapturedTarget,
    blob: String,
    result: Result<Vec<u8>>,
}

/// Keep only active requests across pages and mailbox checks. Dropping the
/// worker on disconnect cancels the requests, leaving their rows pending.
#[derive(Default)]
struct Backfill {
    ready: BodyBatch,
    progress: OfflineProgress,
    folder: Option<i64>,
    active: HashSet<i64>,
    previous_session: HashSet<i64>,
    downloads: tokio::task::JoinSet<DownloadedBody>,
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

    async fn finish_one(&mut self, ctx: &Ctx, store: &mut Store, fid: i64, name: &str) -> Result<()> {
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

    fn save(&mut self, ctx: &Ctx, store: &mut Store, folder: i64, name: &str, body: DownloadedBody, partial: bool) -> Result<()> {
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
async fn fetch_bodies(ctx: &Ctx, client: &Client, dl: &Downloader, store: &mut Store, fid: i64, name: &str, queue: &mut Backfill) -> Result<usize> {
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
    let mut missing = store.pending_downloads(fid, policy.bodies.since(), policy.max_body_size, BODY_BATCH + queue.active.len())?;
    if missing.is_empty() && policy.attachments == crate::config::Attachments::All {
        missing.extend(store.partial_downloads(fid, policy.bodies.since(), policy.max_body_size, BODY_BATCH + queue.active.len())?
            .into_iter().map(|(uid, id, _)| (uid, id)));
    }
    missing.retain(|(_, id)| !queue.active.contains(id));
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
    for (uid, id) in missing {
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

/// Server writes for local changes. Keeps its own index connection for
/// folder → mailbox and uid → email id lookups.
pub(crate) struct JmapRemote {
    client: Arc<Client>,
    api: collections::CollectionApi,
    store: Store,
    account: String,
}

impl JmapRemote {
    pub(crate) async fn connect(acct: &Account, paths: &Paths) -> Result<Self> {
        let client = connect(acct, paths).await?;
        let api = collections::CollectionApi::from_session(acct, &client, "urn:ietf:params:jmap:mail")?;
        Ok(Self { client: Arc::new(client), api, store: Store::open(paths)?, account: acct.name.clone() })
    }

    async fn renew(&mut self, ctx: &Ctx, queue: &mut Backfill) -> Result<Downloader> {
        ctx.network.check()?;
        log::info!(account = ctx.acct.name.as_str(); "JMAP read returned HTTP 401, renewing session and retrying once");
        if matches!(ctx.acct.auth, Auth::Oauth2 { .. }) {
            oauth::access_token_except(&ctx.acct, &ctx.paths, bearer(&self.client)).await?;
        }
        let client = connect(&ctx.acct, &ctx.paths).await?;
        anyhow::ensure!(client.account == self.client.account, "JMAP account changed during session renewal");
        self.api = collections::CollectionApi::from_session(&ctx.acct, &client, "urn:ietf:params:jmap:mail")?;
        self.client = Arc::new(client);
        queue.previous_session.clone_from(&queue.active);
        Downloader::new(&self.client)
    }

    async fn patch_emails(&mut self, ids: &[String], patch: Value) -> Result<()> {
        let mut pending = ids;
        while !pending.is_empty() {
            let limit = self.client.current().await?.core_capabilities().context("Missing JMAP core capabilities")?.max_objects_in_set().max(1);
            let batch = &pending[..pending.len().min(limit)];
            pending = &pending[batch.len()..];
            let updates: serde_json::Map<_, _> = batch.iter().map(|id| (id.clone(), patch.clone())).collect();
            let reply = self.api.call("Email/set", json!({"update":updates})).await?;
            check_set(&mut serde_json::from_value(reply)?, batch)?;
        }
        Ok(())
    }

    fn mailbox(&self, folder: &str) -> Result<(i64, String)> {
        self.store
            .remote_folders(&self.account)?
            .into_iter()
            .find(|(_, n, _)| n == folder)
            .map(|(f, _, m)| (f, m))
            .with_context(|| format!("unknown mailbox {folder}"))
    }
}

fn check_set(resp: &mut EmailSetResponse, ids: &[String]) -> Result<()> {
    for id in ids {
        resp.updated(id).map_err(|e| anyhow!("server refused change to {id}: {e}"))?;
    }
    Ok(())
}

impl crate::sync::IndexedRemote for JmapRemote {
    fn bearer(&self) -> Option<&str> {
        bearer(&self.client)
    }
    async fn connect(acct: &Account, paths: &Paths) -> Result<Self> { Self::connect(acct, paths).await }
}

impl Remote for JmapRemote {
    const KIND: IdentityKind = IdentityKind::Remote;

    async fn fetch_message(&mut self, t: &CapturedTarget) -> Result<Vec<u8>> {
        let e = email_one(&self.client, t.rid()?, &[Property::Id, Property::BlobId]).await?.context("message is gone on the server")?;
        Downloader::new(&self.client)?.get(e.blob_id().context("no blob id")?).await
    }

    async fn edit(&mut self, store: &mut Store, targets: &[CapturedTarget], delta: &EditDelta) -> Result<()> {
        let patch = match delta {
            EditDelta::Flags(add, rem) => membership_patch("keywords", keywords_of(*add), keywords_of(*rem)),
            EditDelta::Keywords(add, rem) => membership_patch("keywords", add.iter().map(String::as_str), rem.iter().map(String::as_str)),
        };
        let limit = self.client.current().await?.core_capabilities().context("Missing JMAP core capabilities")?.max_objects_in_set().max(1);
        for batch in targets.chunks(limit) {
            let updates = batch.iter().map(|t| Ok((t.rid()?.to_owned(), patch.clone()))).collect::<Result<serde_json::Map<_, _>>>()?;
            let reply = self.api.call("Email/set", json!({"update":updates})).await?;
            let mut response: EmailSetResponse = serde_json::from_value(reply)?;
            let mut confirmed = vec![];
            let mut refused = None;
            for t in batch {
                match response.updated(t.rid()?) {
                    Ok(_) => confirmed.push(t.clone()),
                    Err(e) => { refused.get_or_insert(e); }
                }
            }
            store.ack(&confirmed, delta)?;
            if let Some(e) = refused { anyhow::bail!("server refused message change: {e}"); }
        }
        Ok(())
    }

    async fn move_msg(&mut self, t: &CapturedTarget, to: &str, _: bool) -> Result<()> {
        let (_, from_mb) = self.mailbox(&t.name)?;
        let (_, to_mb) = self.mailbox(to)?;
        let rid = t.rid()?.to_owned();
        if from_mb == to_mb { return Ok(()); }
        self.patch_emails(&[rid], membership_patch("mailboxIds", [to_mb.as_str()], [from_mb.as_str()])).await
    }

    async fn delete_msg(&mut self, t: &CapturedTarget) -> Result<()> {
        let (_, mb) = self.mailbox(&t.name)?;
        let rid = t.rid()?.to_owned();
        let result = self.api.call("Email/get", json!({"ids":[rid], "properties":["id","mailboxIds"]})).await?;
        let Some(email) = collections::array(&result, "list")?.first() else {
            anyhow::ensure!(collections::array(&result, "notFound")?.contains(&json!(rid)), "Incomplete Email/get response");
            return Ok(());
        };
        anyhow::ensure!(collections::field(email, "id")? == rid, "Unexpected Email/get ID");
        let memberships = email["mailboxIds"].as_object().context("Missing email mailbox memberships")?;
        if !memberships.contains_key(&mb) { return Ok(()); }
        if memberships.len() > 1 {
            self.patch_emails(&[rid], membership_patch("mailboxIds", [], [mb.as_str()])).await?;
        } else {
            // Another client could have added a membership since Email/get.
            let result = self.api.call("Email/set", json!({"destroy":[rid], "ifInState":collections::field(&result, "state")?})).await?;
            serde_json::from_value::<EmailSetResponse>(result)?.destroyed(&rid)?;
        }
        Ok(())
    }

    async fn delete_msgs(&mut self, targets: &[CapturedTarget]) -> Result<()> {
        for t in targets {
            self.delete_msg(t).await?;
        }
        Ok(())
    }

    /// Subscribe newly created mailboxes so the default filtered view includes them.
    async fn create_folder(&mut self, parent: Option<&str>, name: &str, _full: &str) -> Result<()> {
        let parent = parent.map(|p| self.mailbox(p)).transpose()?.map(|(_, id)| id);
        let mut r = self.client.request(Method::SetMailbox, SetRequest::<Mailbox<Set>>::new);
        let id = jmap_client::core::set::SetObject::create_id(r.args.create().name(name).parent_id(parent).is_subscribed(true)).context("mailbox create id")?;
        r.send_single::<MailboxSetResponse>().await?.created(&id)?;
        Ok(())
    }

    async fn rename_folder(&mut self, folder: &str, name: &str, _full: &str) -> Result<()> {
        let (_, id) = self.mailbox(folder)?;
        let mut r = self.client.request(Method::SetMailbox, SetRequest::<Mailbox<Set>>::new);
        r.args.update(&id).name(name);
        r.send_single::<MailboxSetResponse>().await?.updated(&id)?;
        Ok(())
    }

    async fn delete_folder(&mut self, folder: &str) -> Result<()> {
        let (_, id) = self.mailbox(folder)?;
        let mut r = self.client.request(Method::SetMailbox, SetRequest::<Mailbox<Set>>::new);
        r.args.destroy([&id]).arguments().on_destroy_remove_emails(true);  // Deleting the mailbox also removes its messages after UI confirmation.
        r.send_single::<MailboxSetResponse>().await?.destroyed(&id)?;
        Ok(())
    }

    async fn append(&mut self, folder: &str, raw: &[u8], flags: u8, date: i64) -> Result<()> {
        let (_, mb) = self.mailbox(folder)?;
        import(&self.client, raw.to_vec(), &mb, &keywords_of(flags), (date > 0).then_some(date)).await?;
        Ok(())
    }
}


pub(crate) async fn syncer(ctx: Ctx, mut kicks: UnboundedReceiver<Kick>, once: bool) {
    let mut attempt = 0;
    loop {
        let mut connection = ctx.network.connected().await;
        match run_syncer(&ctx, &mut kicks, once, &mut attempt, &mut connection).await {
            Ok(()) => {
                ctx.send(Event::Done(ctx.acct.name.clone()));
                return;
            }
            Err(e) => {
                if e.is::<crate::sync::network::NetworkChanged>() || connection.has_changed().unwrap_or(false) { attempt = 0; continue; }
                ctx.sync_failure(&e, once, attempt);
                if once {
                    ctx.send(Event::Done(ctx.acct.name.clone()));
                    return;
                }
                tokio::select! {
                    _ = connection.changed() => attempt = 0,
                    _ = sleep(backoff(attempt)) => attempt += 1,
                }
            }
        }
    }
}

/// Maildir writes from this worker also wake the watcher. Coalesce those
/// notifications without delaying push, manual checks or the fallback poll.
async fn wait_for_check(
    kicks: &mut UnboundedReceiver<Kick>,
    local_pending: &mut bool,
    local_check: Instant,
    next_poll: Instant,
) -> bool {
    loop {
        tokio::select! {
            _ = sleep_until(next_poll) => return true,
            _ = sleep_until(local_check), if *local_pending => return true,
            kick = kicks.recv() => match kick {
                Some(Kick::Local) => *local_pending = true,
                Some(Kick::All | Kick::Folder(_)) => return true,
                None => return false,
            }
        }
    }
}

async fn run_syncer(ctx: &Ctx, kicks: &mut UnboundedReceiver<Kick>, once: bool, attempt: &mut u32, connection: &mut tokio::sync::watch::Receiver<bool>) -> Result<()> {
    ctx.status("connecting (JMAP)");
    ctx.network.check()?;
    let mut remote = JmapRemote::connect(&ctx.acct, &ctx.paths).await?;
    let mut store = Store::open(&ctx.paths)?;
    let mut downloader = Downloader::new(&remote.client)?;
    let mut queue = Backfill::default();
    'sync: loop {
        ctx.network.check()?;
        while kicks.try_recv().is_ok() {}
        let mut folders = match ctx.network.read(sync_mailboxes(ctx, &remote.client, &mut store)).await {
            Err(e) if e.is::<metadata::RejectedRead>() => {
                downloader = remote.renew(ctx, &mut queue).await?;
                ctx.network.read(sync_mailboxes(ctx, &remote.client, &mut store)).await.map_err(sign_in_error)?
            }
            result => result?,
        };
        ctx.send(Event::Folders);
        push_local(ctx, &mut remote, &mut store).await?;
        match sync_emails(ctx, &*remote.client.clone(), &mut remote, &mut store, &folders).await {
            Err(e) if e.is::<metadata::RejectedRead>() => {
                downloader = remote.renew(ctx, &mut queue).await?;
                sync_emails(ctx, &*remote.client.clone(), &mut remote, &mut store, &folders).await.map_err(sign_in_error)?;
            }
            result => result?,
        }
        ctx.network.check()?;
        crate::actions::apply_blocked(&mut remote, &mut store, &ctx.acct.name).await;
        crate::rules::apply_new(&mut remote, &mut store, &ctx.paths, &ctx.acct.name).await;

        // Resume in-flight downloads in their original folder after a push.
        if !queue.active.is_empty() {
            if let Some(index) = folders.iter().position(|(fid, _, _)| Some(*fid) == queue.folder) {
                folders[..=index].rotate_right(1);
            } else {
                queue = Backfill::default();
            }
        }
        let whole_messages = ctx.acct.sync.attachments == crate::config::Attachments::All;
        let mut local_pending = false;
        let next_poll = Instant::now() + ctx.acct.sync.poll_interval;
        let local_check = Instant::now() + Duration::from_secs(30);
        let mut retry_at = None;
        let mut waiting = 0;
        for (fid, name, _) in &folders {
            let mut refreshed = false;
            loop {
                let batch = tokio::select! {
                    // Part-by-part assembly keeps its own state until a page is saved.
                    wake = wait_for_check(kicks, &mut local_pending, local_check, next_poll),
                        if !once && whole_messages => {
                        queue.ready.commit(ctx, &store, *fid, name, &mut queue.progress)?;
                        if !wake { return Ok(()); }
                        store.flush()?;
                        ctx.send(Event::Changed(*fid));
                        continue 'sync;
                    }
                    result = ctx.network.read(fetch_bodies(ctx, &remote.client, &downloader, &mut store, *fid, name, &mut queue)) => result,
                };
                if batch.as_ref().is_err_and(|e| e.is::<crate::sync::network::NetworkChanged>()) {
                    queue.ready.commit(ctx, &store, *fid, name, &mut queue.progress)?;
                }
                match batch {
                    Ok(0) => break,
                    Ok(_) => {
                        refreshed = false;
                        if !once && !whole_messages
                            && (!kicks.is_empty() || Instant::now() >= next_poll) {
                            continue 'sync;
                        }
                    }
                    Err(error) if unauthorized(&error) && !refreshed => {
                        downloader = remote.renew(ctx, &mut queue).await?;
                        refreshed = true;
                    }
                    Err(error) => return Err(sign_in_error(error).context("JMAP download message bodies")),
                }
            }
            if let (Some(t), count) = store.body_retry_status(*fid, ctx.acct.sync.bodies.since(), ctx.acct.sync.max_body_size)? {
                waiting += count;
                retry_at = Some(retry_at.map_or(t, |previous: i64| previous.min(t)));
            }
        }
        *attempt = 0;
        if retry_at.is_some() {
            if once { bail!("JMAP body downloads pending retry"); }
            ctx.status(format!("Mail checked. Offline downloads waiting to retry: {waiting}"));
        } else {
            ctx.status("up to date");
        }
        if once { return Ok(()); }
        if local_pending { continue; }
        let wait = retry_at.map(|t| Duration::from_secs((t - jiff::Timestamp::now().as_second()).max(0) as u64))
            .unwrap_or(ctx.acct.sync.poll_interval);
        tokio::select! {
            _ = connection.changed() => anyhow::bail!(crate::sync::network::NetworkChanged),
            kick = kicks.recv() => if kick.is_none() { return Ok(()) },
            _ = sleep_until(next_poll.min(Instant::now() + wait)) => {}
        }
    }
}

/// EventSource covers all folders. A replacement stream cannot tell us which
/// changes were missed while disconnected, so catch up from the durable cursor.
pub(crate) async fn pusher(ctx: Ctx, kick: UnboundedSender<Kick>) {
    let mut connected = false;
    let mut attempt: u32 = 0;
    loop {
        let mut connection = ctx.network.connected().await;
        let result = tokio::select! {
            biased;
            _ = connection.changed() => { attempt = 0; continue; }
            _ = kick.closed() => return,
            result = run_pusher(&ctx, &kick, &mut attempt, &mut connected, PUSH_IDLE) => result,
        };
        if kick.is_closed() {
            return;
        }
        let temporary = match &result {
            Ok(()) => true, // clean EOF or an interrupted stream
            Err(e) => crate::sync::network::interrupted(e),
        };
        let delay = if temporary {
            Duration::from_secs((2u64 << attempt.min(8)).min(300))
        } else {
            if let Err(e) = result { ctx.status(format!("push interrupted: {e:#}")); }
            backoff(attempt)
        };
        log::info!(account = ctx.acct.name.as_str(); "JMAP push disconnected, retrying in {}s", delay.as_secs());
        tokio::select! {
            _ = connection.changed() => attempt = 0,
            _ = kick.closed() => return,
            _ = sleep(delay) => attempt = attempt.saturating_add(1),
        }
    }
}

const PING: u64 = 60;
const PUSH_IDLE: Duration = Duration::from_secs(PING * 5 / 2);

async fn run_pusher(ctx: &Ctx, kick: &UnboundedSender<Kick>, attempt: &mut u32, connected: &mut bool, idle: Duration) -> Result<()> {
    let client = connect(&ctx.acct, &ctx.paths).await?;
    let mut stream = tokio::time::timeout(transport::TIMEOUT, client.events())
        .await.context("JMAP push connection timed out")??;
    let started = Instant::now();
    if std::mem::replace(connected, true) {
        log::info!(account = ctx.acct.name.as_str(); "JMAP push reconnected, checking for missed mail");
        if kick.send(Kick::All).is_err() { return Ok(()); }
    }
    let mut parser = jmap_client::event_source::parser::EventParser::default();
    loop {
        let Some(n) = parser.filter_notification() else {
            let Ok(Ok(Some(bytes))) = tokio::time::timeout(idle, stream.chunk()).await else { break };
            parser.push_bytes(bytes.to_vec());
            continue;
        };
        match n {
            // jmap-client 0.4.5 decodes a comment-only SSE heartbeat as empty JSON.
            Err(jmap_client::Error::Parse(e)) if e.is_eof() && e.line() == 1 && e.column() == 0 => {}
            // Some servers end the stream with an untyped empty object. The
            // library discards the event name. Reconnect and reconcile rather
            // than skipping a possible change. Surface repeated bad streams.
            Err(jmap_client::Error::Parse(e)) if (*attempt == 0 || started.elapsed() >= Duration::from_secs(60))
                && e.is_data() && e.line() == 1 && e.column() == 2
                && e.to_string().starts_with("missing field `@type`") => {
                log::info!(account = ctx.acct.name.as_str(); "JMAP push received an untyped event, reconnecting");
                break;
            }
            Err(jmap_client::Error::Transport(_)) => break,
            Err(error) => return Err(error.into()),
            Ok(PushNotification::StateChange(_)) => {
                if kick.send(Kick::All).is_err() { return Ok(()); }
            }
            Ok(_) => {}
        }
    }
    // An endpoint that immediately closes each new stream must keep backing off.
    if started.elapsed() >= Duration::from_secs(60) { *attempt = 0; }
    Ok(())
}

pub(crate) async fn interactive<R: crate::sync::IndexedRemote>(ctx: Ctx, mut rx: UnboundedReceiver<Cmd>, kick: UnboundedSender<Kick>) {
    let mut store = match Store::open(&ctx.paths) {
        Ok(s) => s,
        Err(e) => return ctx.error(e),
    };
    let mut remote: Option<R> = None;
    let mut connection = ctx.network.subscribe();
    while let Some(cmd) = rx.recv().await {
        if let Cmd::BatchEnd(done) = cmd { let _ = done.send(()); continue; }
        if connection.has_changed().unwrap_or(false) {
            remote = None;
            connection.borrow_and_update();
        }
        if ctx.offline_command(&store, &cmd) { continue; }
        let r = match cmd {
            Cmd::Transmit(built) => crate::send::transmit(&ctx.acct, &ctx.paths, &built)
                .await
                .map(|_| ctx.status(format!("redirected to {}", built.recipients.join(", "))))
                .map_err(|e| e.context("not sent")),
            Cmd::Compose { draft, action, reply } => {
                crate::sync::finish_compose(&ctx, &mut store, *draft, action, reply, &kick).await;
                Ok(())
            }
            Cmd::ServerSearch(words) => {
                ctx.status("searching the server…");
                match crate::search::server(&ctx.acct, &ctx.paths, &words).await {
                    Ok(ids) => {
                        ctx.status(format!("server: {} matches", ids.len()));
                        ctx.send(Event::Found(ids));
                        Ok(())
                    }
                    Err(e) => Err(e.context("server search")),
                }
            }
            Cmd::Act { id, source, target } => {
                let fid = store.folder_of(id).ok().flatten();
                let r = async {
                    if remote.is_none() {
                        remote = Some(R::connect(&ctx.acct, &ctx.paths).await?);
                    }
                    anyhow::ensure!(store.folder_of(id)? == Some(source), "Message changed folders before move");
                    crate::actions::apply(remote.as_mut().unwrap(), &mut store, &ctx.acct.name, id, &target, true).await
                }
                .await;
                if let Some(f) = fid {
                    ctx.send(Event::Changed(f));
                }
                r.map(|msg| {
                    let _ = kick.send(Kick::All);
                    ctx.status(msg)
                })
            }
            Cmd::Folder(op) => {
                let r = async {
                    if remote.is_none() {
                        remote = Some(R::connect(&ctx.acct, &ctx.paths).await?);
                    }
                    crate::actions::folder_op(remote.as_mut().unwrap(), &mut store, &ctx.acct.name, &op).await
                }
                .await;
                ctx.send(Event::Folders);
                let _ = kick.send(Kick::All);
                r.map(|msg| ctx.status(msg))
            }
            cmd => {
                let operation = match &cmd {
                    Cmd::FetchBody(_) => "download message",
                    Cmd::Complete(_) => "download complete message",
                    Cmd::SetFlag { .. } => "update message flag",
                    Cmd::SetKeyword { .. } => "update message keyword",
                    _ => unreachable!(),
                };
                let result = async {
                    let Some(t) = crate::sync::prepare::<R>(&ctx, &store, &cmd)? else { return Ok(()) };
                    let first = crate::sync::handle(&ctx, &mut store, &mut remote, &cmd, &t).await;
                    if let Err(e) = &first && unauthorized(e) && ctx.acct.is_jmap()
                        && let Some(session) = remote.take()
                    {
                        ctx.network.check()?;
                        if matches!(ctx.acct.auth, Auth::Oauth2 { .. }) {
                            oauth::access_token_except(&ctx.acct, &ctx.paths, session.bearer()).await?;
                        }
                        return crate::sync::handle(&ctx, &mut store, &mut remote, &cmd, &t).await.map_err(sign_in_error);
                    }
                    first
                }.await.with_context(|| format!("{}: {operation}", if ctx.acct.receives_graph() { "Graph" } else { "JMAP" }));
                match result {
                    Err(error) if crate::sync::network::interrupted(&error) => {
                        remote = None;
                        ctx.sync_failure(&error, false, 0);
                        Ok(())
                    }
                    result => result,
                }
            }
        };
        if let Err(e) = r {
            remote = None;
            ctx.error(format!("{e:#}"));
        }
    }
}

/// Email ids whose text contains all the words (Email/query, server-side).
pub(crate) async fn search_text(acct: &Account, paths: &Paths, words: &[String]) -> Result<Vec<String>> {
    use jmap_client::email::query::Filter as F;
    let client = connect(acct, paths).await?;
    let mut ids = vec![];
    loop {
        let mut r = client.request(Method::QueryEmail, QueryRequest::<Email<Set>>::new);
        r.args
            .filter(Filter::and(words.iter().map(|w| F::text(w.clone()))))
            .position(ids.len() as i32)
            .limit(QUERY_PAGE);
        let resp = r.send_single::<QueryResponse>().await?;
        if resp.ids().is_empty() {
            break;
        }
        ids.extend(resp.ids().iter().cloned());
        if ids.len() >= 5000 {
            break;
        }
    }
    Ok(ids)
}

/// Stage a draft, submit it with an explicit envelope, then remove the draft. The caller files the
/// Bcc-inclusive Sent copy. Confirmed pre-submission failures and refusals carry
/// [`crate::send::NotSent`].
pub async fn submit(acct: &Account, paths: &Paths, built: &crate::compose::Built) -> Result<()> {
    // Sign-in, connection, identity, mailbox and staging: none of it sends.
    let (client, identity_id, email_id) =
        stage_submission(acct, paths, built).await.map_err(|e| e.context(crate::send::NotSent))?;
    let from = built.envelope_from.to_ascii_lowercase();
    let mut r = client.request(Method::SetEmailSubmission, SetRequest::<EmailSubmission<Set>>::new);
    r.args
        .create_with_id("send")
        .email_id(&email_id)
        .identity_id(identity_id)
        .envelope(from.as_str(), built.recipients.iter().map(String::as_str));
    let cid = "send".to_string();
    let result = r
        .send_single::<jmap_client::core::response::EmailSubmissionSetResponse>()
        .await
        .and_then(|mut resp| resp.created(&cid).map(drop));
    let _ = email_destroy(&client, &email_id).await;
    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            let refused = submission_not_sent(&e);
            let permanent = submission_refused(&e);
            let e = anyhow::Error::from(e);
            let e = if permanent { e.context(crate::send::Refused) } else { e };
            let e = if refused { e.context(crate::send::NotSent) } else { e };
            Err(e.context("server refused the submission"))
        }
    }
}

/// Classify repeatable submission refusals for user review. Authentication, permission and
/// rate-limit failures may clear on retry.
fn submission_refused(e: &jmap_client::Error) -> bool {
    use jmap_client::Error as E;
    let permanent = |s: u32| (400..500).contains(&s) && ![401, 403, 408, 429].contains(&s);
    match e {
        E::Server(s) => s.get(..3).and_then(|c| c.parse().ok()).is_some_and(permanent),
        E::Problem(p) => p.status().is_some_and(permanent),
        E::Method(m) => {
            use jmap_client::core::error::MethodErrorType as M;
            !matches!(m.error(), M::ServerUnavailable | M::ServerFail | M::ServerPartialFail | M::StateMismatch)
        }
        E::Set(s) => !matches!(s.error(), jmap_client::core::set::SetErrorType::RateLimit),
        _ => false,
    }
}

fn submission_not_sent(e: &jmap_client::Error) -> bool {
    use jmap_client::Error as E;
    let status_refused = |s: u32| (400..600).contains(&s) && s != 502 && s != 504;
    match e {
        E::Transport(t) => t.is_connect() || t.is_builder(),
        // HTTP errors can lack a JMAP problem body.
        E::Server(s) => s.get(..3).and_then(|c| c.parse().ok()).is_some_and(status_refused),
        // RFC 8620 section 3.6.1 problem responses reject the entire request.
        E::Problem(p) => p.status().is_none_or(status_refused),
        // A method refusal confirms that no submission was created.
        E::Method(_) | E::Set(_) => true,
        _ => false,
    }
}

/// Establish the session, resolve a sending identity and stage the draft. Mark permanent staging
/// failures with [`crate::send::Refused`] and a corrective action.
async fn stage_submission(acct: &Account, paths: &Paths, built: &crate::compose::Built) -> Result<(Client, String, String)> {
    let client = connect(acct, paths).await?;
    require_capability(&client, "urn:ietf:params:jmap:submission").map_err(|e| config_refusal(format!("{e}. Configure SMTP to send mail.")))?;
    let staged = stage_on(&client, built).await.map_err(|e| {
        if !crate::send::refused(&e) && e.chain().any(|c| c.downcast_ref::<jmap_client::Error>().is_some_and(submission_refused)) {
            e.context(crate::send::Refused)
        } else {
            e
        }
    })?;
    Ok((client, staged.0, staged.1))
}

/// A permanent configuration problem found while staging, with the action
/// that fixes it.
fn config_refusal(action: String) -> anyhow::Error {
    anyhow::anyhow!(action).context(crate::send::Refused)
}

/// [`stage_submission`] after connecting: (identity id, staged email id).
async fn stage_on(client: &Client, built: &crate::compose::Built) -> Result<(String, String)> {
    use serde::Deserialize;
    let from = built.envelope_from.to_ascii_lowercase();
    let args = json!({"accountId":client.account});
    let (identities, boxes): (Value, Value) = client.get_pair(transport::SUBMISSION, &client.account,
        ("Identity/get", &args), ("Mailbox/get", &args)).await
        .context("The server would not list sending identities or mailboxes. Check that the account may send mail")?;
    // The mailbox role parser borrows its string from the response.
    let identities = IdentityGetResponse::deserialize(&identities)?.take_list();
    let boxes = MailboxGetResponse::deserialize(&boxes)?.take_list();
    let identity = identities.iter().find(|i| {
        i.email().is_some_and(|e| {
            let e = e.to_ascii_lowercase();
            e == from || e.strip_prefix('*').is_some_and(|dom| from.ends_with(dom))
        })
    });
    let identity_id = match identity.and_then(|i| i.id()) {
        Some(id) => id.to_string(),
        None => {
            let action = || format!("The server has no sending identity for {from}. Add this address as a sending identity at your provider, or send from another address");
            let mut r = client.request(Method::SetIdentity, SetRequest::<Identity<Set>>::new);
            r.args.create_with_id("me").name(&from).email(&from);
            let cid = "me".to_string();
            r.send_single::<jmap_client::core::response::IdentitySetResponse>()
                .await
                .and_then(|mut resp| resp.created(&cid))
                .with_context(action)?
                .id()
                .map(str::to_string)
                .ok_or_else(|| config_refusal(action()))?
        }
    };
    let drafts = boxes
        .iter()
        .find(|m| m.role() == Role::Drafts)
        .or(boxes.first())
        .and_then(|m| m.id())
        .ok_or_else(|| config_refusal("The server has no mailbox to stage the message in. Create a Drafts mailbox at your provider".into()))?
        .to_string();
    let email_id = import(client, built.message.clone(), &drafts, &["$draft", "$seen"], None)
        .await
        .context("The server would not take the message to send it. Check its size and the account's permissions")?;
    Ok((identity_id, email_id))
}

#[cfg(test)]
mod recovery_tests;

#[cfg(test)]
mod submission_tests {
    use super::*;
    use jmap_client::Error as E;

    fn closed_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn jmap_session_may_use_regional_https_servers_but_cannot_downgrade() {
        let base = server_url("https://api.example.org").unwrap();
        check_endpoint(&base, "https://regional.example.org/d/{accountId}/{blobId}").unwrap();
        assert!(check_endpoint(&base, "http://api.example.org/api").is_err());
        assert!(check_endpoint(&base, "http://localhost/events").is_err());
        let local = server_url("http://[::1]:1234").unwrap();
        check_endpoint(&local, "http://[::1]:1234/u/{accountId}").unwrap();
        assert!(check_endpoint(&local, "http://[::1]:1235/u").is_err());
    }

    #[tokio::test]
    async fn discovery_and_downloads_refuse_http_redirect_to_another_port() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let target = std::net::TcpListener::bind("127.0.0.1:0")?;
        target.set_nonblocking(true)?;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = server.local_addr()?.port();
        let response = format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/api\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", target.local_addr()?);
        let task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = server.accept().await?;
                let n = sock.read(&mut [0; 4096]).await?;
                assert!(n > 0, "client closed before sending a request");
                sock.write_all(response.as_bytes()).await?;
            }
            std::io::Result::Ok(())
        });
        let acct = account(port);
        let connect = session_with_credentials(&acct, Credentials::bearer("test"));
        let err = tokio::time::timeout(Duration::from_secs(5), connect).await?.err().unwrap();
        assert!(matches!(err.downcast_ref::<E>(), Some(E::Transport(e)) if e.is_redirect()), "{err:#}");
        let dl = Downloader::http_client("http://127.0.0.1", Default::default(), Duration::from_secs(5))?;
        let err = dl.get(format!("http://127.0.0.1:{port}/file")).send().await.unwrap_err();
        assert!(err.is_redirect(), "{err}");
        task.await??;
        assert_eq!(target.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        Ok(())
    }

    #[tokio::test]
    async fn submission_refusals_are_not_sent_and_lost_answers_are_uncertain() {
        let http = |t: u64| reqwest::Client::builder().no_proxy().timeout(Duration::from_millis(t)).build().unwrap();
        let refused = http(5000).get(format!("http://127.0.0.1:{}/", closed_port())).send().await.unwrap_err();
        assert!(submission_not_sent(&E::Transport(refused)));
        // Loss of the response leaves submission status uncertain.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let silent = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let lost = http(300).post(url).body("{}").send().await.unwrap_err();
        assert!(lost.is_timeout() && !lost.is_connect());
        assert!(!submission_not_sent(&E::Transport(lost)));
        silent.abort();
        for (status, unsent) in [
            ("401 Unauthorized", true),
            ("403 Forbidden", true),
            ("429 Too Many Requests", true),
            ("500 Internal Server Error", true),
            ("503 Service Unavailable", true),
            ("502 Bad Gateway", false),
            ("504 Gateway Timeout", false),
        ] {
            assert_eq!(submission_not_sent(&E::Server(status.into())), unsent, "{status}");
        }
        let problem: jmap_client::core::error::ProblemDetails =
            serde_json::from_str(r#"{"type":"urn:ietf:params:jmap:error:limit","status":400}"#).unwrap();
        assert!(submission_not_sent(&E::Problem(Box::new(problem))));
        let method: jmap_client::core::error::MethodError = serde_json::from_str(r#"{"type":"forbidden"}"#).unwrap();
        assert!(submission_not_sent(&E::Method(method)));
        let set: jmap_client::core::set::SetError<String> = serde_json::from_str(r#"{"type":"forbidden"}"#).unwrap();
        assert!(submission_not_sent(&E::Set(set)));
        // Permanent refusals need user review. Transient failures remain eligible for retry.
        for (status, permanent) in [("400 Bad Request", true), ("413 Payload Too Large", true), ("401 Unauthorized", false), ("429 Too Many Requests", false), ("503 Service Unavailable", false)] {
            assert_eq!(submission_refused(&E::Server(status.into())), permanent, "{status}");
        }
        for (kind, permanent) in [("forbidden", true), ("serverUnavailable", false), ("serverFail", false)] {
            let m: jmap_client::core::error::MethodError = serde_json::from_str(&format!(r#"{{"type":"{kind}"}}"#)).unwrap();
            assert_eq!(submission_refused(&E::Method(m)), permanent, "{kind}");
        }
        for (kind, permanent) in [("forbiddenToSend", true), ("rateLimit", false)] {
            let s: jmap_client::core::set::SetError<String> = serde_json::from_str(&format!(r#"{{"type":"{kind}"}}"#)).unwrap();
            assert_eq!(submission_refused(&E::Set(s)), permanent, "{kind}");
        }
        // An incomplete or unreadable response leaves acceptance unknown.
        assert!(!submission_not_sent(&E::Parse(serde_json::from_str::<u8>("x").unwrap_err())));
        assert!(!submission_not_sent(&E::Internal("Id send not found.".into())));
    }

    fn account(port: u16) -> Account {
        let cfg: crate::config::Config = toml::from_str(&format!(
            r#"
            [[account]]
            name = "a"
            [[account.identity]]
            address = "me@example.org"
            [account.jmap]
            url = "http://127.0.0.1:{port}"
            user = "a"
            [account.auth]
            method = "password"
            password = "p"
            "#
        ))
        .unwrap();
        cfg.accounts[0].clone()
    }

    #[tokio::test]
    async fn submit_without_connection_or_sign_in_is_not_sent() {
        let paths = Paths { config_file: "/nonexistent".into(), data_dir: std::env::temp_dir() };
        let cfg: crate::config::Config = toml::from_str(
            "[[account]]\nname=\"a\"\n[[account.identity]]\naddress=\"me@example.org\"\n[account.imap]\nhost=\"x\"\nuser=\"a\"\n[account.auth]\nmethod=\"password\"\npassword=\"p\"\n",
        )
        .unwrap();
        let mut d = crate::compose::Draft::new(&cfg, "a").unwrap();
        d.to = crate::compose::parse_addrs("you@example.org");
        let built = d.build().unwrap();
        let e = submit(&account(closed_port()), &paths, &built).await.unwrap_err();
        assert!(crate::send::not_sent(&e), "{e:#}");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            }
        });
        let e = submit(&account(port), &paths, &built).await.unwrap_err();
        assert!(crate::send::not_sent(&e), "{e:#}");
    }
    /// Serve a loopback JMAP session and dispatch its method calls to the test.
    async fn fake_jmap(answer: impl FnMut(&str, &Value) -> std::result::Result<Value, &'static str> + Send + 'static) -> u16 {
        mock_server(answer, |_, _| {}).await
    }

    async fn mock_server(
        mut answer: impl FnMut(&str, &Value) -> std::result::Result<Value, &'static str> + Send + 'static,
        mut edit: impl FnMut(&str, &mut Value) + Send + 'static,
    ) -> u16 {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            'requests: while let Ok((sock, _)) = listener.accept().await {
                let mut sock = BufReader::new(sock);
                let (mut head, mut line) = (String::new(), String::new());
                while sock.read_line(&mut line).await.unwrap_or(0) > 2 {
                    head.push_str(&line);
                    line.clear();
                }
                let len = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                    .unwrap_or(0);
                let mut body = vec![0; len];
                sock.read_exact(&mut body).await.unwrap();
                if head.starts_with("GET /d/") {
                    let path = head.split_whitespace().nth(1).unwrap();
                    let (status, bytes) = match answer("Blob/get", &json!(path.trim_start_matches("/d/"))) {
                        Ok(v) => ("200 OK", v.as_str().unwrap().to_owned()),
                        Err(status) => (status, String::new()),
                    };
                    let http = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bytes}", bytes.len());
                    let _ = sock.get_mut().write_all(http.as_bytes()).await;
                    continue;
                }
                if head.starts_with("GET /e ") {
                    let bytes = match answer("EventSource", &Value::Null) {
                        Ok(bytes) => bytes,
                        Err(status) => {
                            let reply = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            let _ = sock.get_mut().write_all(reply.as_bytes()).await;
                            continue;
                        }
                    };
                    if let Some(count) = bytes.as_u64() {
                        tokio::spawn(async move {
                            let s = sock.get_mut();
                            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await;
                            for _ in 0..count {
                                tokio::time::sleep(Duration::from_secs(PING)).await;
                                if s.write_all(b": ping\n\n").await.is_err() { return; }
                            }
                            std::future::pending::<()>().await;
                        });
                        continue;
                    }
                    // Intentionally terminate the stream before the declared length.
                    let http = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 9999\r\nConnection: close\r\n\r\n{}", bytes.as_str().unwrap());
                    let _ = sock.get_mut().write_all(http.as_bytes()).await;
                    continue;
                }
                // Exercise Fastmail-style discovery, including authentication
                // on the same-origin session request.
                if head.starts_with("GET /.well-known/jmap ") {
                    let _ = sock.get_mut().write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: /jmap/session\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ).await;
                    continue;
                }
                let mut reply = if head.starts_with("POST /u ") {
                    assert!(head.to_ascii_lowercase().contains("content-type: application/octet-stream"));
                    match answer("Upload", &json!(body.len())) {
                        Ok(value) => value,
                        Err("drop connection") => continue,
                        Err(error) => panic!("{error}"),
                    }
                } else if head.starts_with("GET /jmap/session ") {
                    assert!(head.lines().any(|line| line.to_ascii_lowercase().starts_with("authorization: ")));
                    let core = serde_json::json!({"maxSizeUpload": 50_000_000, "maxConcurrentUpload": 4, "maxSizeRequest": 10_000_000,
                        "maxConcurrentRequests": 4, "maxCallsInRequest": 16, "maxObjectsInGet": 500, "maxObjectsInSet": 500, "collationAlgorithms": []});
                    let url = format!("http://127.0.0.1:{port}");
                    serde_json::json!({
                        "capabilities": {"urn:ietf:params:jmap:core": core, "urn:ietf:params:jmap:mail": {}, "urn:ietf:params:jmap:submission": {}},
                        "accounts": {"a": {"name": "a", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {"urn:ietf:params:jmap:mail": {}, "urn:ietf:params:jmap:submission": {}}}},
                        "primaryAccounts": {"urn:ietf:params:jmap:mail": "a", "urn:ietf:params:jmap:submission": "a"},
                        "username": "a", "apiUrl": format!("{url}/api"), "downloadUrl": format!("{url}/d/{{blobId}}"),
                        "uploadUrl": format!("{url}/u"), "eventSourceUrl": format!("{url}/e"), "state": "s"
                    })
                } else {
                    let call: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let mut responses = vec![];
                    for invocation in call["methodCalls"].as_array().unwrap() {
                        let method = invocation[0].as_str().unwrap();
                        let id = &invocation[2];
                        responses.push(match answer(method, &invocation[1]) {
                            Ok(args) => json!([method, args, id]),
                            Err("drop connection") => continue 'requests,
                            Err(status @ ("401 Unauthorized" | "503 Service Unavailable")) => {
                                let http = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                                let _ = sock.get_mut().write_all(http.as_bytes()).await;
                                continue 'requests;
                            }
                            Err(kind) => json!(["error", {"type": kind}, id]),
                        });
                    }
                    json!({"methodResponses": responses, "sessionState": "s"})
                };
                edit(head.split_whitespace().nth(1).unwrap(), &mut reply);
                let reply = reply.to_string();
                let http = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
                let _ = sock.get_mut().write_all(http.as_bytes()).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn lost_submission_response_never_replays_the_upload_or_send() -> Result<()> {
        let (_dir, ctx, _, _, _, _) = crate::sync::maildir_tests::fixture();
        let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let port = fake_jmap(move |method, args| {
            tx.send(method.to_owned()).unwrap();
            let list = |item: Value| json!({"accountId":"a","state":"s","list":[item],"notFound":[]});
            match method {
                "Identity/get" => Ok(list(json!({"id":"me","email":"me@example.org"}))),
                "Mailbox/get" => Ok(list(json!({"id":"d","name":"Drafts","role":"drafts"}))),
                "Upload" => Ok(json!({"accountId":"a","blobId":"blob","type":"message/rfc822","size":args})),
                "Email/import" => {
                    let id = args["emails"].as_object().unwrap().keys().next().unwrap();
                    Ok(json!({"accountId":"a","newState":"n","created":{(id):{"id":"draft"}}}))
                }
                "EmailSubmission/set" => Err("drop connection"),
                "Email/set" => Ok(json!({"accountId":"a","newState":"s","destroyed":["draft"]})),
                _ => panic!("unexpected {method}"),
            }
        }).await;
        let mut cfg: crate::config::Config = toml::from_str("")?;
        cfg.accounts.push(account(port));
        let mut draft = crate::compose::Draft::new(&cfg, "a")?;
        draft.to = crate::compose::parse_addrs("you@example.org");
        let err = submit(&cfg.accounts[0], &ctx.paths, &draft.build()?).await.unwrap_err();
        assert!(!crate::send::not_sent(&err), "{err:#}");
        let methods = std::iter::from_fn(|| calls.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(methods, ["Identity/get", "Mailbox/get", "Upload", "Email/import", "EmailSubmission/set", "Email/set"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn jmap_upload_uses_progress_deadlines() -> Result<()> {
        let port = fake_jmap(|method, _| panic!("unexpected {method}")).await;
        let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
        crate::sync::transfer::tests::check_upload(async |url, bytes| {
            client.mock_transfer("uploadUrl", &url, 1);
            assert_eq!(client.upload(bytes).await?.take_blob_id(), "blob");
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn interrupted_upload_is_retried_only_by_the_caller() -> Result<()> {
        let (tx, mut calls) = tokio::sync::mpsc::unbounded_channel();
        let mut disconnect = true;
        let port = fake_jmap(move |method, length| {
            assert_eq!(method, "Upload");
            tx.send(length.as_u64().unwrap()).unwrap();
            if std::mem::take(&mut disconnect) { return Err("drop connection"); }
            Ok(json!({"accountId":"a","blobId":"blob","type":"message/rfc822","size":length}))
        }).await;
        let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
        let raw = vec![b'x'; 256 * 1024 + 3];
        assert!(client.upload(raw.clone()).await.is_err());
        assert_eq!(calls.try_recv()?, raw.len() as u64);
        assert!(calls.try_recv().is_err());
        assert_eq!(client.upload(raw.clone()).await?.take_blob_id(), "blob");
        assert_eq!(calls.try_recv()?, raw.len() as u64);
        Ok(())
    }

    #[tokio::test]
    async fn session_change_refreshes_once_before_next_use_without_replaying_writes() -> Result<()> {
        let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let mut changed = false;
        let port = mock_server(|method, args| match method {
            "Email/set" => Ok(json!({"accountId":"a","updated":{"msg":null}})),
            "Email/get" => Ok(json!({"accountId":"a","state":"e","list":[],"notFound":[]})),
            "Blob/get" => Ok(args.clone()),
            _ => panic!("unexpected {method}"),
        }, move |path, reply| {
            tx.send(path.to_string()).unwrap();
            if path == "/jmap/session" {
                if changed {
                    reply["state"] = json!("next");
                    reply["apiUrl"] = json!(reply["apiUrl"].as_str().unwrap().replace("/api", "/other"));
                    reply["downloadUrl"] = json!(reply["downloadUrl"].as_str().unwrap().replace("/d/", "/d/new/"));
                    reply["capabilities"]["urn:ietf:params:jmap:core"]["maxConcurrentRequests"] = json!(1);
                }
            } else {
                changed = true;
                reply["sessionState"] = json!("next");
            }
        }).await;
        let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
        let dl = Downloader::new(&client)?;
        let api = collections::CollectionApi::from_session(&account(port), &client, transport::MAIL)?;
        let updated = api.call("Email/set", json!({"update":{"msg":{"keywords/$seen":true}}})).await?;
        assert!(updated["updated"].get("msg").is_some());
        let (blob, page) = tokio::join!(dl.get("b"), client.get_page(&[], &[Property::Id]));
        assert_eq!(blob?, b"new/b");
        assert_eq!(page?.state(), "e");
        assert_eq!(dl.parallel(), 1);
        api.call("Email/get", json!({"ids":[]})).await?;
        let paths: Vec<_> = std::iter::from_fn(|| requests.try_recv().ok()).collect();
        assert_eq!(paths, ["/jmap/session", "/api", "/jmap/session", "/other", "/other"]);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_replacement_session_blocks_the_next_request() -> Result<()> {
        for changed_account in [false, true] {
            let mut changed = false;
            let port = mock_server(|_, _| Ok(json!({"accountId":"a"})), move |path, reply| {
                if path != "/jmap/session" {
                    assert!(!changed, "request was sent after invalid session");
                    reply["sessionState"] = json!("new");
                    changed = true;
                } else if changed {
                    if changed_account {
                        reply["primaryAccounts"][transport::MAIL] = json!("other");
                    } else {
                        reply["uploadUrl"] = json!("http://remote.example.org/upload");
                    }
                }
            }).await;
            let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
            let api = collections::CollectionApi::from_session(&account(port), &client, transport::MAIL)?;
            api.call("Email/set", json!({"destroy":["id"]})).await?;
            let error = api.call("Email/get", json!({"ids":[]})).await.unwrap_err();
            assert!(matches!(error.downcast_ref::<E>(), Some(E::Internal(_))), "{error:#}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn mail_pages_obey_batch_limits_and_match_response_ids() -> Result<()> {
        for (max_calls, bytes, expected) in [(2, 10000, vec![2,1]), (1, 10000, vec![1,1,1]), (2, 200, vec![1,1,1])] {
            let (tx, mut sizes) = tokio::sync::mpsc::unbounded_channel();
            let port = mock_server(|method, args| {
                assert_eq!(method, "Email/get");
                let list: Vec<_> = args["ids"].as_array().unwrap().iter().map(|id| json!({"id":id})).collect();
                assert!(list.len() <= 2);
                Ok(json!({"accountId":"a","state":"s","list":list,"notFound":[]}))
            }, move |path, reply| {
                if path == "/jmap/session" {
                    let core = &mut reply["capabilities"]["urn:ietf:params:jmap:core"];
                    core["maxCallsInRequest"] = json!(max_calls);
                    core["maxSizeRequest"] = json!(bytes);
                    core["maxObjectsInGet"] = json!(2);
                } else {
                    let calls = reply["methodResponses"].as_array_mut().unwrap();
                    tx.send(calls.len()).unwrap();
                    calls.reverse();
                }
            }).await;
            let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
            let ids: Vec<_> = (0..5).map(|n| n.to_string()).collect();
            let emails = get_emails(&client, &ids, &[Property::Id]).await?;
            assert_eq!(emails.iter().map(|e| e.id().unwrap()).collect::<Vec<_>>(), ids);
            assert_eq!(std::iter::from_fn(|| sizes.try_recv().ok()).collect::<Vec<_>>(), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn bad_or_failed_batch_members_never_replay_as_single_reads() -> Result<()> {
        for malformed in [false, true] {
            let (tx, mut sizes) = tokio::sync::mpsc::unbounded_channel();
            let port = mock_server(move |method, _| {
                if method == "Mailbox/get" && !malformed { return Err("forbidden"); }
                Ok(json!({"accountId":"a"}))
            }, move |path, reply| {
                if path == "/api" {
                    tx.send(reply["methodResponses"].as_array().unwrap().len()).unwrap();
                    if malformed { reply["methodResponses"][1][2] = json!("s0"); }
                }
            }).await;
            let client = session_with_credentials(&account(port), Credentials::bearer("test")).await?;
            let api = collections::CollectionApi::from_session(&account(port), &client, transport::MAIL)?;
            let error = api.list_and_state("Mailbox/get", "Email/get").await.unwrap_err();
            assert!(matches!((malformed, error.downcast_ref::<E>()), (true, Some(E::Internal(_))) | (false, Some(E::Method(_)))));
            assert_eq!(sizes.try_recv()?, 2);
            assert!(sizes.try_recv().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn metadata_retries_the_same_read_and_preserves_auth_errors() -> Result<()> {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let port = fake_jmap(move |method, args| {
            assert_eq!(method, "Email/get");
            assert_eq!(args["ids"], json!(["test-id"]));
            match counter.fetch_add(1, Ordering::SeqCst) {
                0 => Err("drop connection"),
                1 => Ok(json!({"accountId":"a","state":"s","list":[{"id":"test-id","blobId":"b"}],"notFound":[]})),
                _ => Err("401 Unauthorized"),
            }
        }).await;
        let (_dir, ctx, ..) = crate::sync::maildir_tests::fixture();
        let client = connect(&account(port), &ctx.paths).await?;
        let props = [Property::Id, Property::BlobId];
        let email = email_one(&client, "test-id", &props).await?.unwrap();
        assert_eq!(email.blob_id(), Some("b"));
        let denied = email_one(&client, "test-id", &props).await.unwrap_err();
        assert!(unauthorized(&denied));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[tokio::test]
    async fn partial_download_retries_body_structure_lookup() -> Result<()> {
        let mut first = true;
        let port = fake_jmap(move |method, args| {
            assert_eq!(method, "Email/get");
            assert!(args["properties"].as_array().unwrap().contains(&json!("bodyStructure")));
            if std::mem::take(&mut first) {
                return Err("503 Service Unavailable");
            }
            Ok(json!({"accountId":"a","list":[{"id":"test-id","blobId":"b"}]}))
        }).await;
        let (_dir, ctx, ..) = crate::sync::maildir_tests::fixture();
        let client = connect(&account(port), &ctx.paths).await?;
        let dl = Downloader::new(&client)?;
        let whole = without_attachments(
            &client, &dl, &["test-id".into()], &HashMap::from([("test-id".into(), 42)]), 0,
            |_, _, _| panic!("missing body structure must fall back to a whole message"),
        ).await?;
        assert_eq!(whole, vec![(42, "b".into())]);
        Ok(())
    }

    #[tokio::test]
    async fn metadata_stops_after_three_failures_and_reports_a_private_reason() {
        let url = format!("http://127.0.0.1:{}/private?token=secret", closed_port());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut attempts = 0;
        let result = metadata::read("Email/get", || {
            attempts += 1;
            let request = http.get(&url);
            async move { Ok(request.send().await?) }
        }).await;
        assert_eq!(attempts, 3);
        let message = format!("{:#}", result.unwrap_err());
        assert!(message.contains("Email/get") && message.contains("connection refused"), "{message}");
        assert!(message.contains("[request ") && !message.contains("127.0.0.1") && !message.contains("secret"));
    }

    #[tokio::test]
    async fn disconnect_cancels_metadata_backoff() {
        let network = crate::sync::network::Network::new(true);
        let mut calls = 0;
        {
            let request = network.read(metadata::read::<(), _>("Email/get", || {
                calls += 1;
                std::future::ready(Err(E::Server("503 Service Unavailable".into())))
            }));
            tokio::pin!(request);
            assert!(futures::poll!(&mut request).is_pending());
            network.set_online(false);
            assert!(request.await.unwrap_err().is::<crate::sync::network::NetworkChanged>());
        }
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn scheduled_check_renews_once_and_surfaces_persistent_unauthorized() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for persistent in [false, true] {
            let (_dir, mut ctx, _store, _, _, _) = crate::sync::maildir_tests::fixture();
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let port = fake_jmap(move |method, _| match method {
                "Mailbox/get" => {
                    if seen.fetch_add(1, Ordering::Relaxed) == 0 || persistent {
                        return Err("401 Unauthorized");
                    }
                    Ok(json!({"accountId":"a","state":"s","list":[],"notFound":[]}))
                }
                "Email/get" => Ok(json!({"accountId":"a","state":"s","list":[],"notFound":[]})),
                _ => panic!("unexpected method {method}"),
            }).await;
            ctx.acct = account(port);
            let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut connection = ctx.network.subscribe();
            let result = run_syncer(&ctx, &mut rx, true, &mut 0, &mut connection).await;
            assert_eq!(calls.load(Ordering::Relaxed), 2);
            if persistent {
                assert!(unauthorized(&result.unwrap_err()));
            } else {
                result?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn renewal_preserves_progress_and_successful_in_flight_bodies() -> Result<()> {
        let (_dir, mut ctx, mut store, inbox, _, events) = crate::sync::maildir_tests::fixture();
        let port = fake_jmap(|method, _| panic!("unexpected method {method}")).await;
        ctx.acct = account(port);
        let mut remote = JmapRemote::connect(&ctx.acct, &ctx.paths).await?;
        let headers: Vec<_> = (1..=3).map(|uid| store::parse_header(uid, b"Subject: test\r\n\r\n", None, 8, 0)).collect();
        store.insert_headers(inbox, &headers)?;
        let mut queue = Backfill::default();
        queue.progress.begin(&ctx, &store, inbox, "INBOX", 3, BODY_BATCH)?;
        let body = |uid, result| DownloadedBody {
            target: store.capture(store.ids_for_uids(inbox, &[uid]).unwrap()[0], IdentityKind::Imap).unwrap().unwrap(), blob: uid.to_string(), result
        };
        let first = body(1, Ok(b"first".to_vec()));
        let second = body(2, Ok(b"second".to_vec()));
        let rejected = body(3, Err(E::Server("401 Unauthorized".into()).into()));
        let retry = body(3, Ok(b"third".to_vec()));
        queue.save(&ctx, &mut store, inbox, "INBOX", first, false)?;
        queue.ready.commit(&ctx, &store, inbox, "INBOX", &mut queue.progress)?;
        for download in [second, rejected] {
            queue.active.insert(download.target.id);
            queue.downloads.spawn(async move { download });
        }
        remote.renew(&ctx, &mut queue).await?;
        while !queue.active.is_empty() {
            queue.finish_one(&ctx, &mut store, inbox, "INBOX").await?;
        }
        queue.ready.commit(&ctx, &store, inbox, "INBOX", &mut queue.progress)?;
        assert_eq!(store.missing_bodies(inbox, None, 8, 3)?, [(3, 8)]);
        queue.progress.begin(&ctx, &store, inbox, "INBOX", 1, BODY_BATCH)?;
        queue.save(&ctx, &mut store, inbox, "INBOX", retry, false)?;
        queue.ready.commit(&ctx, &store, inbox, "INBOX", &mut queue.progress)?;
        assert!(events.try_iter().any(|e| matches!(e, Event::Status(s) if s.contains("3 of 3 messages processed"))));
        Ok(())
    }

    #[tokio::test]
    async fn empty_push_reconnects_and_rechecks_but_repeated_errors_surface() -> Result<()> {
        let (_dir, mut ctx, _store, _, _, _) = crate::sync::maildir_tests::fixture();
        ctx.acct = account(fake_jmap(|method, _| {
            assert_eq!(method, "EventSource");
            Ok(json!("event: close\ndata: {}\n\n"))
        }).await);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut connected = false;
        run_pusher(&ctx, &tx, &mut 0, &mut connected, PUSH_IDLE).await?;
        assert!(rx.try_recv().is_err());
        let error = run_pusher(&ctx, &tx, &mut 1, &mut connected, PUSH_IDLE).await.unwrap_err();
        assert!(matches!(error.downcast_ref::<E>(), Some(E::Parse(_))));
        assert_eq!(rx.try_recv()?, Kick::All);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn push_reconnects_are_bounded_during_delayed_recovery() -> Result<()> {
        let (_dir, mut ctx, _store, _, _, _events) = crate::sync::maildir_tests::fixture();
        let (seen, mut attempts) = tokio::sync::mpsc::unbounded_channel();
        let start = Instant::now();
        let port = fake_jmap(move |method, _| {
            assert_eq!(method, "EventSource");
            let elapsed = start.elapsed().as_secs();
            seen.send(elapsed).unwrap();
            match elapsed {
                0 => Ok(json!(": heartbeat\n\n")), // break a previously working stream
                1..600 => Err("503 Unavailable"),
                _ => Ok(json!(0)),
            }
        }).await;
        ctx.acct = account(port);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(pusher(ctx, tx));
        assert_eq!(tokio::time::timeout(Duration::from_secs(1000), rx.recv()).await?, Some(Kick::All));
        for expected in [0, 2, 32, 92, 212, 452, 932] {
            assert_eq!(attempts.try_recv()?, expected);
        }
        assert!(attempts.try_recv().is_err() && rx.try_recv().is_err());
        drop(rx);
        worker.await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeats_extend_push_deadline_and_silence_forces_catchup() -> Result<()> {
        let (_dir, mut ctx, _store, _, _, _events) = crate::sync::maildir_tests::fixture();
        ctx.acct = account(
            fake_jmap(|method, _| {
                assert_eq!(method, "EventSource");
                Ok(json!(10))
            })
            .await,
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut connected = false;
        let start = Instant::now();
        tokio::time::timeout(PUSH_IDLE * 6, run_pusher(&ctx, &tx, &mut 0, &mut connected, PUSH_IDLE)).await??;
        assert_eq!(start.elapsed().as_secs(), 10 * PING + PUSH_IDLE.as_secs());
        assert!(rx.try_recv().is_err());
        // Reconnect after backoff was reset, without any new state event.
        ctx.acct = account(fake_jmap(|_, _| Ok(json!(0))).await);
        tokio::time::timeout(PUSH_IDLE * 2, run_pusher(&ctx, &tx, &mut 0, &mut connected, PUSH_IDLE)).await??;
        assert_eq!(rx.try_recv()?, Kick::All);
        assert!(rx.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_push_catches_up_after_reconnecting_without_a_new_event() -> Result<()> {
        let (_dir, mut ctx, _store, _, _, events) = crate::sync::maildir_tests::fixture();
        let port = fake_jmap(|method, _| {
            assert_eq!(method, "EventSource");
            Ok(json!(": heartbeat\n\n"))
        }).await;
        ctx.acct = account(port);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = tokio::spawn(pusher(ctx, tx));
        assert_eq!(tokio::time::timeout(Duration::from_secs(6), rx.recv()).await?, Some(Kick::All));
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), worker).await??;
        assert!(!events.try_iter().any(|ev| matches!(ev, Event::Error(_) | Event::Status(_))));
        Ok(())
    }

    #[tokio::test]
    async fn blob_timeout_resets_on_progress_and_reports_stalled_transfers() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let idle = Duration::from_millis(600);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let mock = fake_jmap(|_, _| unreachable!()).await;
        let client = session_with_credentials(&account(mock), Credentials::bearer("test")).await?;
        client.mock_transfer("downloadUrl", &format!("http://127.0.0.1:{port}/{{blobId}}"), 1);
        let dl = Downloader {
            http: Downloader::http_client("http://127.0.0.1", Default::default(), idle)?,
            client: Arc::new(client),
        };
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut request = String::new();
                    BufReader::new(&mut socket).read_line(&mut request).await.unwrap();
                    if request.starts_with("GET /slow ") {
                        socket
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\n")
                            .await
                            .unwrap();
                        for _ in 0..8 {
                            sleep(idle / 5).await;
                            socket.write_all(b"x").await.unwrap();
                        }
                    } else if request.starts_with("GET /stalled ") {
                        socket
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nabc")
                            .await
                            .unwrap();
                        // Keep the connection open until the client's read timer fires.
                        sleep(idle * 2).await;
                    } else {
                        assert!(request.starts_with("GET /headers "));
                        sleep(idle * 2).await;
                    }
                });
            }
        });

        assert_eq!(dl.get("slow").await?, b"xxxxxxxx");
        let stalled = dl.get("stalled").await.unwrap_err();
        assert!(crate::sync::network::interrupted(&stalled), "{stalled:#}");
        let progress = stalled.to_string();
        assert!(progress.contains("3 of 8 bytes"), "{progress}");
        let seconds: f64 = progress
            .split(", ")
            .nth(1)
            .unwrap()
            .split_once("s since last body data")
            .unwrap()
            .0
            .parse()?;
        assert!(seconds >= idle.as_secs_f64(), "{progress}");
        let headers = dl.get("headers").await.unwrap_err();
        assert!(crate::sync::network::interrupted(&headers), "{headers:#}");
        assert!(
            headers.to_string().contains("0 body bytes received"),
            "{headers:#}"
        );
        server.await?;
        Ok(())
    }

    #[tokio::test]
    async fn slow_download_allows_another_page_and_survives_a_push() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::time::timeout;
        let (_dir, mut ctx, mut store, inbox, _, _events) = crate::sync::maildir_tests::fixture();
        let port = fake_jmap(|method, args| {
            assert_eq!(method, "Email/get");
            let list: Vec<_> = args["ids"].as_array().unwrap().iter()
                .map(|id| json!({"id":id,"blobId":id})).collect();
            Ok(json!({"accountId":"a","state":"s","list":list,"notFound":[]}))
        }).await;
        ctx.acct = account(port);
        ctx.acct.sync.bodies = Window::All;
        let client = connect(&ctx.acct, &ctx.paths).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        client.mock_transfer("downloadUrl", &format!("http://{}/{{blobId}}", listener.local_addr()?), 2);
        let dl = Downloader::new(&client)?;
        let (kick, mut kicks) = tokio::sync::mpsc::unbounded_channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut slow = None;
            let mut requests = HashSet::new();
            while requests.len() < BODY_BATCH + 1 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = String::new();
                BufReader::new(&mut socket).read_line(&mut request).await.unwrap();
                let path = request.split_whitespace().nth(1).unwrap().to_owned();
                assert!(requests.insert(path.clone()), "duplicate request for {path}");
                if path == "/0" {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nabc").await.unwrap();
                    slow = Some(socket);
                } else {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfast").await.unwrap();
                }
            }
            kick.send(Kick::Local).unwrap();
            kick.send(Kick::All).unwrap();
            released.await.unwrap();
            slow.unwrap().write_all(b"defgh").await.unwrap();
        });
        let mut headers = Vec::new();
        for index in 0..=BODY_BATCH {
            let uid = store.uid_for(inbox, &index.to_string())?;
            let time = (BODY_BATCH - index) as i64;
            headers.push(store::parse_header(uid, b"Subject: test\r\n\r\n", Some(time), 8, 0));
        }
        store.insert_headers(inbox, &headers)?;
        let mut queue = Backfill::default();
        let limit = Duration::from_secs(15);
        let first = fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue);
        assert_eq!(timeout(limit, first).await??, BODY_BATCH);
        assert_eq!(queue.active.len(), 1);
        let deadline = Instant::now() + limit;
        let mut local = false;
        tokio::select! {
            wake = wait_for_check(&mut kicks, &mut local, deadline, deadline) => assert!(wake),
            result = fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue) =>
                panic!("stalled transfer finished before release: {result:?}"),
        }
        assert!(local);
        assert!(Instant::now() < deadline, "the last page waited on the slow message");
        release.send(()).unwrap();
        timeout(limit, fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue)).await??;
        server.await?;
        assert!(queue.active.is_empty());
        assert_eq!(store.pending_body_count(inbox, None, 8)?, 0);
        let slow = store.ids_for_uids(inbox, &[headers[0].uid])?[0];
        assert_eq!(store.load_body(slow)?.unwrap(), b"abcdefgh");
        Ok(())
    }

    #[test]
    fn late_download_cannot_replace_an_interactive_fetch_or_reused_uid() -> Result<()> {
        let (_dir, ctx, mut store, inbox, _, _events) = crate::sync::maildir_tests::fixture();
        let header = || store::parse_header(1, b"Subject: test\r\n\r\n", None, 8, 0);
        store.insert_headers(inbox, &[header()])?;
        let message = store.ids_for_uids(inbox, &[1])?[0];
        let target = store.capture(message, IdentityKind::Imap)?.unwrap();
        let late = || DownloadedBody { target: target.clone(), blob: "old".into(), result: Ok(b"old".to_vec()) };
        let mut queue = Backfill::default();
        store.store_body(inbox, 1, b"complete")?;
        queue.save(&ctx, &mut store, inbox, "INBOX", late(), true)?;
        assert_eq!(store.load_body(message)?.unwrap(), b"complete");
        store.delete_uids(inbox, &[1])?;
        store.insert_headers(inbox, &[header()])?;
        assert_eq!(crate::sync::body_batch::record_failure(&store, &target)?, None);
        queue.save(&ctx, &mut store, inbox, "INBOX", late(), false)?;
        queue.ready.commit(&ctx, &store, inbox, "INBOX", &mut queue.progress)?;
        assert_eq!(store.missing_bodies(inbox, None, 8, 1)?, [(1, 8)]);
        Ok(())
    }

    #[tokio::test]
    async fn full_retention_replaces_a_partial_message_in_place() -> Result<()> {
        let (_dir, mut ctx, mut store, inbox, _, _events) = crate::sync::maildir_tests::fixture();
        let port = fake_jmap(|method, _| match method {
            "Email/get" => Ok(json!({"accountId":"a","state":"s","list":[{"id":"one","blobId":"whole"}],"notFound":[]})),
            "Blob/get" => Ok(json!("Subject: cached\r\n\r\nwhole message")),
            _ => Err("unknownMethod"),
        }).await;
        ctx.acct = account(port);
        ctx.acct.sync.bodies = Window::All;
        ctx.acct.sync.attachments = crate::config::Attachments::All;
        store.set_folder_remote(inbox, "inbox")?;
        let uid = store.uid_for(inbox, "one")?;
        store.insert_headers(inbox, &[store::parse_header(uid, b"Subject: cached\r\n\r\n", None, 42, 0)])?;
        store.store_partial(inbox, uid, b"Subject: cached\r\n\r\npartial")?;
        let message = store.ids_for_uids(inbox, &[uid])?[0];
        let client = connect(&ctx.acct, &ctx.paths).await?;
        let dl = Downloader::new(&client)?;
        let mut queue = Backfill::default();
        assert_eq!(fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?, 1);
        assert!(store.load_complete_body(message)?.unwrap().ends_with(b"whole message"));
        assert_eq!(crate::maildir::list(&store.dir(inbox)?)?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn failed_blob_is_deferred_individually_and_can_be_opened_immediately() -> Result<()> {
        use std::sync::{Arc, Mutex};
        let (_dir, mut ctx, mut store, inbox, _, events) = crate::sync::maildir_tests::fixture();
        let mut queue = Backfill::default();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let port = fake_jmap(move |method, args| match method {
            "Email/get" => {
                let list: Vec<_> = args["ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|id| json!({"id":id,"blobId":id}))
                    .collect();
                Ok(json!({"accountId":"a","state":"s","list":list,"notFound":[]}))
            }
            "Blob/get" => {
                let mut requests = log.lock().unwrap();
                let first = !requests.contains(args);
                requests.push(args.clone());
                if first && matches!(args.as_str(), Some("bad" | "scheduled")) {
                    Err("503 Service Unavailable")
                } else {
                    Ok(json!("Subject: cached\r\n\r\nbody"))
                }
            }
            _ => Err("unknownMethod"),
        })
        .await;
        ctx.acct = account(port);
        ctx.acct.sync.bodies = Window::All;
        store.set_folder_remote(inbox, "inbox")?;
        let header = |uid| store::parse_header(uid, b"Subject: header\r\n\r\n", None, 42, 0);
        let good = store.uid_for(inbox, "good")?;
        let bad = store.uid_for(inbox, "bad")?;
        let scheduled = store.uid_for(inbox, "scheduled")?;
        store.insert_headers(inbox, &[header(good), header(bad), header(scheduled)])?;
        let client = connect(&ctx.acct, &ctx.paths).await?;
        let dl = Downloader::new(&client)?;
        assert_eq!(
            fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?,
            3
        );
        assert!(events.try_iter().any(|event| matches!(event, Event::Status(s) if s.contains("0 of 3 messages processed (3 remaining)"))));
        assert_eq!(store.pending_body_count(inbox, None, 41)?, 0);
        assert_eq!(store.pending_body_count(inbox, Some(i64::MAX), 42)?, 0);
        assert_eq!(store.pending_body_count(inbox, None, 42)?, 2);
        drop(store);
        let mut store = Store::open(&ctx.paths)?;
        assert_eq!(store.missing_bodies(inbox, None, i64::MAX as u64, 20)?.len(), 2);
        assert_eq!(store.body_retry_status(inbox, None, 42)?.1, 2);
        assert_eq!(
            fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?,
            0
        );
        let later = store.uid_for(inbox, "later")?;
        store.insert_headers(inbox, &[header(later)])?;
        assert_eq!(
            fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?,
            1
        );
        let raw = JmapRemote::connect(&ctx.acct, &ctx.paths)
            .await?
            .fetch_message(&store.capture(store.ids_for_uids(inbox, &[bad])?[0], IdentityKind::Remote)?.unwrap())
            .await?;
        store.store_body(inbox, bad, &raw)?;
        let db = rusqlite::Connection::open(ctx.paths.db())?;
        assert_eq!(
            db.execute("UPDATE jmap_body_retries SET retry_at=unixepoch()-1", [])?,
            1
        );
        assert_eq!(
            fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?,
            1
        );
        assert_eq!(store.body_retry_status(inbox, None, i64::MAX as u64)?, (None, 0));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.iter().filter(|v| *v == "good").count(), 1);
        assert_eq!(requests.iter().filter(|v| *v == "bad").count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn interactive_flag_retries_one_unauthorized_response() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        for recover in [true, false] {
            let (_dir, mut ctx, mut store, inbox, _, events) = crate::sync::maildir_tests::fixture();
            let count = Arc::new(AtomicUsize::new(0));
            let calls = count.clone();
            let port = fake_jmap(move |method, _| match method {
                "Email/set" if calls.fetch_add(1, Ordering::SeqCst) > 0 && recover => {
                    Ok(json!({"accountId":"a","oldState":"s","newState":"t","updated":{"message":null}}))
                }
                "Email/set" => Err("401 Unauthorized"),
                _ => Err("unknownMethod"),
            })
            .await;
            ctx.acct = account(port);
            store.set_folder_remote(inbox, "inbox")?;
            let uid = store.uid_for(inbox, "message")?;
            store.insert_headers(
                inbox,
                &[store::parse_header(uid, b"Subject: test\r\n\r\n", None, 42, 0)],
            )?;
            let id = store.list(&[inbox])?[0].id;
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let (kick, _) = tokio::sync::mpsc::unbounded_channel();
            tx.send(Cmd::SetFlag {
                id,
                flag: store::SEEN,
                on: true,
            })
            .unwrap();
            drop(tx);
            interactive::<JmapRemote>(ctx, rx, kick).await;
            assert_eq!(count.load(Ordering::SeqCst), 2);
            let errors: Vec<_> = events
                .try_iter()
                .filter_map(|e| if let Event::Error(s) = e { Some(s) } else { None })
                .collect();
            if recover {
                assert!(errors.is_empty(), "{errors:?}");
            } else {
                assert_eq!(errors.len(), 1);
                assert!(errors[0].contains("update message flag") && errors[0].contains("sign-in"));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn partial_set_acks_only_confirmed_ids() -> Result<()> {
        let (_dir, ctx, mut db, folder, _, _) = crate::sync::maildir_tests::fixture();
        for rid in ["first", "second"] {
            let uid = db.uid_for(folder, rid)?;
            db.insert_headers(folder, &[store::parse_header(uid, b"Subject: test\r\n\r\n", None, 20, 0)])?;
            db.set_flag(db.max_message_id()?, store::SEEN, true)?;
        }
        let mut refused = false;
        let port = fake_jmap(move |method, args| {
            assert_eq!(method, "Email/set");
            if !refused {
                refused = true;
                assert_eq!(args["update"].as_object().unwrap().len(), 2);
                Ok(json!({"accountId":"a","oldState":"s","newState":"t","updated":{"second":null},"notUpdated":{"first":{"type":"forbidden"}}}))
            } else {
                assert_eq!(args["update"], json!({"first":{"keywords/$seen":true}}));
                Ok(json!({"accountId":"a","oldState":"t","newState":"u","updated":{"first":null}}))
            }
        }).await;
        let mut remote = JmapRemote::connect(&account(port), &ctx.paths).await?;
        for refused in [true, false] {
            let pending = db.merge_flags(folder, &[], IdentityKind::Remote)?;
            assert_eq!(pending.len(), if refused { 2 } else { 1 });
            assert_eq!(crate::sync::push(&mut remote, &mut db, pending, vec![]).await.is_err(), refused);
        }
        assert!(db.merge_flags(folder, &[], IdentityKind::Remote)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn mailbox_moves_and_keyword_removals_send_membership_patches() {
        let (_dir, ctx, mut store, inbox, _, _events) = crate::sync::maildir_tests::fixture();
        let spam = store.upsert_folder("a", "Spam", None, Some("junk"), true).unwrap();
        store.set_folder_remote(spam, "P4-").unwrap();
        store.set_folder_remote(inbox, "P-F").unwrap();
        let uid = store.uid_for(spam, "message").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let port = fake_jmap(move |method, args| {
            match method {
                "Email/get" => Ok(json!({"accountId":"a","state":"s","list":[{"id":"message","mailboxIds":{"P4-":true,"keep":true}}],"notFound":[]})),
                "Email/set" => {
                    tx.send(args.clone()).unwrap();
                    Ok(json!({"accountId":"a","oldState":"s","newState":"t","updated":{"message":null}}))
                }
                _ => Err("unknownMethod"),
            }
        }).await;
        let mut remote = JmapRemote::connect(&account(port), &ctx.paths).await.unwrap();
        store.insert_headers(spam, &[store::parse_header(uid, b"Subject: spam\r\n\r\n", None, 10, 0)]).unwrap();
        let batch = [store.capture(store.max_message_id().unwrap(), IdentityKind::Remote).unwrap().unwrap()];
        remote.move_msg(&batch[0], "INBOX", true).await.unwrap();
        remote.edit(&mut store, &batch, &EditDelta::Flags(store::FLAGGED, store::SEEN)).await.unwrap();
        remote.edit(&mut store, &batch, &EditDelta::Keywords(vec![], vec!["a/b~c".into()])).await.unwrap();
        remote.delete_msg(&batch[0]).await.unwrap();
        for patch in [
            json!({"mailboxIds/P4-":null,"mailboxIds/P-F":true}),
            json!({"keywords/$flagged":true,"keywords/$seen":null}),
            json!({"keywords/a~1b~0c":null}),
            json!({"mailboxIds/P4-":null}),
        ] {
            assert_eq!(rx.try_recv().unwrap(), json!({"accountId":"a","update":{"message":patch}}));
        }
        assert!(rx.try_recv().is_err());
    }

    /// Permanent staging refusals require user action. Temporary server errors remain retryable.
    #[tokio::test]
    async fn permanent_staging_errors_are_refused_with_an_action() {
        use serde_json::json;
        let paths = Paths { config_file: "/nonexistent".into(), data_dir: std::env::temp_dir() };
        let cfg: crate::config::Config = toml::from_str(
            "[[account]]\nname=\"a\"\n[[account.identity]]\naddress=\"me@example.org\"\n[account.imap]\nhost=\"x\"\nuser=\"a\"\n[account.auth]\nmethod=\"password\"\npassword=\"p\"\n",
        )
        .unwrap();
        let mut d = crate::compose::Draft::new(&cfg, "a").unwrap();
        d.to = crate::compose::parse_addrs("you@example.org");
        let built = d.build().unwrap();
        fn list(l: serde_json::Value) -> serde_json::Value {
            serde_json::json!({"accountId": "a", "state": "s", "list": l, "notFound": []})
        }
        let cases: [(fn(&str) -> std::result::Result<serde_json::Value, &'static str>, Option<&str>); 4] = [
            (
                |m| match m {
                    "Identity/set" => Err("forbidden"),
                    "Mailbox/get" => Ok(list(json!([{"id":"d","name":"Drafts","role":"drafts"}]))),
                    _ => Ok(list(json!([]))),
                },
                Some("sending identity"),
            ),
            (|_| Err("accountReadOnly"), Some("may send mail")),
            (
                |m| match m {
                    "Identity/get" => Ok(list(json!([{"id": "i1", "email": "me@example.org", "name": "me"}]))),
                    _ => Ok(list(json!([]))),
                },
                Some("Drafts mailbox"),
            ),
            (|_| Err("serverUnavailable"), None),
        ];
        for (answer, action) in cases {
            let e = submit(&account(fake_jmap(move |method, _| answer(method)).await), &paths, &built).await.unwrap_err();
            assert!(crate::send::not_sent(&e), "{e:#}");
            assert_eq!(crate::send::refused(&e), action.is_some(), "{e:#}");
            if let Some(action) = action {
                assert!(format!("{e:#}").contains(action), "{e:#}");
            }
        }
    }
}
