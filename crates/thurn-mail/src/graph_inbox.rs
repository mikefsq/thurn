//! Exchange mailbox sync. Baseline scans checkpoint each applied page. A folder's
//! final delta link is committed after reconciliation and pending local changes.
use crate::model::mail::graph_verb;
use crate::store::{CapturedTarget, EditDelta, IdentityKind};
use crate::sync::body_batch::{Body, BodyBatch};
use crate::{
    Paths,
    config::{Account, Attachments, SyncPolicy, Window},
    graph::client::{Graph, base, is_not_found},
    store::{self, Header, Store},
    sync::{self, Ctx, Event, Kick, Remote},
};
use anyhow::{Context, Result, bail, ensure};
use crate::graph::client::Operation;
use crate::graph::client::endpoint;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc::UnboundedReceiver, watch};
use tokio::time::{Instant, sleep_until};

const FIELDS: &str = "id,changeKey,parentFolderId,subject,from,toRecipients,ccRecipients,receivedDateTime,sentDateTime,internetMessageId,isRead,isDraft,flag,categories,importance,hasAttachments,internetMessageHeaders";
// PidTagMessageSize and PidTagLastVerbExecuted are not ordinary Graph message fields.
const EXTENDED: &str =
    "singleValueExtendedProperties($filter=id eq 'Integer 0x0E08' or id eq 'Integer 0x1081')";
const ROLES: &[(&str, &str)] = &[
    ("inbox", "inbox"),
    ("sentitems", "sent"),
    ("deleteditems", "trash"),
    ("junkemail", "junk"),
    ("drafts", "drafts"),
    ("archive", "archive"),
];

pub async fn test(acct: &Account, paths: &Paths) -> Result<()> {
    Graph::for_mail(acct, paths)
        .await?
        .call(
            Operation::Get,
            endpoint(&["mailFolders", "inbox"])?.as_str(),
            None,
            None,
        )
        .await?;
    Ok(())
}

pub(crate) struct Folder {
    pub name: String,
    pub id: String,
    role: Option<&'static str>,
}

async fn discover(g: &Graph) -> Result<Vec<Folder>> {
    let mut roles = HashMap::new();
    for &(well_known, role) in ROLES {
        let mut url = endpoint(&["mailFolders", well_known])?;
        url.query_pairs_mut().append_pair("$select", "id");
        match g.call(Operation::Get, url.as_str(), None, None).await {
            Ok((_, f)) => {
                roles.insert(required(&f, "id")?.to_owned(), role);
            }
            Err(e) if is_not_found(&e) => {}
            Err(e) => return Err(e),
        }
    }
    let mut folders = Vec::new();
    let mut queue = VecDeque::from([(String::new(), endpoint(&["mailFolders"])?)]);
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    while let Some((prefix, mut url)) = queue.pop_front() {
        url.query_pairs_mut()
            .append_pair("$select", "id,displayName,childFolderCount")
            .append_pair("$top", "100");
        for item in g.pages(url.into()).await? {
            let id = required(&item, "id")?.to_owned();
            if item["@odata.type"] == "#microsoft.graph.mailSearchFolder" {
                continue;
            }
            let role = roles.get(&id).copied();
            let component = required(&item, "displayName")?
                .replace('%', "%25")
                .replace('/', "%2F");
            let name = if role == Some("inbox") {
                "INBOX".into()
            } else {
                format!("{prefix}{component}")
            };
            ensure!(
                ids.insert(id.clone()) && names.insert(name.clone()),
                "Duplicate Graph folder {name}"
            );
            if item["childFolderCount"]
                .as_u64()
                .context("Missing childFolderCount")?
                > 0
            {
                queue.push_back((
                    format!("{name}/"),
                    endpoint(&["mailFolders", &id, "childFolders"])?,
                ));
            }
            folders.push(Folder { name, id, role });
        }
    }
    Ok(folders)
}

pub(crate) async fn folders(acct: &Account, paths: &Paths) -> Result<Vec<Folder>> {
    discover(&Graph::for_mail(acct, paths).await?).await
}

fn required<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("Missing Graph {key}"))
}

pub(crate) struct GraphRemote {
    graph: Arc<Graph>,
    index: sync::RemoteIndex,
}

impl GraphRemote {
    pub(crate) async fn connect(acct: &Account, paths: &Paths) -> Result<Self> {
        Self::open(acct, paths, false).await
    }

    async fn open(acct: &Account, paths: &Paths, background: bool) -> Result<Self> {
        let store = Store::open(paths)?;
        store.check_graph_cache(acct)?;
        let graph = Graph::for_mail(acct, paths).await?;
        Ok(Self {
            graph: Arc::new(if background { graph.background() } else { graph }),
            index: sync::RemoteIndex::new(store, acct),
        })
    }

    async fn mime(&mut self, id: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let response = self.graph.download_response(endpoint(&["messages", id, "$value"])?.as_str()).await?;
        sync::transfer::read_body(response, Duration::from_secs(60), limit).await
    }

    async fn change(
        &mut self,
        method: Operation,
        parts: &[&str],
        payload: Option<&Value>,
    ) -> Result<Value> {
        Ok(self
            .graph
            .call(method, endpoint(parts)?.as_str(), payload, None)
            .await?
            .1)
    }
}

impl sync::IndexedRemote for GraphRemote {
    async fn connect(acct: &Account, paths: &Paths) -> Result<Self> {
        Self::connect(acct, paths).await
    }
}

const VERBS: u8 = store::ANSWERED | store::FORWARDED;

pub(crate) fn verb_delta(flags: u8) -> EditDelta {
    let verb = graph_verb(flags) & VERBS;
    EditDelta::Flags(verb, VERBS & !verb)
}

impl Remote for GraphRemote {
    const KIND: IdentityKind = IdentityKind::Graph;

    async fn fetch_message(&mut self, t: &CapturedTarget) -> Result<Vec<u8>> {
        self.mime(t.rid()?, u64::MAX).await?.context("Message exceeds size limit")
    }

    async fn edit(&mut self, store: &mut Store, targets: &[CapturedTarget], delta: &EditDelta) -> Result<()> {
        let Some(first) = targets.first() else { return Ok(()) };
        let (_, mailbox) = self.index.mailbox(&first.name)?;
        let (add, rem) = match delta {
            EditDelta::Flags(add, rem) => (*add, *rem),
            EditDelta::Keywords(add, rem) => {
                for t in targets {
                    let id = t.rid()?;
                    let mut url = endpoint(&["mailFolders", &mailbox, "messages", id])?;
                    url.query_pairs_mut().append_pair("$select", "categories");
                    let (_, v) = self.graph.call(Operation::Get, url.as_str(), None, None).await?;
                    let mut names: Vec<String> = serde_json::from_value(v["categories"].clone())?;
                    names.retain(|n| !rem.contains(n));
                    for n in add {
                        if !names.contains(n) { names.push(n.clone()); }
                    }
                    let tag = v["@odata.etag"].as_str().context("Missing Graph category version")?;
                    self.graph.call(Operation::Patch, endpoint(&["mailFolders", &mailbox, "messages", id])?.as_str(),
                        Some(&json!({"categories":names})), Some(tag)).await?;
                    store.ack(std::slice::from_ref(t), delta)?;
                }
                return Ok(());
            }
        };
        let mut patch = json!({});
        if (add | rem) & store::SEEN != 0 {
            patch["isRead"] = json!(add & store::SEEN != 0);
        }
        if (add | rem) & store::FLAGGED != 0 {
            patch["flag"] =
                json!({"flagStatus":if add & store::FLAGGED != 0 {"flagged"} else {"notFlagged"}});
        }
        if (add | rem) & (store::ANSWERED | store::FORWARDED) != 0 {
            let verb = if add & store::FORWARDED != 0 {
                "104"
            } else if add & store::ANSWERED != 0 {
                "102"
            } else {
                "0"
            };
            patch["singleValueExtendedProperties"] = json!([{"id":"Integer 0x1081","value":verb}]);
        }
        if patch.as_object().unwrap().is_empty() {
            return Ok(());
        }
        let mask = store::SEEN | store::FLAGGED | VERBS;
        let add = graph_verb(add) & mask;
        let rem = (rem & mask) | if (add | rem) & VERBS != 0 { VERBS & !add } else { 0 };
        for t in targets {
            self.change(Operation::Patch, &["mailFolders", &mailbox, "messages", t.rid()?], Some(&patch)).await?;
            store.ack(std::slice::from_ref(t), &EditDelta::Flags(add, rem))?;
        }
        Ok(())
    }

    async fn move_msg(&mut self, t: &CapturedTarget, to: &str, _: bool) -> Result<()> {
        let (_, mailbox) = self.index.mailbox(&t.name)?;
        let moved = self.change(
            Operation::Post,
            &[
                "mailFolders",
                &mailbox,
                "messages",
                t.rid()?,
                "move",
            ],
            Some(&json!({"destinationId":self.index.mailbox(to)?.1})),
        )
        .await;
        match moved {
            // Other client removed it first. Same as delete_msg: already gone.
            Err(e) if is_not_found(&e) => Ok(()),
            other => other.map(|_| ()),
        }
    }

    async fn delete_msg(&mut self, t: &CapturedTarget) -> Result<()> {
        let (_, mailbox) = self.index.mailbox(&t.name)?;
        let id = t.rid()?;
        let mut url = endpoint(&["mailFolders", &mailbox, "messages", id])?;
        url.query_pairs_mut()
            .append_pair("$select", "parentFolderId");
        let current = match self.graph.call(Operation::Get, url.as_str(), None, None).await {
            Ok((_, m)) => m,
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) => return Err(e),
        };
        ensure!(
            required(&current, "parentFolderId")? == mailbox,
            "Message has moved. Refresh the folder before deleting."
        );
        match self
            .graph
            .call(
                Operation::Post,
                endpoint(&["messages", id, "permanentDelete"])?.as_str(),
                None,
                current["@odata.etag"].as_str(),
            )
            .await
        {
            Err(e) if is_not_found(&e) => Ok(()),
            result => result.map(|_| ()),
        }
    }

    async fn delete_msgs(&mut self, targets: &[CapturedTarget]) -> Result<()> {
        for t in targets {
            self.delete_msg(t).await?;
        }
        Ok(())
    }

    async fn create_folder(&mut self, parent: Option<&str>, name: &str, _: &str) -> Result<()> {
        let url = if let Some(n) = parent {
            endpoint(&["mailFolders", &self.index.mailbox(n)?.1, "childFolders"])?
        } else {
            endpoint(&["mailFolders"])?
        };
        self.graph
            .call(
                Operation::Post,
                url.as_str(),
                Some(&json!({"displayName":name})),
                None,
            )
            .await?;
        Ok(())
    }
    async fn rename_folder(&mut self, folder: &str, name: &str, _: &str) -> Result<()> {
        self.change(
            Operation::Patch,
            &["mailFolders", &self.index.mailbox(folder)?.1],
            Some(&json!({"displayName":name})),
        )
        .await?;
        Ok(())
    }
    async fn delete_folder(&mut self, folder: &str) -> Result<()> {
        self.change(
            Operation::Delete,
            &["mailFolders", &self.index.mailbox(folder)?.1],
            None,
        )
        .await?;
        Ok(())
    }

    async fn append(&mut self, folder: &str, raw: &[u8], _: u8, _: i64) -> Result<()> {
        use base64::Engine;
        let (_, mb) = self.index.mailbox(folder)?;
        let url = endpoint(&["mailFolders", &mb, "messages"])?;
        let mime = base64::engine::general_purpose::STANDARD.encode(raw);
        self.graph
            .call_raw(
                Operation::Post,
                url.as_str(),
                Some(("text/plain", mime.into_bytes())),
                None,
            )
            .await?;
        Ok(())
    }
}

pub(crate) async fn search(acct: &Account, paths: &Paths, words: &[String]) -> Result<Vec<String>> {
    let mut url = endpoint(&["messages"])?;
    let terms = words.join(" ").replace('\\', "\\\\").replace('"', "\\\"");
    url.query_pairs_mut()
        .append_pair("$search", &format!("\"{terms}\""))
        .append_pair("$select", "id");
    Graph::for_mail(acct, paths)
        .await?
        .pages(url.into())
        .await?
        .iter()
        .map(|m| Ok(required(m, "id")?.to_owned()))
        .collect()
}

fn timestamp(v: &Value) -> Option<i64> {
    Some(v.as_str()?.parse::<jiff::Timestamp>().ok()?.as_second())
}

fn address(v: &Value) -> String {
    let addr = &v["emailAddress"];
    let email = addr["address"].as_str().unwrap_or("");
    match addr["name"]
        .as_str()
        .filter(|n| !n.is_empty() && *n != email)
    {
        Some(name) => format!("{name} <{email}>"),
        None => email.to_owned(),
    }
}

fn header(v: &Value, uid: u32) -> Result<Header> {
    let received = timestamp(&v["receivedDateTime"]).context("Missing Graph delivery date")?;
    // Exchange normalizes ids, e.g. `Integer 0x0E08` comes back as `Integer 0xe08`.
    let tag = |id: &str| {
        let hex = id.split_once(' ')?.1;
        u32::from_str_radix(hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X"))?, 16).ok()
    };
    let property = |id: &str| {
        v["singleValueExtendedProperties"]
            .as_array()?
            .iter()
            .find(|p| p["id"].as_str().is_some_and(|k| tag(k).is_some() && tag(k) == tag(id)))?["value"]
            .as_str()?
            .parse::<u32>()
            .ok()
    };
    let mut flags = 0;
    if matches!(property("Integer 0x1081"), Some(102 | 103)) {
        flags |= store::ANSWERED;
    }
    if property("Integer 0x1081") == Some(104) { flags |= store::FORWARDED; }
    if v["isRead"].as_bool().context("Missing Graph read status")? {
        flags |= store::SEEN;
    }
    if v["flag"]["flagStatus"] == "flagged" {
        flags |= store::FLAGGED;
    }
    if v["isDraft"] == true {
        flags |= store::DRAFT;
    }
    let recipients = ["toRecipients", "ccRecipients"]
        .into_iter()
        .flat_map(|k| v[k].as_array().into_iter().flatten().map(address))
        .collect::<Vec<_>>()
        .join(", ");
    let mut refs = Vec::new();
    let mut parents = Vec::new();
    let (mut x, mut importance, mut priority) = (None, v["importance"].as_str(), None);
    for h in v["internetMessageHeaders"].as_array().into_iter().flatten() {
        let name = h["name"].as_str().unwrap_or_default();
        if name.eq_ignore_ascii_case("X-Priority") { x = h["value"].as_str(); }
        if name.eq_ignore_ascii_case("Importance") && importance.is_none() { importance = h["value"].as_str(); }
        if name.eq_ignore_ascii_case("Priority") { priority = h["value"].as_str(); }
        let reply = name.eq_ignore_ascii_case("In-Reply-To");
        if reply || name.eq_ignore_ascii_case("References") {
            for id in h["value"].as_str().unwrap_or("").split_whitespace() {
                let id = id.trim_matches(['<', '>']);
                if reply { parents.push(id); }
                if !refs.contains(&id) {
                    refs.push(id);
                }
            }
        }
    }
    Ok(Header {
        uid,
        priority: crate::compose::Priority::from_fields(x, importance, priority),
        received,
        date: store::list_date(timestamp(&v["sentDateTime"]), Some(received)),
        subject: v["subject"].as_str().unwrap_or("").into(),
        sender: address(&v["from"]),
        sender_addr: v["from"]["emailAddress"]["address"]
            .as_str()
            .unwrap_or("")
            .into(),
        recipients,
        message_id: v["internetMessageId"]
            .as_str()
            .map(|s| s.trim_matches(['<', '>']).to_owned()),
        in_reply_to: match parents.as_slice() { [id] => Some((*id).to_owned()), _ => None },
        refs: refs.join(" "),
        size: property("Integer 0x0E08").unwrap_or(0),
        flags,
        keywords: v["categories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| !s.chars().any(char::is_whitespace))
            .collect::<Vec<_>>()
            .join(" "),
        attachments: if v["hasAttachments"] == true {
            vec![store::AttInfo {
                name: "Attachment".into(),
                content_type: "application/octet-stream".into(),
                size: 0,
            }]
        } else {
            vec![]
        },
    })
}

mod properties;

// Only a 410 from the delta endpoint invalidates a cursor. An enrichment
// failure (even a 410) must not trigger a full baseline.
async fn fetch_delta_page(graph: &Graph, url: &str, can_reset: bool) -> Result<Option<Value>> {
    match graph.mail_delta_page(url).await {
        Err(e) if can_reset && e.downcast_ref::<reqwest::StatusCode>() == Some(&reqwest::StatusCode::GONE) => Ok(None),
        result => result.map(Some),
    }
}

struct TrackedFolder {
    folder: Folder,
    fid: i64,
    // (durable cursor, latest empty delta). The durable one remains safe to
    // replay on restart. Discard this shortcut if another sync advanced it.
    idle_cursor: Option<(String, String)>,
    checkpoint: Instant,
}

async fn sync_folder(
    ctx: &Ctx,
    remote: &mut GraphRemote,
    store: &mut Store,
    tracked: &mut TrackedFolder,
    inbox_only: bool,
) -> Result<bool> {
    let folder = &tracked.folder;
    let fid = tracked.fid;
    let key = format!("graph.delta.{fid}.{}", folder.id);
    let policy = format!("{:?}", ctx.acct.sync.headers);
    let policy_key = format!("graph.window.{fid}.{}", folder.id);
    let baseline = store.graph_baseline(fid)?;
    let valid = store.folder_state(fid)?.uidvalidity != 0;
    let saved_policy = store.state(&ctx.acct.name, &policy_key)?;
    let saved = store.state(&ctx.acct.name, &key)?;
    let valid_origin = saved.as_ref().is_none_or(|url| crate::graph::client::on_graph(url, &base()));
    let cursor = saved.filter(|_| baseline.is_none() && valid && valid_origin && saved_policy.as_deref() == Some(&policy));
    let mut fresh = cursor.is_none();
    let mut url = endpoint(&["mailFolders", &folder.id, "messages", "delta"])?;
    url.query_pairs_mut().append_pair("$select", FIELDS);
    let first = url.to_string();
    let mut next = if let Some(saved) = &cursor {
        let idle = tracked.idle_cursor.take().filter(|(base, _)| base == saved);
        log::debug!(account = ctx.acct.name.as_str(), folder = folder.name.as_str();
            "Graph mail: incremental; reason=valid {} delta cursor", if idle.is_some() { "in-memory" } else { "saved" });
        idle.map_or_else(|| saved.clone(), |(_, latest)| latest)
    } else {
        let reason = match &baseline {
            Some((remote_id, _, _)) if remote_id != &folder.id => "folder identity changed",
            Some((_, window, _)) if window != &policy => "header policy changed during baseline",
            Some((_, _, url)) if !crate::graph::client::on_graph(url, &base()) => "invalid checkpoint origin",
            Some((_, _, url)) if url == &first => "baseline interrupted before first checkpoint",
            Some(_) => "resume saved page",
            None if !valid => "new or reset folder",
            None if !valid_origin => "invalid delta cursor origin",
            None if saved_policy.as_deref() != Some(&policy) => "header policy changed or missing",
            None => "missing delta cursor",
        };
        log::info!(account = ctx.acct.name.as_str(), folder = folder.name.as_str(); "Graph mail: baseline; reason={reason}");
        if let Some((remote_id, window, url)) = baseline
            && remote_id == folder.id && window == policy && crate::graph::client::on_graph(&url, &base()) {
            if url != first { ctx.folder_status(&folder.name, "resuming Graph header sync from saved page"); }
            url
        } else {
            store.begin_graph_baseline(fid, &folder.id, &policy, &first)?;
            first.clone()
        }
    };
    let mut properties = properties::Cache::default();
    let mut reset_attempted = false;
    let mut visited = HashSet::new();
    let mut changes_checked = 0;
    let mut last_hits = 0;
    let mut sparse_reads = 0;
    let mut headers_added = 0;
    // At most one page ahead. Dropping the set cancels outstanding work on error.
    let mut prefetched = tokio::task::JoinSet::new();
    let final_cursor = loop {
        ensure!(visited.insert(next.clone()), "Graph delta repeated a page");
        let page = ctx.network.read(async {
            match prefetched.join_next().await {
                Some(task) => task?,
                None => fetch_delta_page(&remote.graph, &next, next != first && !reset_attempted).await,
            }
        }).await?;
        let Some(mut page) = page else {
            log::warn!(account = ctx.acct.name.as_str(), folder = folder.name.as_str();
                "Graph mail: restarting baseline; reason=HTTP 410 on {} cursor, discarded_progress={changes_checked}",
                if fresh { "checkpoint" } else { "delta" });
            fresh = true;
            reset_attempted = true;
            store.begin_graph_baseline(fid, &folder.id, &policy, &first)?;
            next = first.clone();
            visited.clear();
            changes_checked = 0;
            headers_added = 0;
            continue;
        };
        let (link, more) = match (page.get("@odata.nextLink"), page.get("@odata.deltaLink")) {
            (Some(Value::String(n)), None) if !visited.contains(n) => (n, true),
            (None, Some(Value::String(d))) => (d, false),
            _ => bail!("Invalid Graph delta continuation"),
        };
        ensure!(crate::graph::client::on_graph(link, &base()), "Invalid Graph delta continuation");
        let link = link.clone();
        let entries = page["value"].as_array_mut().context("Graph delta missing message list")?;
        let missing = properties.restore(store, fid, entries)?;
        if !missing.is_empty() {
            ctx.network.read(properties.fetch(&remote.graph, &folder.id, entries, missing, fresh)).await?;
            properties.persist(store, fid)?;
        }
        // A normal baseline page only needs local indexing now. Sparse updates
        // and draft refreshes can still need Graph, so finish those pages first.
        if fresh && more
            && entries.iter().all(|m| m.get("@removed").is_some() ||
                (!m["receivedDateTime"].is_null() && !m["isRead"].is_null() && m["isDraft"] != true))
        {
            let graph = Arc::clone(&remote.graph);
            let url = link.clone();
            prefetched.spawn(async move { fetch_delta_page(&graph, &url, !reset_attempted).await });
            // Give the fetch a chance to start before the synchronous SQLite writes.
            tokio::task::yield_now().await;
        }
        let mut flags = Vec::new();
        let mut tags = Vec::new();
        let mut added = Vec::new();
        let mut seen = Vec::new();
        let mut cache_rows = Vec::new();
        // Apply rows in page order, including a later removal of an earlier upsert.
        for m in entries.iter() {
            let id = required(m, "id")?;
            let existing = store.uid_for_existing(fid, id)?;
            if m.get("@removed").is_some() {
                if let Some(uid) = existing {
                    added.retain(|h: &Header| h.uid != uid);
                    cache_rows.retain(|(u, _, _)| *u != uid);
                    flags.retain(|(u, _)| *u != uid);
                    tags.retain(|(u, _)| *u != uid);
                    store.delete_uids(fid, &[uid])?;
                    store.drop_rid(fid, uid)?;
                    seen.push(uid);
                }
                continue;
            }
            let full;
            let msg = if m["receivedDateTime"].is_null() || m["isRead"].is_null() {
                sparse_reads += 1;
                let mut url = endpoint(&["mailFolders", &folder.id, "messages", id])?;
                url.query_pairs_mut()
                    .append_pair("$select", FIELDS)
                    .append_pair("$expand", EXTENDED);
                match remote
                    .graph
                    .call(Operation::Get, url.as_str(), None, None)
                    .await
                {
                    Ok((_, m)) => {
                        full = m;
                        &full
                    }
                    Err(e) if is_not_found(&e) => continue,
                    Err(e) => return Err(e),
                }
            } else {
                m
            };
            let mut h = header(msg, 0)?;
            if existing.is_none()
                && ctx
                    .acct
                    .sync
                    .headers
                    .since()
                    .is_some_and(|t| h.received < t)
            {
                continue;
            }
            let uid = store.uid_for(fid, id)?;
            h.uid = uid;
            if let Some(row) = properties::record(uid, msg) { cache_rows.push(row); }
            seen.push(uid);
            flags.push((uid, h.flags));
            tags.push((uid, h.keywords.clone()));
            if existing.is_some() && h.flags & store::DRAFT != 0 {
                // Draft contents can change on another device with the same immutable ID.
                if let Some(&row) = store.ids_for_uids(fid, &[uid])?.first()
                    && store.file_path(row)?.is_some()
                    && let Some(t) = store.capture(row, IdentityKind::Graph)?
                    && t.rid()? == id
                {
                    let bytes = remote.fetch_message(&t).await?;
                    store.store_body_for(&t, &bytes, false)?;
                }
            }
            added.push(h);
        }
        if !added.is_empty() {
            headers_added += store.insert_headers(fid, &added)?;
            store.refresh_graph_headers(fid, &added)?;
        }
        // Apply local edits after the final page, since a later page can remove the message.
        if !entries.is_empty() {
            store.merge_flags(fid, &flags, IdentityKind::Graph)?;
            store.merge_keywords(fid, &tags, IdentityKind::Graph, |_| true)?;
            changes_checked += entries.len();
        }
        store.cache_graph_properties(fid, &cache_rows)?;
        let reused = properties.hits + properties.bulk_hits;
        thurn_net::sync_stats::record(&ctx.acct.name, "Graph", 0, (reused - last_hits) as u64, entries.iter().filter(|m| m.get("@removed").is_none()).count() as u64, false);
        last_hits = reused;
        if fresh {
            store.checkpoint_graph_baseline(fid, &seen, more.then_some(link.as_str()))?;
        }
        if !entries.is_empty() {
            if fresh {
                if visited.len() == 1 || visited.len().is_multiple_of(50) || !more {
                    log::info!(account = ctx.acct.name.as_str(), folder = folder.name.as_str();
                        "Graph mail: baseline progress entries={changes_checked} etag_only={} metadata_hits={} bulk_hits={} bulk_version_misses={} bulk_id_misses={} individual_reads={}",
                        properties.etag_only, properties.hits, properties.bulk_hits, properties.bulk_version_misses, properties.bulk_id_misses, properties.reads);
                }
                ctx.folder_status(&folder.name, format!("checked {changes_checked} Graph entries, added {headers_added} headers"));
            }
            ctx.send(Event::Changed(fid));
        }
        if !more {
            break link;
        }
        next = link;
    };
    // Wait for the final page. An empty intermediate page can still lead
    // to a change, and even an empty baseline must reconcile deletions.
    let changed = fresh || changes_checked != 0;
    // A reset removes stale memberships only after a complete baseline was received.
    if fresh {
        let deleted = store.graph_unseen_uids(fid)?;
        if !deleted.is_empty() {
            store.delete_uids(fid, &deleted)?;
            for uid in deleted {
                store.drop_rid(fid, uid)?;
            }
            ctx.send(Event::Changed(fid));
        }
        store.relink(fid)?;
    }
    if changed || !inbox_only {
        push_pending(remote, store, fid).await?;
    }
    if !changed {
        // Don't write on every idle poll. Checkpoint rotated tokens occasionally
        // so a restart doesn't have to replay an arbitrarily old delta.
        if cursor.as_ref() != Some(&final_cursor) && tracked.checkpoint.elapsed() >= Duration::from_secs(1800) {
            store.set_state(&ctx.acct.name, &key, Some(&final_cursor))?;
            tracked.checkpoint = Instant::now();
            tracked.idle_cursor = None;
        } else {
            tracked.idle_cursor = cursor.map(|saved| (saved, final_cursor));
        }
        thurn_net::sync_stats::record(&ctx.acct.name, "Graph", 0, 0, 0, true);
        log::debug!(account = ctx.acct.name.as_str(), folder = folder.name.as_str(); "Graph mail: no changes; cursor current");
        return Ok(false);
    }
    log::info!(account = ctx.acct.name.as_str(), folder = folder.name.as_str();
        "Graph mail: {} entries={changes_checked} added={headers_added} pages={} metadata_hits={} bulk_hits={} individual_reads={} sparse_reads={sparse_reads}",
        if fresh { "baseline" } else { "incremental reason=valid delta cursor" }, visited.len(), properties.hits, properties.bulk_hits, properties.reads);
    tracked.idle_cursor = None;
    tracked.checkpoint = Instant::now();
    let mut state = store.folder_state(fid)?;
    state.uidvalidity = 1;
    store.set_folder_state(fid, state)?;
    store.flush()?;
    store.transaction(|s| {
        if fresh { s.finish_graph_baseline(fid)?; }
        s.set_state(&ctx.acct.name, &policy_key, Some(&policy))?;
        s.set_state(&ctx.acct.name, &key, Some(&final_cursor))
    })?;
    thurn_net::sync_stats::record(&ctx.acct.name, "Graph", 0, 0, 0, !fresh);
    Ok(true)
}

async fn push_pending(remote: &mut GraphRemote, store: &mut Store, fid: i64) -> Result<()> {
    let flags = store.merge_flags(fid, &[], IdentityKind::Graph)?;
    let tags = store.merge_keywords(fid, &[], IdentityKind::Graph, |_| true)?;
    sync::push(remote, store, flags, tags).await
}

/// Local deliveries also wake the watcher. Only external edits need a server write.
async fn reconcile_maildir(ctx: &Ctx, remote: &mut GraphRemote, store: &mut Store) -> Result<()> {
    let touched = sync::push_local(ctx, remote, store).await?;
    if touched.is_empty() { return Ok(()); }
    for (fid, _, _) in store.remote_folders(&ctx.acct.name)? {
        if touched.contains(&fid) {
            push_pending(remote, store, fid).await?;
            ctx.send(Event::Changed(fid));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Wakeups {
    local: bool,
    check: Option<Check>,
}

impl Wakeups {
    fn add(&mut self, kick: Kick) {
        match kick {
            Kick::Local => self.local = true,
            Kick::All => self.check = Some(Check::Discover),
            Kick::Mail if self.check != Some(Check::Discover) => self.check = Some(Check::Mail),
            Kick::Folder(name) => match &self.check {
                None => self.check = Some(Check::Folder(name)),
                Some(Check::Folder(other)) if other != &name => self.check = Some(Check::Mail),
                _ => {}
            },
            Kick::Mail => {}
        }
    }

    fn drain(&mut self, kicks: &mut UnboundedReceiver<Kick>) {
        while let Ok(kick) = kicks.try_recv() { self.add(kick); }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Check {
    Discover,
    Mail,
    Folder(String),
    Poll { inbox: bool, others: bool },
    Local,
}

impl Check {
    fn selects(&self, folder: &Folder) -> bool {
        match self {
            Self::Folder(name) => folder.name == *name,
            Self::Poll { inbox, others } => if folder.role == Some("inbox") { *inbox } else { *others },
            Self::Mail | Self::Discover => true,
            Self::Local => false,
        }
    }

    fn discovery_reason(&self, active: &[TrackedFolder], valid: bool, due: bool) -> Option<&'static str> {
        if !valid { return Some("local folder mappings changed"); }
        if due { return Some("folder discovery due"); }
        match self {
            Self::Discover => Some("folder refresh requested"),
            Self::Mail if active.is_empty() => Some("no cached folders"),
            Self::Folder(_) if !active.iter().any(|t| self.selects(&t.folder)) => Some("requested folder unknown"),
            _ => None,
        }
    }
}

struct Schedule {
    retry: Option<Instant>,
    folders: Instant,
    inbox: Option<Instant>,
    others: Instant,
}

impl Schedule {
    fn new(now: Instant) -> Self {
        Self { retry: None, folders: now, inbox: None, others: now }
    }

    fn deadline(&self) -> Instant {
        self.folders.min(self.others).min(self.inbox.unwrap_or(self.others)).min(self.retry.unwrap_or(self.others))
    }

    fn next(&self, now: Instant) -> Check {
        if self.folders <= now {
            Check::Discover
        } else {
            Check::Poll { inbox: self.inbox.is_some_and(|t| t <= now), others: self.others <= now }
        }
    }

    fn advance(&mut self, check: Check, policy: &SyncPolicy, has_inbox: bool, start: Instant) {
        // Keep coincident polls together and skip missed ticks after a slow sync.
        let now = Instant::now();
        let next = |previous: Instant, interval: Duration| {
            let period = interval.max(Duration::from_secs(1));
            let anchor = if matches!(check, Check::Discover | Check::Mail) { start } else { previous };
            if anchor + period > now { anchor + period } else { now + period }
        };
        if check == Check::Discover {
            self.folders = next(start, Duration::from_secs(30 * 60));
        }
        if matches!(check, Check::Discover | Check::Mail | Check::Poll { inbox: true, .. }) {
            self.inbox = has_inbox.then(|| next(self.inbox.unwrap_or(start), policy.graph_inbox_interval));
        }
        if matches!(check, Check::Discover | Check::Mail | Check::Poll { others: true, .. }) {
            self.others = next(self.others, policy.poll_interval);
        }
    }
}

struct Session {
    remote: GraphRemote,
    store: Store,
    active: Vec<TrackedFolder>,
    resume: bool,
}

async fn refresh_folders(ctx: &Ctx, remote: &mut GraphRemote, store: &mut Store, active: &mut Vec<TrackedFolder>) -> Result<()> {
    let folders = ctx.network.read(discover(&remote.graph)).await?;
    // Preserve rotated delta links and avoid rewriting identical mappings.
    if !active.is_empty() {
        let previous: HashSet<_> = active.iter().map(|f| (&f.folder.id, &f.folder.name, f.folder.role)).collect();
        let current: HashSet<_> = folders.iter()
            .filter(|f| !ctx.acct.sync.exclude.contains(&f.name))
            .map(|f| (&f.id, &f.name, f.role))
            .collect();
        if current == previous { return Ok(()); }
    }
    let ids = sync::mirror_folders(&ctx.acct, store, folders.iter().map(|f|
        (f.id.as_str(), f.name.as_str(), ctx.acct.folders.role(&f.name, f.role))), &HashSet::new())?;
    *active = folders.into_iter().zip(ids).filter_map(|(folder, fid)|
        Some(TrackedFolder { folder, fid: fid?, idle_cursor: None, checkpoint: Instant::now() })).collect();
    active.sort_by_key(|f| f.folder.role != Some("inbox"));
    ctx.send(Event::Folders);
    Ok(())
}

fn body_failure(e: &anyhow::Error) -> bool {
    if e.is::<crate::graph::client::RenewalFailed>() || e.is::<sync::network::NetworkChanged>() { return false; }
    if let Some(status) = e.downcast_ref::<reqwest::StatusCode>() {
        return status.is_server_error() || status.as_u16() == 429;
    }
    sync::network::interrupted(e) || e.downcast_ref::<reqwest::Error>()
        .is_some_and(|r| r.is_body() || r.is_connect() || r.is_decode() || r.is_request())
}

async fn sync_once(
    ctx: &Ctx,
    kicks: &mut UnboundedReceiver<Kick>,
    mut check: Check,
    session: &mut Option<Session>,
    schedule: &mut Schedule,
    once: bool,
    progress: &mut sync::OfflineProgress,
) -> Result<Option<Check>> {
    let locks = ctx.paths.data_dir.join("graph-mail-sync");
    crate::platform::permissions::private_dir().recursive(true).create(&locks)?;
    let _lock = loop {
        ctx.network.check()?;
        if let Some(lock) = store::lock_account(&locks, &ctx.acct.name)? {
            break lock;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    };
    let opening = session.is_none();
    if opening {
        *session = Some(Session {
            remote: GraphRemote::open(&ctx.acct, &ctx.paths, true).await?,
            store: Store::open(&ctx.paths)?,
            active: Vec::new(),
            resume: false,
        });
        check = Check::Discover;
    }
    let Session { remote, store, active, resume } = session.as_mut().unwrap();
    if check == Check::Local {
        reconcile_maildir(ctx, remote, store).await?;
        return Ok(None);
    }
    let account = &ctx.acct.name;
    // A separate CLI sync could have renamed or retired folders while we
    // released the account lock. Never apply a delta to a stale mapping.
    // A body retry can be due independently of either delta timer.
    if schedule.retry.is_some_and(|t| t <= Instant::now()) {
        schedule.retry = None;
        *resume = true;
    }
    let inbox_poll = Check::Poll { inbox: true, others: false };
    let valid = if check == inbox_poll && !*resume {
        // Discovery orders the Inbox first. Validate just that one row on
        // the fast path, even for accounts with thousands of folders.
        match active.first() {
            Some(f) if f.folder.role == Some("inbox") =>
                store.matches_remote_folder(account, f.fid, &f.folder.name, &f.folder.id)?,
            _ => false,
        }
    } else {
        let stored = store.remote_folders(account)?;
        let mappings: HashSet<_> = stored.iter().map(|(fid, name, id)| (*fid, name, id)).collect();
        mappings.len() == active.len() && active.iter().all(|f| mappings.contains(&(f.fid, &f.folder.name, &f.folder.id)))
    };
    let start = Instant::now();
    let discovery = if opening { Some("session start") }
        else { check.discovery_reason(active, valid, schedule.folders <= start) };
    if !valid { active.clear(); }
    if discovery.is_some() { check = Check::Discover; }
    let inbox_only = check == inbox_poll;
    if !inbox_only { ctx.status("syncing Microsoft Graph mail"); }
    if let Some(reason) = discovery {
        log::info!(account = account.as_str(); "Graph mail: discover folders; reason={reason}");
        refresh_folders(ctx, remote, store, active).await?;
    } else {
        // Never interpolate a requested folder name in the log message.
        match &check {
            Check::Mail => log::debug!(account = account.as_str(); "Graph mail: reuse folder list; reason=manual mail check folders={}", active.len()),
            Check::Folder(_) => log::debug!(account = account.as_str(); "Graph mail: reuse folder list; reason=single folder requested"),
            _ => log::debug!(account = account.as_str(); "Graph mail: reuse folder list; reason=known mappings check={check:?} resume_downloads={resume}"),
        }
    }
    let touched = if inbox_only { vec![] } else { sync::push_local(ctx, remote, store).await? };
    let mut changed = false;
    let count = if inbox_only { 1 } else { active.len() };
    for f in active.iter_mut().take(count) {
        if !check.selects(&f.folder) {
            // A local scan can still find edits outside the requested folder.
            if touched.contains(&f.fid) || matches!(check, Check::Poll { others: true, .. }) {
                push_pending(remote, store, f.fid).await?;
            }
            continue;
        }
        ctx.network.check()?;
        match sync_folder(ctx, remote, store, f, inbox_only).await {
            Err(e) if check != Check::Discover && is_not_found(&e) => {
                log::info!(account = account.as_str(); "Graph mail: rediscover folders; reason=folder delta returned HTTP 404");
                return Ok(Some(Check::Discover));
            }
            result => changed |= result?,
        }
    }
    let has_inbox = active.first().is_some_and(|f| f.folder.role == Some("inbox"));
    schedule.advance(check, &ctx.acct.sync, has_inbox, start);
    if discovery.is_some() {
        store.record_inventory(&ctx.acct, true, active.iter().map(|f| f.fid))?;
    }
    if inbox_only && !changed && !*resume { return Ok(None); }
    ctx.network.check()?;
    if !inbox_only || changed {
        crate::actions::apply_blocked(remote, store, account).await;
        crate::rules::apply_new(remote, store, &ctx.paths, account).await;
    }
    let policy = &ctx.acct.sync;
    let mut wake = Wakeups::default();
    let mut last_scan = Instant::now();
    if policy.bodies != Window::None {
        // Keep Inbox first for delta polls. Rotate only the offline body queue.
        const CURSOR: &str = "graph.next-body-folder";
        let mut queue: VecDeque<_> = active.iter().filter(|t| !inbox_only || *resume || t.folder.role == Some("inbox")).collect();
        let mut cursor = store.state(account, CURSOR)?;
        if let Some(at) = queue.iter().position(|t| Some(&t.folder.id) == cursor.as_ref()) { queue.rotate_left(at); }
        while let Some(tracked) = queue.pop_front() {
            let folder = &tracked.folder;
            let fid = tracked.fid;
            let key = format!("graph.body-policy.{fid}.{}", folder.id);
            let limits = format!("{:?}/{}", policy.attachments, policy.max_body_size);
            if store.state(account, &key)?.as_deref() != Some(&limits) {
                store.transaction(|s| {
                    s.retry_deferred_bodies(fid)?;
                    s.set_state(account, &key, Some(&limits))
                })?;
            }
            const BATCH_SIZE: usize = 50;
            let missing =
                store.downloads_due(fid, policy.bodies.since(), policy.max_body_size, BATCH_SIZE, false)?;
            if missing.is_empty() { continue; }
            let until = Instant::now() + Duration::from_secs(120);
            let mut more = missing.len() == BATCH_SIZE;
            progress.begin(ctx, store, fid, &folder.name, missing.len(), BATCH_SIZE)?;
            let mut ready = BodyBatch::default();
            let mut requested = false;
            for (uid, message, _) in missing {
                let Some(target) = store.capture(message, IdentityKind::Graph)? else { continue };
                if target.folder != fid || target.uid != uid { continue; }
                requested = true;
                // Attachment metadata and MIME are both part of this message download.
                let request = ctx.network.read(async {
                    if let Attachments::UpTo(limit) = policy.attachments {
                        let id = target.rid()?;
                        let mut url = endpoint(&["messages", id, "attachments"])?;
                        url.query_pairs_mut().append_pair("$select", "id,size");
                        if remote
                            .graph
                            .pages(url.into())
                            .await.context("Graph list message attachments")?
                            .iter()
                            .any(|a| a["size"].as_u64().is_none_or(|s| s > limit))
                        {
                            return Ok(None);
                        }
                    }
                    remote.mime(target.rid()?, policy.max_body_size).await.context("Graph download message body")
                });
                let result = ready.wait(request, ctx, store, fid, &folder.name, progress).await?;
                let raw = match result {
                    Ok(raw) => raw,
                    Err(e) if is_not_found(&e) => None,
                    Err(e) => {
                        ready.commit(ctx, store, fid, &folder.name, progress)?;
                        if !body_failure(&e) { return Err(e); }
                        // A failed probe is an account failure. Leave this row eligible.
                        let mut url = endpoint(&["mailFolders", &folder.id])?;
                        url.query_pairs_mut().append_pair("$select", "id");
                        let (_, probe) = ctx.network.read(remote.graph.call(Operation::Get, url.as_str(), None, None)).await?;
                        anyhow::ensure!(probe["id"].as_str() == Some(folder.id.as_str()), "Graph folder changed during download");
                        if let Some(stopped) = sync::body_batch::record_failure(store, &target)? {
                            progress.skipped(ctx, &folder.name);
                            let action = if stopped { "paused until opened" } else { "deferred" };
                            ctx.status(format!("Graph body download {action}: {e:#}"));
                        }
                        if Instant::now() >= until || !once && Instant::now() >= schedule.deadline() {
                            more = true;
                            break;
                        }
                        continue;
                    }
                };
                if ready.add(Body { target, raw, blob: None }) {
                    ready.commit(ctx, store, fid, &folder.name, progress)?;
                }
                if Instant::now() >= until || !once && Instant::now() >= schedule.deadline() { more = true; break; }
            }
            if !requested { continue; } // No current remote IDs left on this page.
            ready.commit(ctx, store, fid, &folder.name, progress)?;
            store.flush()?;
            ctx.send(Event::Changed(fid));
            if more { queue.push_back(tracked); }
            let next = queue.front().map(|t| t.folder.id.as_str());
            if cursor.as_deref() != next {
                store.set_state(account, CURSOR, next)?;
                cursor = next.map(str::to_owned);
            }
            wake.drain(kicks);
            // Yield between transfers. The next pass continues pending
            // downloads even if the intervening Inbox check was empty.
            if !once && (wake.check.is_some() || Instant::now() >= schedule.deadline()) {
                if wake.local { reconcile_maildir(ctx, remote, store).await?; }
                *resume = true;
                return Ok(Some(wake.check.unwrap_or_else(|| schedule.next(Instant::now()))));
            }
            if wake.local && last_scan.elapsed() >= Duration::from_secs(30) {
                reconcile_maildir(ctx, remote, store).await?;
                wake.local = false;
                last_scan = Instant::now();
            }
        }
    }
    if wake.local { reconcile_maildir(ctx, remote, store).await?; }
    *resume = false;
    if policy.bodies != Window::None
        && let Some(at) = store.graph_body_retry(account, policy.bodies.since(), policy.max_body_size)? {
        let wait = at.saturating_sub(jiff::Timestamp::now().as_second()).clamp(1, 3600) as u64;
        schedule.retry = Some(Instant::now() + Duration::from_secs(wait));
        ctx.checked("Mail checked. Offline downloads waiting to retry");
    } else {
        schedule.retry = None;
        ctx.checked("up to date");
    }
    Ok(None)
}

/// Survives a retry. The session does not, so each retry starts with discovery.
pub(crate) struct Progress {
    schedule: Schedule,
    offline: sync::OfflineProgress,
}

impl Progress {
    pub(crate) fn new() -> Self {
        Self { schedule: Schedule::new(Instant::now()), offline: Default::default() }
    }
}

/// Wait during backoff or offline. Return false when the channel closes.
pub(crate) async fn wait_for_retry(kicks: &mut UnboundedReceiver<Kick>) -> bool {
    loop {
        match kicks.recv().await {
            Some(Kick::Local) => {}
            kick => return kick.is_some(),
        }
    }
}

async fn next_check(kicks: &mut UnboundedReceiver<Kick>, schedule: &Schedule, connection: &watch::Receiver<bool>) -> Result<Option<Check>> {
    // Leave the change unseen in the original, so the supervisor resets its attempts.
    let mut connection = connection.clone();
    tokio::select! {
        biased;
        _ = connection.changed() => bail!(sync::network::NetworkChanged),
        _ = sleep_until(schedule.deadline()) => Ok(Some(schedule.next(Instant::now()))),
        kick = kicks.recv() => {
            let Some(kick) = kick else { return Ok(None) };
            let mut wake = Wakeups::default();
            wake.add(kick);
            wake.drain(kicks);
            Ok(Some(wake.check.unwrap_or(Check::Local)))
        }
    }
}

pub(crate) async fn run_syncer(ctx: &Ctx, kicks: &mut UnboundedReceiver<Kick>, once: bool, attempt: &mut u32, connection: &watch::Receiver<bool>, progress: &mut Progress) -> Result<()> {
    let Progress { schedule, offline } = progress;
    let mut session = None;
    let mut check = Check::Discover;
    // Discovery covers every request queued before it starts.
    while kicks.try_recv().is_ok() {}
    loop {
        let next = sync_once(ctx, kicks, check, &mut session, schedule, once, offline).await?;
        *attempt = 0;
        if let Some(next) = next { check = next; continue; }
        if once { return Ok(()); }
        let next = sync::cache::wait(next_check(kicks, schedule, connection), || {
            if let Some(session) = session.as_mut() {
                session.store.release_idle_memory();
                session.remote.index.release_idle_memory();
            }
        }).await?;
        let Some(next) = next else { return Ok(()) };
        check = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_priority_uses_importance_or_internet_headers() {
        use crate::compose::Priority;
        let mut message = serde_json::json!({
            "receivedDateTime": "2026-12-01T00:00:00Z", "isRead": false, "importance": "high"
        });
        assert_eq!(header(&message, 1).unwrap().priority, Priority::High);
        message["importance"] = Value::Null;
        message["internetMessageHeaders"] = serde_json::json!([{"name":"x-priority", "value":"5 (Lowest)"}]);
        assert_eq!(header(&message, 1).unwrap().priority, Priority::Low);
    }

    #[test]
    fn graph_timestamps_preserve_offsets_and_drop_fractional_seconds() {
        let utc = timestamp(&Value::from("2026-12-01T00:00:00Z")).unwrap();
        assert_eq!(timestamp(&Value::from("2026-11-30T16:00:00.9876543-08:00")), Some(utc));
        assert_eq!(timestamp(&Value::from("invalid")), None);
    }

    #[test]
    fn graph_polling_keeps_independent_deadlines() {
        let start = Instant::now();
        let policy = SyncPolicy::default();
        let mut schedule = Schedule::new(start);
        schedule.advance(Check::Discover, &policy, true, start);
        for tick in 1..=60 {
            let due = start + Duration::from_secs(tick * 30);
            assert_eq!(schedule.deadline(), due);
            let check = schedule.next(due);
            if tick == 60 {
                assert_eq!(check, Check::Discover);
            } else {
                assert_eq!(check, Check::Poll { inbox: true, others: tick % 10 == 0 });
            }
            schedule.advance(check, &policy, true, due + Duration::from_millis(10));
        }
    }

    #[test]
    fn mail_checks_use_valid_folder_mappings_until_discovery_is_due() {
        let now = Instant::now();
        let active = [("Inbox", Some("inbox")), ("Project", None)].into_iter().enumerate()
            .map(|(id, (name, role))| TrackedFolder {
                folder: Folder { id: id.to_string(), name: name.into(), role },
                fid: id as i64, idle_cursor: None, checkpoint: now,
            }).collect::<Vec<_>>();
        let selected = Check::Folder("Project".into());
        assert!(!selected.selects(&active[0].folder));
        assert!(selected.selects(&active[1].folder));
        assert!(active.iter().all(|t| Check::Mail.selects(&t.folder)));
        for request in [Check::Mail, selected] {
            assert_eq!(request.discovery_reason(&active, true, false), None);
            assert!(request.discovery_reason(&active, false, false).is_some());
            assert!(request.discovery_reason(&active, true, true).is_some());
            assert!(request.discovery_reason(&[], true, false).is_some());
        }
        assert!(Check::Folder("Missing".into()).discovery_reason(&active, true, false).is_some());
        assert!(Check::Discover.discovery_reason(&active, true, false).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn manual_mail_checks_reset_poll_timers_but_never_postpone_discovery() {
        let start = Instant::now();
        let policy = SyncPolicy::default();
        let mut schedule = Schedule::new(start);
        schedule.advance(Check::Discover, &policy, true, start);
        let discovery = schedule.folders;
        for second in [12, 122, 1799] {
            let at = start + Duration::from_secs(second);
            schedule.advance(Check::Mail, &policy, true, at);
            assert_eq!(schedule.folders, discovery);
            assert_eq!(schedule.inbox, Some(at + policy.graph_inbox_interval));
            assert_eq!(schedule.others, at + policy.poll_interval);
        }
        assert_eq!(schedule.deadline(), discovery);
        assert_eq!(schedule.next(discovery), Check::Discover);
    }

    #[test]
    fn a_deferred_body_wakes_before_the_next_folder_poll() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        schedule.advance(Check::Discover, &SyncPolicy::default(), false, start);
        schedule.retry = Some(start + Duration::from_secs(60));
        assert_eq!(schedule.deadline(), start + Duration::from_secs(60));
        assert_eq!(schedule.next(schedule.deadline()), Check::Poll { inbox: false, others: false });
    }

    #[test]
    fn excluded_inbox_has_no_fast_timer() {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        schedule.advance(Check::Discover, &SyncPolicy::default(), false, start);
        assert_eq!(schedule.deadline(), start + Duration::from_secs(300));
        assert_eq!(schedule.next(schedule.deadline()), Check::Poll { inbox: false, others: true });
    }

    #[tokio::test(start_paused = true)]
    async fn idle_wait_coalesces_kicks_and_leaves_a_network_change_unseen() -> Result<()> {
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        schedule.advance(Check::Discover, &SyncPolicy::default(), true, start);
        let network = sync::network::Network::new(true);
        let connection = network.subscribe();
        let (tx, mut kicks) = tokio::sync::mpsc::unbounded_channel();
        for (queued, check) in [
            (vec![Kick::Local, Kick::Local], Check::Local),
            (vec![Kick::Local, Kick::Mail], Check::Mail),
            (vec![Kick::Folder("a".into()), Kick::Folder("a".into())], Check::Folder("a".into())),
            (vec![Kick::Folder("a".into()), Kick::Folder("b".into())], Check::Mail),
            (vec![Kick::Mail, Kick::Folder("a".into())], Check::Mail),
            (vec![Kick::All, Kick::Mail], Check::Discover),
            (vec![Kick::Mail, Kick::All], Check::Discover),
            (vec![Kick::Local, Kick::Folder("a".into()), Kick::All], Check::Discover),
        ] {
            for kick in queued { tx.send(kick)?; }
            assert_eq!(next_check(&mut kicks, &schedule, &connection).await?, Some(check));
            assert!(kicks.is_empty());
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(next_check(&mut kicks, &schedule, &connection).await?, Some(Check::Poll { inbox: true, others: false }));
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        network.set_online(false);
        assert!(next_check(&mut kicks, &schedule, &connection).await.unwrap_err().is::<sync::network::NetworkChanged>());
        assert!(connection.has_changed()?);
        let connection = network.subscribe();
        drop(tx);
        schedule.advance(Check::Discover, &SyncPolicy::default(), true, Instant::now());
        assert_eq!(next_check(&mut kicks, &schedule, &connection).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_pass_keeps_deadlines_and_attempts() -> Result<()> {
        let (_dir, ctx, ..) = sync::testing::fixture();
        std::fs::write(ctx.paths.data_dir.join("graph-mail-sync"), "")?;
        let (tx, mut kicks) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Kick::All)?;
        let mut progress = Progress::new();
        progress.schedule.advance(Check::Discover, &SyncPolicy::default(), true, Instant::now());
        progress.schedule.retry = Some(Instant::now() + Duration::from_secs(5));
        let deadlines = |s: &Schedule| (s.retry, s.folders, s.inbox, s.others);
        let before = deadlines(&progress.schedule);
        let mut attempt = 3;
        assert!(run_syncer(&ctx, &mut kicks, false, &mut attempt, &ctx.network.subscribe(), &mut progress).await.is_err());
        assert_eq!((attempt, deadlines(&progress.schedule)), (3, before));
        assert!(kicks.is_empty());
        Ok(())
    }
}
