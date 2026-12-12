//! Exchange mailbox sync. Each folder has its own opaque delta link, committed
//! only after every page and its local changes have been applied.
use crate::{
    Paths,
    config::{Account, Attachments, Window},
    graph_contacts::{Graph, base, is_not_found},
    store::{self, Header, Store},
    sync::{self, Ctx, Event, Kick, Remote},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, Url};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use tokio::sync::mpsc::UnboundedReceiver;

const FIELDS: &str = "id,parentFolderId,subject,from,toRecipients,ccRecipients,receivedDateTime,sentDateTime,internetMessageId,isRead,isDraft,flag,categories,hasAttachments,internetMessageHeaders";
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

fn endpoint(parts: &[&str]) -> Result<Url> {
    let mut url = Url::parse(&base())?;
    let mut path = url
        .path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Invalid Graph endpoint"))?;
    path.pop_if_empty().push("me");
    for part in parts {
        ensure!(
            !matches!(*part, "" | "." | ".."),
            "Invalid Graph identifier"
        );
        path.push(part);
    }
    drop(path);
    Ok(url)
}

pub(crate) async fn test(acct: &Account, paths: &Paths) -> Result<()> {
    Graph::for_mail(acct, paths)
        .await?
        .call(
            Method::GET,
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
        match g.call(Method::GET, url.as_str(), None, None).await {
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
    graph: Graph,
    store: Store,
    account: String,
}

impl GraphRemote {
    pub(crate) async fn connect(acct: &Account, paths: &Paths) -> Result<Self> {
        let store = Store::open(paths)?;
        store.check_graph_cache(acct)?;
        Ok(Self {
            graph: Graph::for_mail(acct, paths).await?,
            store,
            account: acct.name.clone(),
        })
    }

    fn mailbox(&self, name: &str) -> Result<(i64, String)> {
        self.store
            .remote_folders(&self.account)?
            .into_iter()
            .find(|(_, n, _)| n == name)
            .map(|(fid, _, id)| (fid, id))
            .with_context(|| format!("Unknown Graph folder {name}"))
    }

    fn rid(&self, fid: i64, uid: u32) -> Result<String> {
        self.store
            .rid_for(fid, uid)?
            .context("Message has no Graph ID")
    }

    async fn mime(&mut self, fid: i64, uid: u32, limit: u64) -> Result<Option<Vec<u8>>> {
        let id = self.rid(fid, uid)?;
        let mut response = self
            .graph
            .request(
                Method::GET,
                endpoint(&["messages", &id, "$value"])?.as_str(),
                None,
                None,
            )
            .await?;
        if response.content_length().is_some_and(|n| n > limit) {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() as u64 + chunk.len() as u64 > limit {
                return Ok(None);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(bytes))
    }

    pub(crate) async fn fetch_full(&mut self, fid: i64, uid: u32) -> Result<Vec<u8>> {
        self.mime(fid, uid, u64::MAX)
            .await?
            .context("Message exceeds size limit")
    }

    async fn change(
        &mut self,
        method: Method,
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

impl Remote for GraphRemote {
    async fn fetch_message(&mut self, _: &str, fid: i64, uid: u32) -> Result<Vec<u8>> {
        self.fetch_full(fid, uid).await
    }

    async fn store_flags(&mut self, folder: &str, uids: &[u32], add: u8, rem: u8) -> Result<()> {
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
        let (fid, mailbox) = self.mailbox(folder)?;
        for &uid in uids {
            self.change(
                Method::PATCH,
                &["mailFolders", &mailbox, "messages", &self.rid(fid, uid)?],
                Some(&patch),
            )
            .await?;
        }
        Ok(())
    }

    async fn store_keywords(
        &mut self,
        folder: &str,
        uids: &[u32],
        add: &[String],
        rem: &[String],
    ) -> Result<()> {
        let (fid, mailbox) = self.mailbox(folder)?;
        for &uid in uids {
            let id = self.rid(fid, uid)?;
            let mut url = endpoint(&["mailFolders", &mailbox, "messages", &id])?;
            url.query_pairs_mut().append_pair("$select", "categories");
            let (_, v) = self
                .graph
                .call(Method::GET, url.as_str(), None, None)
                .await?;
            let mut names: Vec<String> = serde_json::from_value(v["categories"].clone())?;
            names.retain(|n| !rem.contains(n));
            for n in add {
                if !names.contains(n) {
                    names.push(n.clone());
                }
            }
            self.graph
                .call(
                    Method::PATCH,
                    endpoint(&["mailFolders", &mailbox, "messages", &id])?.as_str(),
                    Some(&json!({"categories":names})),
                    v["@odata.etag"].as_str(),
                )
                .await?;
        }
        Ok(())
    }

    async fn move_msg(&mut self, folder: &str, uid: u32, to: &str) -> Result<()> {
        let (fid, mailbox) = self.mailbox(folder)?;
        self.change(
            Method::POST,
            &[
                "mailFolders",
                &mailbox,
                "messages",
                &self.rid(fid, uid)?,
                "move",
            ],
            Some(&json!({"destinationId":self.mailbox(to)?.1})),
        )
        .await?;
        Ok(())
    }

    async fn delete_msg(&mut self, folder: &str, uid: u32) -> Result<()> {
        let (fid, mailbox) = self.mailbox(folder)?;
        let id = self.rid(fid, uid)?;
        let mut url = endpoint(&["mailFolders", &mailbox, "messages", &id])?;
        url.query_pairs_mut()
            .append_pair("$select", "parentFolderId");
        let current = match self.graph.call(Method::GET, url.as_str(), None, None).await {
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
                Method::POST,
                endpoint(&["messages", &id, "permanentDelete"])?.as_str(),
                None,
                current["@odata.etag"].as_str(),
            )
            .await
        {
            Err(e) if is_not_found(&e) => Ok(()),
            result => result.map(|_| ()),
        }
    }

    async fn delete_msgs(&mut self, folder: &str, uids: &[u32]) -> Result<()> {
        for &uid in uids {
            self.delete_msg(folder, uid).await?;
        }
        Ok(())
    }

    async fn create_folder(&mut self, parent: Option<&str>, name: &str, _: &str) -> Result<()> {
        let url = if let Some(n) = parent {
            endpoint(&["mailFolders", &self.mailbox(n)?.1, "childFolders"])?
        } else {
            endpoint(&["mailFolders"])?
        };
        self.graph
            .call(
                Method::POST,
                url.as_str(),
                Some(&json!({"displayName":name})),
                None,
            )
            .await?;
        Ok(())
    }
    async fn rename_folder(&mut self, folder: &str, name: &str, _: &str) -> Result<()> {
        self.change(
            Method::PATCH,
            &["mailFolders", &self.mailbox(folder)?.1],
            Some(&json!({"displayName":name})),
        )
        .await?;
        Ok(())
    }
    async fn delete_folder(&mut self, folder: &str) -> Result<()> {
        self.change(
            Method::DELETE,
            &["mailFolders", &self.mailbox(folder)?.1],
            None,
        )
        .await?;
        Ok(())
    }

    async fn append(&mut self, folder: &str, raw: &[u8], _: u8, _: i64) -> Result<()> {
        use base64::Engine;
        let (_, mb) = self.mailbox(folder)?;
        let url = endpoint(&["mailFolders", &mb, "messages"])?;
        let mime = base64::engine::general_purpose::STANDARD.encode(raw);
        self.graph
            .call_raw(
                Method::POST,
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
    chrono::DateTime::parse_from_rfc3339(v.as_str()?)
        .ok()
        .map(|dt| dt.timestamp())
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
    let property = |id: &str| {
        v["singleValueExtendedProperties"]
            .as_array()?
            .iter()
            .find(|p| p["id"].as_str().is_some_and(|k| k.eq_ignore_ascii_case(id)))?["value"]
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
    for h in v["internetMessageHeaders"].as_array().into_iter().flatten() {
        if h["name"].as_str().is_some_and(|n| {
            n.eq_ignore_ascii_case("References") || n.eq_ignore_ascii_case("In-Reply-To")
        }) {
            for id in h["value"].as_str().unwrap_or("").split_whitespace() {
                let id = id.trim_matches(['<', '>']);
                if h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case("In-Reply-To")) { parents.push(id); }
                if !refs.contains(&id) {
                    refs.push(id);
                }
            }
        }
    }
    Ok(Header {
        uid,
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

async fn sync_folder(
    ctx: &Ctx,
    remote: &mut GraphRemote,
    store: &mut Store,
    folder: &Folder,
    fid: i64,
) -> Result<()> {
    let key = format!("graph.delta.{fid}.{}", folder.id);
    let policy = format!("{:?}", ctx.acct.sync.headers);
    let policy_key = format!("graph.window.{fid}.{}", folder.id);
    let mut cursor = if store.folder_state(fid)?.uidvalidity != 0
        && store.state(&ctx.acct.name, &policy_key)?.as_deref() == Some(&policy)
    {
        store.state(&ctx.acct.name, &key)?
    } else {
        None
    };
    let mut fresh = cursor.is_none();
    let mut url = endpoint(&["mailFolders", &folder.id, "messages", "delta"])?;
    url.query_pairs_mut()
        .append_pair("$select", FIELDS)
        .append_pair("$expand", EXTENDED);
    let first = url.to_string();
    let mut next = cursor.take().unwrap_or_else(|| first.clone());
    let mut stale: HashSet<u32> = HashSet::new();
    if fresh {
        stale.extend(store.uids(fid)?.into_iter().filter(|&u| u > 0));
    }
    let mut visited = HashSet::new();
    let final_cursor = loop {
        ensure!(visited.insert(next.clone()), "Graph delta repeated a page");
        let page = match remote.graph.call(Method::GET, &next, None, None).await {
            Ok((_, v)) => v,
            Err(e)
                if !fresh
                    && e.downcast_ref::<reqwest::StatusCode>()
                        == Some(&reqwest::StatusCode::GONE) =>
            {
                fresh = true;
                stale = store.uids(fid)?.into_iter().filter(|&u| u > 0).collect();
                next = first.clone();
                visited.clear();
                continue;
            }
            Err(e) => return Err(e),
        };
        let entries = page["value"]
            .as_array()
            .context("Graph delta missing message list")?;
        let mut flags = Vec::new();
        let mut tags = Vec::new();
        let mut added = Vec::new();
        // Apply rows in page order, including a later removal of an earlier upsert.
        for m in entries {
            let id = required(m, "id")?;
            let existing = store.uid_for_existing(fid, id)?;
            if m.get("@removed").is_some() {
                if let Some(uid) = existing {
                    added.retain(|h: &Header| h.uid != uid);
                    flags.retain(|(u, _)| *u != uid);
                    tags.retain(|(u, _)| *u != uid);
                    store.delete_uids(fid, &[uid])?;
                    store.drop_rid(fid, uid)?;
                    stale.remove(&uid);
                }
                continue;
            }
            let full;
            let msg = if m["receivedDateTime"].is_null() || m["isRead"].is_null() {
                let mut url = endpoint(&["mailFolders", &folder.id, "messages", id])?;
                url.query_pairs_mut()
                    .append_pair("$select", FIELDS)
                    .append_pair("$expand", EXTENDED);
                match remote
                    .graph
                    .call(Method::GET, url.as_str(), None, None)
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
            stale.remove(&uid);
            flags.push((uid, h.flags));
            tags.push((uid, h.keywords.clone()));
            if existing.is_some() && h.flags & store::DRAFT != 0 {
                // Draft contents can change on another device with the same immutable ID.
                if store
                    .ids_for_uids(fid, &[uid])?
                    .first()
                    .is_some_and(|id| store.file_path(*id).ok().flatten().is_some())
                {
                    let bytes = remote.fetch_full(fid, uid).await?;
                    store.store_body(fid, uid, &bytes)?;
                }
            }
            added.push(h);
        }
        if !added.is_empty() {
            store.insert_headers(fid, &added)?;
            store.refresh_graph_headers(fid, &added)?;
        }
        // Apply local edits after the final page, since a later page can remove the message.
        store.merge_flags(fid, &flags)?;
        store.merge_keywords(fid, &tags)?;
        if !entries.is_empty() {
            ctx.send(Event::Changed(fid));
        }
        match (page.get("@odata.nextLink"), page.get("@odata.deltaLink")) {
            (Some(Value::String(n)), None) => next = n.clone(),
            (None, Some(Value::String(d))) if crate::graph_contacts::on_graph(d, &base()) => {
                break d.clone();
            }
            _ => bail!("Invalid Graph delta continuation"),
        }
    };
    // A reset removes stale memberships only after a complete baseline was received.
    if !stale.is_empty() {
        let deleted: Vec<_> = stale.into_iter().collect();
        store.delete_uids(fid, &deleted)?;
        for uid in deleted {
            store.drop_rid(fid, uid)?;
        }
        ctx.send(Event::Changed(fid));
    }
    if fresh {
        store.relink(fid)?;
    }
    let flags = store.merge_flags(fid, &[])?;
    sync::push_flags(remote, store, fid, &folder.name, &flags).await?;
    let tags = store.merge_keywords(fid, &[])?;
    sync::push_keywords(remote, store, fid, &folder.name, &tags).await?;
    let mut state = store.folder_state(fid)?;
    state.uidvalidity = 1;
    store.set_folder_state(fid, state)?;
    store.flush()?;
    store.transaction(|s| {
        s.set_state(&ctx.acct.name, &policy_key, Some(&policy))?;
        s.set_state(&ctx.acct.name, &key, Some(&final_cursor))
    })?;
    Ok(())
}

async fn sync_once(ctx: &Ctx, kicks: &mut UnboundedReceiver<Kick>) -> Result<()> {
    let locks = ctx.paths.data_dir.join("graph-mail-sync");
    std::fs::create_dir_all(&locks)?;
    let _lock = loop {
        if let Some(lock) = store::lock_account(&locks, &ctx.acct.name)? {
            break lock;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    };
    let mut remote = GraphRemote::connect(&ctx.acct, &ctx.paths).await?;
    let folders = discover(&remote.graph).await?;
    let names: HashMap<_, _> = folders
        .iter()
        .map(|f| (f.id.as_str(), f.name.as_str()))
        .collect();
    let account = &ctx.acct.name;
    let mut store = Store::open(&ctx.paths)?;
    let paths: HashSet<_> = folders
        .iter()
        .map(|f| crate::maildir::folder_dir(account, &f.name, Some("/")))
        .collect();
    ensure!(
        paths.len() == folders.len(),
        "Graph folders collide in the local Maildir"
    );
    let retired: HashSet<_> = store
        .remote_folders(account)?
        .into_iter()
        .filter(|(_, _, id)| !names.contains_key(id.as_str()))
        .map(|(fid, _, _)| fid)
        .collect();
    if !retired.is_empty() {
        let keep = store
            .folders()?
            .into_iter()
            .filter(|f| f.account == *account && !retired.contains(&f.id))
            .map(|f| f.id)
            .collect::<Vec<_>>();
        store.retain_folders(account, &keep, &HashSet::new())?;
    }
    store.rename_jmap_folders(account, &names)?;
    let mut active = Vec::new();
    let mut keep = Vec::new();
    for f in &folders {
        if ctx.acct.sync.exclude.contains(&f.name) {
            continue;
        }
        let role = ctx.acct.folders.role(&f.name, f.role);
        let fid = store.upsert_folder(account, &f.name, Some("/"), role, true)?;
        store.set_folder_remote(fid, &f.id)?;
        active.push((f, fid));
        keep.push(fid);
    }
    store.retain_folders(account, &keep, &HashSet::new())?;
    active.sort_by_key(|(f, _)| f.role != Some("inbox"));
    ctx.send(Event::Folders);
    sync::push_local(ctx, &mut remote, &mut store).await?;
    for &(f, fid) in &active {
        sync_folder(ctx, &mut remote, &mut store, f, fid).await?;
    }
    crate::actions::apply_blocked(&mut remote, &mut store, account).await;
    crate::rules::apply_new(&mut remote, &mut store, &ctx.paths, account).await;
    let policy = &ctx.acct.sync;
    if policy.bodies != Window::None {
        for (folder, fid) in active {
            let key = format!("graph.body-policy.{fid}.{}", folder.id);
            let limits = format!("{:?}/{}", policy.attachments, policy.max_body_size);
            if store.state(account, &key)?.as_deref() != Some(&limits) {
                store.transaction(|s| {
                    s.retry_deferred_bodies(fid)?;
                    s.set_state(account, &key, Some(&limits))
                })?;
            }
            loop {
                let missing =
                    store.missing_bodies(fid, policy.bodies.since(), policy.max_body_size, 64)?;
                if missing.is_empty() {
                    break;
                }
                for (uid, _) in missing {
                    let result = async {
                        if let Attachments::UpTo(limit) = policy.attachments {
                            let id = remote.rid(fid, uid)?;
                            let mut url = endpoint(&["messages", &id, "attachments"])?;
                            url.query_pairs_mut().append_pair("$select", "id,size");
                            if remote
                                .graph
                                .pages(url.into())
                                .await?
                                .iter()
                                .any(|a| a["size"].as_u64().is_none_or(|s| s > limit))
                            {
                                return Ok(None);
                            }
                        }
                        remote.mime(fid, uid, policy.max_body_size).await
                    }
                    .await;
                    match result {
                        Ok(Some(raw)) => store.store_body(fid, uid, &raw)?,
                        Ok(None) => store.mark_body_unavailable(fid, &[uid])?,
                        Err(e) if is_not_found(&e) => store.mark_body_unavailable(fid, &[uid])?,
                        Err(e) => return Err(e),
                    }
                }
                store.flush()?;
                ctx.send(Event::Changed(fid));
                if !kicks.is_empty() {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn syncer(ctx: Ctx, mut kicks: UnboundedReceiver<Kick>, once: bool) {
    let mut attempt = 0;
    loop {
        ctx.status("syncing Microsoft Graph mail");
        let wait = match sync_once(&ctx, &mut kicks).await {
            Ok(()) => {
                attempt = 0;
                ctx.status("up to date");
                ctx.acct.sync.poll_interval
            }
            Err(e) => {
                ctx.error(format!("{e:#}"));
                let wait = sync::backoff(attempt);
                attempt += 1;
                wait
            }
        };
        if once {
            ctx.send(Event::Done(ctx.acct.name.clone()));
            return;
        }
        tokio::select! { k=kicks.recv()=>if k.is_none(){return}, _=tokio::time::sleep(wait)=>{} }
        while kicks.try_recv().is_ok() {}
    }
}
