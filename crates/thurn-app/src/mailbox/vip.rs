//! A VIP is a local preference, never a sender authentication result.
use super::searches;
use crate::{config::Config, folder_tree::Node, store::{self, Folder}};
use std::collections::HashSet;

pub fn key(id: i64) -> Vec<String> {
    let mut key = vec![String::new(), "vip".into()];
    if id != 0 { key.push(id.to_string()); }
    key
}

pub fn node(key: &[String]) -> Option<i64> {
    match key {
        [a, role] if a.is_empty() && role == "vip" => Some(0),
        [a, role, id] if a.is_empty() && role == "vip" => id.parse().ok(),
        _ => None,
    }
}

pub fn folders(folders: &[Folder], cfg: &Config) -> Vec<i64> {
    let enabled: HashSet<_> = cfg.mailbox_names().collect();
    folders.iter().filter(|f| f.selectable && enabled.contains(f.account.as_str())
        && !matches!(f.special.as_deref(), Some("sent" | "drafts" | "trash" | "junk" | "templates" | "all")))
        .map(|f| f.id).collect()
}

pub fn append(nodes: &mut Vec<Node>, vips: &[store::Vip]) {
    if vips.is_empty() { return; }
    let at = nodes.iter().position(|n| searches::is_search(&n.key)).unwrap_or(nodes.len());
    let entry = |id, label, unread| Node {
        key: key(id), label, unread, folder: None, special: Some("vip".into()),
        depth: usize::from(id != 0), has_children: id == 0,
    };
    let root = entry(0, "VIP".into(), vips.iter().map(|v| v.unread).sum());
    nodes.splice(at..at, std::iter::once(root).chain(vips.iter().map(|v| entry(v.id, v.address.clone(), v.unread))));
}
