//! Shared delete, archive, and move operations. Update the server first, then move the
//! local file to avoid downloading it again. Deleting from Trash is permanent.

pub mod archive;

use crate::Paths;
use crate::config::{Account, Config, LocalMailbox};
use crate::store::Store;
use crate::sync::Remote;
use anyhow::{Context, Result, bail};

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Trash,
    Archive,
    Junk,
    Folder(String),
    /// Permanently delete a superseded message, including a draft outside Trash.
    Delete,
}

impl Target {
    pub(crate) fn moved_to(&self, name: &str) -> String {
        match self {
            Self::Trash => "moved to Trash".into(),
            Self::Junk => "moved to Spam".into(),
            Self::Archive => "archived".into(),
            Self::Delete => "deleted".into(),
            Self::Folder(_) => format!("moved to {name}"),
        }
    }
}

// Serialize direct commands with the archive worker and account removal. Recheck the
// attachment under the lock so a settings change cannot redirect an old command.
fn lock_local(paths: &Paths, local: &LocalMailbox) -> Result<crate::store::AccountLock> {
    let lock = crate::store::lock_account(&paths.data_dir, &local.name)?.context("Local Maildir is busy. Try again when indexing finishes.")?;
    anyhow::ensure!(Config::existing(&paths.config_file)?.local.contains(local), "Local Maildir account changed");
    crate::store::local::validate_root(paths, &local.path)?;
    Ok(lock)
}

/// Move new mail from blocked senders to Spam, where the filter can learn from it. Log failures
/// and continue.
pub(crate) async fn apply_blocked<R: Remote>(remote: &mut R, store: &mut Store, account: &str) {
    let ids = match store.blocked_in_inbox(account) {
        Ok(ids) if !ids.is_empty() => ids,
        _ => return,
    };
    let Ok(Some((_, junk))) = store.special_folder(account, "junk") else {
        log::warn!(account; "blocked sender's mail stays: no Spam folder");
        return;
    };
    for id in ids {
        match apply(remote, store, account, id, &Target::Folder(junk.clone()), false).await {
            Ok(_) => log::info!(account, folder = junk; "Mail from a blocked sender moved"),
            Err(e) => log::warn!(account, detail:% = format_args!("{e:#}"); "Moving blocked mail failed"),
        }
    }
}

#[derive(Clone, Debug)]
pub enum FolderOp {
    /// An absent parent creates a top-level folder.
    Create { parent: Option<String>, name: String },
    /// Change only the final path component, preserving the parent folder.
    Rename { folder: String, name: String },
    Delete { folder: String },
    /// Permanently delete all messages in Trash or Junk.
    Empty { folder: String },
}

fn valid_name(name: &str, delim: &str) -> Result<()> {
    if name.trim().is_empty() || name != name.trim() {
        bail!("a folder name can't be empty or start or end with spaces");
    }
    if name.contains(delim) || name.contains(['*', '%']) {
        bail!("a folder name can't contain {delim:?}, * or %");
    }
    Ok(())
}

pub(crate) async fn folder_op<R: Remote>(remote: &mut R, store: &mut Store, account: &str, op: &FolderOp) -> Result<String> {
    let folders: Vec<_> = store.folders()?.into_iter().filter(|f| f.account == account).collect();
    let find = |n: &str| folders.iter().find(|f| f.name == n).with_context(|| format!("no folder {n:?}"));
    let any_delim = folders.iter().find_map(|f| f.delim.clone()).unwrap_or_else(|| "/".into());
    match op {
        FolderOp::Create { parent, name } => {
            let delim = match parent {
                Some(p) => find(p)?.delim.clone().unwrap_or(any_delim),
                None => any_delim,
            };
            valid_name(name, &delim)?;
            let full = parent.as_ref().map_or_else(|| name.clone(), |p| format!("{p}{delim}{name}"));
            if folders.iter().any(|f| f.name == full) {
                bail!("{full} already exists");
            }
            remote.create_folder(parent.as_deref(), name, &full).await?;
            Ok(format!("created {full}"))
        }
        FolderOp::Rename { folder, name } => {
            let f = find(folder)?;
            if f.special.as_deref() == Some("inbox") {
                bail!("the inbox can't be renamed");
            }
            let delim = f.delim.clone().unwrap_or(any_delim);
            valid_name(name, &delim)?;
            let full = folder.rsplit_once(delim.as_str()).map_or_else(|| name.clone(), |(p, _)| format!("{p}{delim}{name}"));
            if folders.iter().any(|f| f.name == full) {
                bail!("{full} already exists");
            }
            remote.rename_folder(folder, name, &full).await?;
            Ok(format!("renamed {folder} to {full}"))
        }
        FolderOp::Delete { folder } => {
            let f = find(folder)?;
            if let Some(role) = &f.special {
                bail!("{folder} is this account's {role} folder; it can't be deleted");
            }
            let delim = f.delim.clone().unwrap_or(any_delim);
            if folders.iter().any(|c| c.name.starts_with(&format!("{folder}{delim}"))) {
                bail!("{folder} has folders inside it; delete those first");
            }
            remote.delete_folder(folder).await?;
            Ok(format!("deleted the folder {folder}"))
        }
        FolderOp::Empty { folder } => {
            let f = find(folder)?;
            let msgs = store.uids_in(f.id)?;
            let uids: Vec<u32> = msgs.iter().map(|(_, u)| *u).filter(|u| *u > 0).collect();
            let mut captured = store.capture_uids(f.id, &uids, R::KIND)?;
            let targets = msgs.iter().filter(|(_, uid)| *uid > 0).map(|(id, uid)| {
                captured.remove(uid).filter(|t| t.id == *id).context("Folder changed before emptying")
            }).collect::<Result<Vec<_>>>()?;
            remote.delete_msgs(&targets).await?;
            for (id, _) in &msgs {
                store.discard(*id)?;
            }
            Ok(format!("{folder}: {} messages deleted", msgs.len()))
        }
    }
}

/// Mark local rows read and return the changed count. Wake the syncer to push flags.
pub fn mark_folder_read(store: &Store, paths: &Paths, cfg: &Config, account: &str, name: &str) -> Result<usize> {
    let local = cfg.local.iter().find(|l| l.name == account);
    let _lock = local.map(|l| lock_local(paths, l)).transpose()?;
    let folder = store.folder_named(account, name)?.with_context(|| format!("no folder {name} in {account}"))?;
    store.mark_folder_read(folder)
}

pub(crate) async fn apply<R: Remote>(remote: &mut R, store: &mut Store, account: &str, id: i64, target: &Target, explicit: bool) -> Result<String> {
    let loc = store.location(id)?.context("message no longer exists")?;
    if loc.account != account {
        bail!("message belongs to account {}", loc.account);
    }
    let source = store.capture(id, R::KIND)?.filter(|t| t.uid == loc.uid && t.name == loc.folder)
        .context("Message changed before the operation");
    if *target == Target::Delete {
        if loc.uid > 0 {
            remote.delete_msg(&source?).await?; // (0: never uploaded)
        }
        store.discard(id)?;
        return Ok("deleted".into());
    }
    let (to_fid, to_name) = match target {
        Target::Delete => unreachable!(),
        Target::Trash => store.special_folder(account, "trash")?.context("this account has no Trash folder")?,
        Target::Junk => store.special_folder(account, "junk")?.context("this account has no Spam folder")?,
        Target::Archive => store.special_folder(account, "archive")?.context("this account has no Archive folder")?,
        Target::Folder(name) => (store.folder_named(account, name)?.with_context(|| format!("no folder {name:?}"))?, name.clone()),
    };
    if to_name == loc.folder {
        if *target == Target::Trash {
            remote.delete_msg(&source?).await?;
            store.discard(id)?;
            return Ok("deleted permanently".into());
        }
        return Ok(format!("already in {to_name}"));
    }
    remote.move_msg(&source?, &to_name, explicit).await?;
    store.relocate(id, to_fid)?;
    Ok(target.moved_to(&to_name))
}

/// Deliver a CLI message to a configured archive using the same checks as drag and drop.
pub async fn to_local_archive(paths: &Paths, store: &Store, local: &LocalMailbox, folder: &str, id: i64, moving: bool) -> Result<()> {
    {
        let _lock = lock_local(paths, local)?;
        store.scan_local(local)?;
    }
    let destination = store.folders()?.into_iter()
        .find(|f| f.account == local.name && f.name == folder)
        .with_context(|| format!("No folder {folder} in {}", local.name))?;
    let row = store.row(id)?.context("Source message disappeared")?;
    archive::ArchiveTransfer { paths, store, destination: &destination, archive: local, moving }
        .transfer(&row).await?;
    let _lock = lock_local(paths, local).context("Message saved. Run sync to update the archive index")?;
    store.scan_local(local).context("Message saved. Run sync to update the archive index")?;
    Ok(())
}

/// Apply a CLI action to the indexed message in its owning mailbox.
pub async fn run(cfg: &Config, paths: &Paths, account: &str, id: i64, target: &Target) -> Result<String> {
    let mut store = Store::open(paths)?;
    if let Some(local) = cfg.local.iter().find(|l| l.name == account) {
        let _lock = lock_local(paths, local)?;
        return store.local_move(local, id, target);
    }
    let acct = cfg.account(account)?;
    if acct.receives_graph() {
        let mut r = crate::graph_inbox::GraphRemote::connect(acct, paths).await?;
        apply(&mut r, &mut store, &acct.name, id, target, true).await
    } else if acct.is_jmap() {
        let mut r = crate::jmap::JmapRemote::connect(acct, paths).await?;
        apply(&mut r, &mut store, &acct.name, id, target, true).await
    } else {
        let mut r = crate::sync::Link::connect(acct, paths).await?;
        apply(&mut r, &mut store, &acct.name, id, target, true).await
    }
}

/// An absent preference enables subscription filtering, including after an index rebuild.
pub fn subscribed_only(store: &Store, account: &str) -> bool {
    store.state(account, "subscribed_only").ok().flatten().as_deref() != Some("0")
}

pub fn set_subscribed_only(store: &Store, account: &str, on: bool) -> Result<()> {
    store.set_state(account, "subscribed_only", Some(if on { "1" } else { "0" }))
}

/// Always keep role folders for delivery and message actions. Treat an Inbox-only subscription
/// list as an unused subscription mechanism.
pub fn unsubscribed<'a>(all: &'a [(String, Option<&'a str>)], subscribed: &std::collections::HashSet<String>) -> std::collections::HashSet<&'a str> {
    let is_inbox = |n: &str| n.eq_ignore_ascii_case("INBOX");
    if !subscribed.iter().any(|n| !is_inbox(n)) {
        return Default::default();
    }
    // Users can deliberately unsubscribe from Gmail's All Mail and Starred folders.
    let needed = |r: &Option<&str>| r.is_some_and(|r| r != "all" && r != "flagged");
    all.iter().filter(|(n, role)| !needed(role) && !is_inbox(n) && !subscribed.contains(n)).map(|(n, _)| n.as_str()).collect()
}

#[derive(Clone, Debug)]
pub struct ServerFolder {
    /// The name as the server lists it (INBOX.Lists.rust, Lists/rust …).
    pub name: String,
    pub delim: Option<String>,
    pub subscribed: bool,
    /// True for selectable mailboxes. A hierarchy node can contain only children.
    pub selectable: bool,
    /// Use the JMAP mailbox ID for subscription requests.
    id: Option<String>,
}

/// Every folder on the server, subscribed or not.
pub async fn server_folders(acct: &Account, paths: &Paths) -> Result<Vec<ServerFolder>> {
    use futures::TryStreamExt;
    if acct.receives_graph() {
        return Ok(crate::graph_inbox::folders(acct, paths).await?.into_iter().map(|f|
            ServerFolder { name: f.name, delim: Some("/".into()), subscribed: true, selectable: true, id: Some(f.id) }).collect());
    }
    if acct.is_jmap() {
        let mut v: Vec<ServerFolder> = crate::jmap::all_mailboxes(acct, paths)
            .await?
            .into_iter()
            .map(|(name, id, subscribed)| ServerFolder { name, delim: Some("/".into()), subscribed, selectable: true, id: Some(id) })
            .collect();
    v.sort_by_key(|f| (!f.name.to_lowercase().starts_with("inbox"), f.name.to_lowercase()));
        return Ok(v);
    }
    let mut link = crate::sync::Link::connect(acct, paths).await?;
    let session = link.session();
    let all: Vec<async_imap::types::Name> = session.list(Some(""), Some("*")).await?.try_collect().await?;
    let sub: Vec<async_imap::types::Name> = session.lsub(Some(""), Some("*")).await?.try_collect().await?;
    let subscribed: std::collections::HashSet<&str> = sub.iter().map(|n| n.name()).collect();
    let mut v: Vec<ServerFolder> = all
        .iter()
        .map(|n| ServerFolder {
            name: n.name().to_string(),
            delim: n.delimiter().map(str::to_string),
            subscribed: subscribed.contains(n.name()) || n.name().eq_ignore_ascii_case("INBOX"),
            selectable: !n.attributes().iter().any(|a| matches!(a, async_imap::types::NameAttribute::NoSelect)),
            id: None,
        })
        .collect();
    v.sort_by_key(|f| (!f.name.to_lowercase().starts_with("inbox"), f.name.to_lowercase()));
    Ok(v)
}

/// Subscribe (true) or unsubscribe folders on the server.
pub async fn set_subscriptions(acct: &Account, paths: &Paths, changes: &[(ServerFolder, bool)]) -> Result<()> {
    anyhow::ensure!(!acct.receives_graph() || changes.is_empty(), "Graph mail folders do not support IMAP subscriptions");
    if changes.is_empty() { return Ok(()); }
    if acct.is_jmap() {
        let ids: Vec<(String, bool)> = changes.iter().filter_map(|(f, on)| Some((f.id.clone()?, *on))).collect();
        return crate::jmap::set_subscribed(acct, paths, &ids).await;
    }
    let mut link = crate::sync::Link::connect(acct, paths).await?;
    let session = link.session();
    for (f, on) in changes {
        if *on {
            session.subscribe(&f.name).await?;
        } else {
            session.unsubscribe(&f.name).await?;
        }
    }
    Ok(())
}

/// Refresh the folder listing after a successful CLI operation.
pub async fn run_folder(cfg: &Config, paths: &Paths, account: &str, op: &FolderOp) -> Result<String> {
    let mut store = Store::open(paths)?;
    if let Some(local) = cfg.local.iter().find(|l| l.name == account) {
        let _lock = lock_local(paths, local)?;
        store.scan_local(local)?;
        store.local_folder_action(local, op)?;
        store.scan_local(local)?;
        return Ok(match op {
            FolderOp::Create { name, .. } => format!("created {name}"),
            FolderOp::Rename { folder, name } => format!("renamed {folder} to {name}"),
            FolderOp::Delete { folder } => format!("deleted the folder {folder}"),
            FolderOp::Empty { folder } => format!("emptied {folder}"),
        });
    }
    let acct = cfg.account(account)?;
    if acct.receives_graph() {
        let mut r = crate::graph_inbox::GraphRemote::connect(acct, paths).await?;
        folder_op(&mut r, &mut store, &acct.name, op).await
    } else if acct.is_jmap() {
        let mut r = crate::jmap::JmapRemote::connect(acct, paths).await?;
        folder_op(&mut r, &mut store, &acct.name, op).await
    } else {
        let mut r = crate::sync::Link::connect(acct, paths).await?;
        folder_op(&mut r, &mut store, &acct.name, op).await
    }
}

/// Fetch the full message when its body or attachments are missing. Return false if already
/// complete.
pub async fn complete(acct: &Account, paths: &Paths, id: i64) -> Result<bool> {
    let store = Store::open(paths)?;
    use crate::store::IdentityKind;
    let kind = if acct.receives_graph() || acct.is_jmap() { IdentityKind::Remote } else { IdentityKind::Imap };
    if store.load_body(id)?.is_some() && !store.is_partial(id)? {
        return Ok(false);
    }
    anyhow::ensure!(store.account_of(id)?.as_deref() == Some(&acct.name), "Message is no longer in this account");
    let t = store.capture(id, kind)?.context("message no longer exists")?;
    let raw = if acct.receives_graph() {
        crate::graph_inbox::GraphRemote::connect(acct, paths).await?.fetch_message(&t).await?
    } else if acct.is_jmap() {
        crate::jmap::JmapRemote::connect(acct, paths).await?.fetch_message(&t).await?
    } else {
        crate::sync::Link::connect(acct, paths).await?.fetch_message(&t).await?
    };
    anyhow::ensure!(store.store_body_for(&t, &raw, false)?, "Message changed during download");
    store.flush()?;
    Ok(true)
}
