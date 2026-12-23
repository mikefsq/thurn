//! Flagged is a view over real mailboxes. Colors are local annotations.
use super::{View, searches};
use crate::{config::Config, folder_tree::Node, store::{FlagColor, Folder}};
use std::collections::HashSet;

pub fn key(color: Option<FlagColor>) -> Vec<String> {
    let mut key = vec![String::new(), "flagged".into()];
    if let Some(color) = color {
        key.push(color.name().into());
    }
    key
}

pub fn node(key: &[String]) -> Option<View> {
    match key {
        [a, role] if a.is_empty() && role == "flagged" => Some(View::Flagged(None)),
        [a, role, name] if a.is_empty() && role == "flagged" => {
            Some(View::Flagged(Some(FlagColor::named(name)?)))
        }
        _ => None,
    }
}

pub fn folders(folders: &[Folder], cfg: &Config) -> Vec<i64> {
    let enabled: HashSet<_> = cfg.mailbox_names().collect();
    folders.iter().filter(|f| f.selectable && enabled.contains(f.account.as_str())
        && !matches!(f.special.as_deref(), Some("trash" | "junk" | "templates" | "all" | "flagged")))
        .map(|f| f.id).collect()
}

pub fn append(nodes: &mut Vec<Node>, counts: [i64; FlagColor::ALL.len()], view: View) {
    let at = nodes.iter().position(|n| searches::is_search(&n.key)).unwrap_or(nodes.len());
    // Keep an empty selected color in place when its last message is unflagged.
    let colors = FlagColor::ALL.into_iter().filter(|&color| {
        counts[color as usize] > 0 || view == View::Flagged(Some(color))
    });
    let total = counts.iter().sum();
    let root = Node {
        key: key(None), label: "Flagged".into(), unread: total, folder: None,
        special: Some("flagged".into()), depth: 0,
        has_children: total > 0 || matches!(view, View::Flagged(Some(_))),
    };
    nodes.splice(at..at, std::iter::once(root).chain(colors.map(|color| Node {
        key: key(Some(color)), label: color.name().into(), unread: counts[color as usize],
        folder: None, special: Some("flagged".into()), depth: 1, has_children: false,
    })));
}
