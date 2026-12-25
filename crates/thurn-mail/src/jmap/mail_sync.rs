use super::*;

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

pub(super) fn keywords_of(flags: u8) -> Vec<&'static str> {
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

pub(super) async fn get_emails(client: &Client, ids: &[String], props: &[Property]) -> Result<Vec<Email<Get>>> {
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

pub(super) trait EmailReader {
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
/// Largest mailbox listing held in memory.
const MAX_LISTED: usize = 5_000_000;
/// Change pages followed in one sync. Each page saves its state, so the next sync continues.
const MAX_CHANGE_PAGES: usize = 1000;

/// Restart pagination when queryState changes. If retries run out, leave memberships intact until
/// a consistent listing is available.
async fn consistent_listing<F: Future<Output = Result<QueryResponse>>>(mut page: impl FnMut(usize) -> F) -> Result<Vec<String>> {
    'attempt: for _ in 0..LISTING_ATTEMPTS {
        let mut ids = Vec::new();
        let mut query_state: Option<String> = None;
        loop {
            anyhow::ensure!(ids.len() <= MAX_LISTED, "The server lists more than {MAX_LISTED} messages in one mailbox; stopped listing it");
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

fn mailbox_path(m: &Mailbox<Get>, by_id: &HashMap<&str, &Mailbox<Get>>) -> String {
    if m.role() == Role::Inbox { return "INBOX".into(); }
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
        let name = mailbox_path(m, &by_id);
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
type Folders = Vec<(i64, String, String)>;

#[derive(Default)]
pub(super) struct MailboxCache {
    state: String,
    subscribed_only: bool,
    folders: Folders,
}

impl MailboxCache {
    fn matches_store(&self, store: &Store, account: &str) -> Result<bool> {
        let local: HashSet<_> = store.remote_folders(account)?.into_iter().collect();
        Ok(self.folders.iter().all(|folder| local.contains(folder)))
    }
}

pub(super) async fn sync_mailboxes(ctx: &Ctx, client: &Client, store: &mut Store, cache: &mut MailboxCache) -> Result<Folders> {
    let account = ctx.acct.name.as_str();
    let subscribed_only = crate::actions::subscribed_only(store, account);
    let reason = if cache.state.is_empty() { "initial discovery" }
        else if subscribed_only != cache.subscribed_only { "subscription filter changed" }
        else {
            // A state-only read validates the mapping even after a missed push.
            let current = metadata::read("Mailbox/get", || {
                let mut r = client.request(Method::GetMailbox, GetRequest::<Mailbox<Set>>::new);
                r.args.ids(Vec::<String>::new());
                r.send_single::<MailboxGetResponse>()
            }).await?;
            if current.state() != cache.state { "mailbox state changed" }
            else if !cache.matches_store(store, account)? {
                "local folder mapping changed"
            } else {
                log::debug!(account; "JMAP: reuse mailboxes; reason=unchanged mailbox state folders={}", cache.folders.len());
                thurn_net::sync_stats::record(account, "JMAP", 0, 1, 1, false);
                return Ok(cache.folders.clone());
            }
        };
    log::info!(account; "JMAP: list mailboxes; reason={reason}");
    let mut boxes = metadata::read("Mailbox/get", || {
        let r = client.request(Method::GetMailbox, GetRequest::<Mailbox<Set>>::new);
        r.send_single::<MailboxGetResponse>()
    }).await?;
    let state = boxes.state().to_owned();
    let folders = mirror_mailboxes(ctx, store, boxes.take_list())?;
    *cache = MailboxCache { state, subscribed_only, folders: folders.clone() };
    thurn_net::sync_stats::record(account, "JMAP", 0, 0, 1, false);
    Ok(folders)
}

pub(super) fn mirror_mailboxes(ctx: &Ctx, store: &Store, boxes: Vec<jmap_client::mailbox::Mailbox<Get>>) -> Result<Vec<(i64, String, String)>> {
    let locks = ctx.paths.data_dir.join("maildir-sync");
    crate::platform::permissions::private_dir().recursive(true).create(&locks)?;
    let _lock = store::lock_account(&locks, &ctx.acct.name)?.context("Another Maildir update is in progress")?;
    store.resume_remote_renames()?;
    let by_id: HashMap<&str, &jmap_client::mailbox::Mailbox<Get>> = boxes.iter().filter_map(|m| Some((m.id()?, m))).collect();
    let mut out = Vec::new();
    let mut keep = Vec::new();
    let named = |m: &jmap_client::mailbox::Mailbox<Get>| mailbox_path(m, &by_id);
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
    anyhow::ensure!(boxes.iter().all(|m| m.id().is_some()), "Missing JMAP mailbox ID");
    let ids = crate::sync::mirror_folders(&ctx.acct, store, boxes.iter().zip(&roles)
        .map(|(m, (name, role))| (m.id().unwrap(), name.as_str(), *role)), &skip)?;
    for ((m, (name, _)), fid) in boxes.iter().zip(&roles).zip(ids) {
        let Some(fid) = fid else { continue };
        let id = m.id().unwrap();
        let mut state = store.folder_state(fid)?;
        let total = m.total_emails().try_into()?;
        if state.server_exists != total {
            state.server_exists = total;
            store.set_folder_state(fid, state)?;
        }
        keep.push(fid);
        out.push((fid, name.clone(), id.to_string()));
    }
    store.record_inventory(&ctx.acct, skip.is_empty(), keep.iter().copied())?;
    out.sort_by_key(|(_, n, _)| n != "INBOX");
    Ok(out)
}

/// Bring the index up to date: full listing the first time, then only what
/// changed since the saved state.
pub(super) async fn sync_emails<R: Remote>(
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
        _ => {
            log::info!(account = acct; "JMAP: full sync; reason=missing or unverified email state");
            return full_sync(ctx, client, remote, store, folders).await;
        }
    };
    let fid_of: HashMap<&str, i64> = folders.iter().map(|(f, _, m)| (m.as_str(), *f)).collect();
    let mut state = state;
    for page in 1.. {
        ctx.network.check()?;
        if page > MAX_CHANGE_PAGES {
            log::info!(account = acct; "JMAP: more than {MAX_CHANGE_PAGES} pages of changes, continuing next sync");
            break;
        }
        let changes = metadata::read("Email/changes", || client.changes(&state));
        let ch = match ctx.network.read(changes).await {
            Ok(ch) => ch,
            Err(e) if matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Method(m))
                if *m.error() == jmap_client::core::error::MethodErrorType::CannotCalculateChanges) => {
                log::warn!(account = acct; "JMAP: full sync; reason=cannotCalculateChanges");
                ctx.status("server can't list changes since last sync; full resync");
                return full_sync(ctx, client, remote, store, folders).await;
            }
            Err(e) => return Err(e),
        };
        log::debug!(account = acct; "JMAP: incremental; reason=saved email state created={} updated={} destroyed={}",
            ch.created().len(), ch.updated().len(), ch.destroyed().len());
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
        anyhow::ensure!(!ch.has_more_changes() || ch.new_state() != state, "The JMAP server reported more changes without a new state");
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
    thurn_net::sync_stats::record(acct, "JMAP", 0, 0, 0, true);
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
                ctx.folder_status(name, format!("headers {}/{}", ids.len() - pages.remaining.len(), ids.len()));
            }
        }
        ctx.folder_status(name, "listed");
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
            ctx.folder_status(name, format!("headers {}/{total}", total - pages.remaining.len()));
        }
        ctx.send(Event::Changed(fid));
    }
    if total > 0 {
        store.relink(fid)?;
    }
    mark_listed(store, fid)
}

#[cfg(test)]
mod recovery_tests;
