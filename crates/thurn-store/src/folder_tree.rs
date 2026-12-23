//! Shared folder tree. All Inboxes precedes the accounts. Each account row opens its
//! inbox. Special folders appear first, followed by other folders in alphabetical order.
//! Rows include unread counts.

use crate::config::Config;
use crate::store::Folder;
use std::collections::{BTreeMap, HashMap};

/// Depth-first display order keeps each subtree contiguous.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    /// Stable expansion key containing the account and path components. All Inboxes uses an empty
    /// key.
    pub key: Vec<String>,
    pub label: String,
    pub depth: usize,
    /// Synthetic rows, including intermediate path components, have no folder ID.
    pub folder: Option<i64>,
    pub has_children: bool,
    pub unread: i64,
    /// Folder role used to select an icon.
    pub special: Option<String>,
}

pub fn build(cfg: &Config, folders: &[Folder]) -> Vec<Node> {
    let rank = |f: Option<&Folder>| match f.and_then(|f| f.special.as_deref()) {
        Some("inbox") => 0,
        Some("drafts") => 1,
        Some("sent") => 2,
        Some("archive") => 3,
        Some("junk") => 4,
        Some("trash") => 5,
        _ => 6,
    };
    let inbox_unread = folders.iter().filter(|f| f.special.as_deref() == Some("inbox") && cfg.mailbox_names().any(|a| a == f.account)).map(|f| f.unread).sum();
    let mut tree = vec![Node {
        key: vec![],
        label: "All Inboxes".into(),
        depth: 0,
        folder: None,
        has_children: false,
        unread: inbox_unread,
        special: Some("inbox".into()),
    }];
    for account in cfg.mailbox_names() {
        // Some servers list children without listing their parent folder.
        let mut paths: BTreeMap<Vec<String>, Option<&Folder>> = BTreeMap::new();
        // The account row doubles as Inbox, so its children appear directly below it.
        let inbox = folders.iter().find(|f| f.account == account && f.special.as_deref() == Some("inbox"));
        let inbox_parts: Option<Vec<String>> = inbox.map(|f| match &f.delim {
            Some(d) if !d.is_empty() => f.name.split(d.as_str()).map(str::to_string).collect(),
            _ => vec![f.name.clone()],
        });
        for f in folders.iter().filter(|f| f.account == account) {
            let mut parts: Vec<String> = match &f.delim {
                Some(d) if !d.is_empty() => f.name.split(d.as_str()).map(str::to_string).collect(),
                _ => vec![f.name.clone()],
            };
            if inbox.is_some_and(|i| i.id == f.id) {
                continue;
            }
            if let Some(ip) = &inbox_parts
                && parts.len() > ip.len()
                && parts.starts_with(ip)
            {
                parts.drain(..ip.len());
            }
            for n in 1..parts.len() {
                paths.entry(parts[..n].to_vec()).or_insert(None);
            }
            paths.insert(parts, Some(f));
        }
        let mut entries: Vec<(Vec<String>, Option<&Folder>)> = paths.into_iter().collect();
        let top_rank: HashMap<String, i32> =
            entries.iter().filter(|(p, _)| p.len() == 1).map(|(p, f)| (p[0].clone(), rank(*f))).collect();
        entries.sort_by_cached_key(|(p, _)| {
            p.iter().enumerate().map(|(i, s)| (if i == 0 { top_rank[s] } else { 0 }, s.to_lowercase())).collect::<Vec<_>>()
        });
        let acct_key = vec![account.to_owned()];
        tree.push(Node {
            key: acct_key.clone(),
            label: cfg.account_label(account).to_owned(),
            depth: 0,
            folder: inbox.filter(|f| f.selectable).map(|f| f.id),
            has_children: !entries.is_empty(),
            unread: inbox.map_or(0, |f| f.unread),
            special: None,
        });
        for (i, (p, f)) in entries.iter().enumerate() {
            let has_children = entries.get(i + 1).is_some_and(|(n, _)| n.len() > p.len() && n.starts_with(p));
            let mut key = acct_key.clone();
            key.extend(p.iter().cloned());
            tree.push(Node {
                label: p.last().unwrap().clone(),
                depth: p.len(),
                folder: f.filter(|f| f.selectable).map(|f| f.id),
                has_children,
                unread: f.map_or(0, |f| f.unread),
                special: f.and_then(|f| f.special.clone()),
                key,
            });
        }
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: i64, name: &str, special: Option<&str>, unread: i64) -> Folder {
        Folder {
            id,
            account: "a".into(),
            name: name.into(),
            delim: Some(".".into()),
            special: special.map(str::to_string),
            selectable: true,
            total: 10,
            unread,
        }
    }

    #[test]
    fn account_line_is_the_inbox() {
        let cfg: Config = toml::from_str(
            "[[account]]\nname = \"a\"\n[[account.identity]]\naddress = \"me@a.example\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"x\"\n",
        )
        .unwrap();
        let tree = build(
            &cfg,
            &[folder(1, "INBOX", Some("inbox"), 7), folder(2, "INBOX.lists", None, 2), folder(3, "Sent", Some("sent"), 0)],
        );
        let acct = &tree[1];
        assert_eq!((acct.label.as_str(), acct.folder, acct.unread), ("a", Some(1), 7), "the account line opens the inbox");
        assert!(!tree.iter().any(|n| n.label == "INBOX"), "no separate INBOX line");
        let lists = tree.iter().find(|n| n.label == "lists").unwrap();
        assert_eq!((lists.depth, lists.key.clone()), (1, vec!["a".to_string(), "lists".to_string()]), "INBOX.lists moved up a level");
    }

    #[test]
    fn configured_roles_win() {
        let r = crate::config::FolderRoles { sent: Some("Sent Items".into()), ..Default::default() };
        assert_eq!(r.role("Sent Items", None), Some("sent"));
        assert_eq!(r.role("Sent", Some("sent")), None, "the detected Sent loses the role to the configured one");
        assert_eq!(r.role("Drafts", Some("drafts")), Some("drafts"), "roles not configured stay detected");
    }
}
