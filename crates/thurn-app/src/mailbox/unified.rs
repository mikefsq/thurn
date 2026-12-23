//! Combined views are projections of real folders. They never own messages
//! and are never destinations for moves or account operations.
use crate::{config::Config, folder_tree::{self, Node}, store::Folder};
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Unified {
    pub role: &'static str,
    pub label: &'static str,
}

pub const INBOX: Unified = Unified {
    role: "inbox",
    label: "All Inboxes",
};

pub const CHILDREN: &[Unified] = &[
    Unified {
        role: "sent",
        label: "Sent",
    },
    Unified {
        role: "drafts",
        label: "Drafts",
    },
    Unified {
        role: "junk",
        label: "Spam",
    },
    Unified {
        role: "trash",
        label: "Trash",
    },
    Unified {
        role: "archive",
        label: "Archive",
    },
];

impl Unified {
    // Empty account keys are reserved for the combined tree.
    pub fn key(self) -> Vec<String> {
        if self == INBOX {
            vec![]
        } else {
            vec![String::new(), self.role.into()]
        }
    }

    pub fn child(role: &str) -> Option<Self> {
        CHILDREN.iter().copied().find(|u| u.role == role)
    }

    pub fn from_node(node: &Node) -> Option<Self> {
        match node.key.as_slice() {
            [] => Some(INBOX),
            [account, role] if account.is_empty() => Self::child(role),
            _ => None,
        }
    }

    pub fn includes(self, folder: &Folder, excluded: &HashSet<String>) -> bool {
        folder.selectable
            && folder.special.as_deref() == Some(self.role)
            && !excluded.contains(&folder.account)
    }
}

pub fn build(cfg: &Config, folders: &[Folder], excluded: &HashSet<String>) -> Vec<Node> {
    let mut nodes = folder_tree::build(cfg, folders);
    let unread = |u: Unified| {
        folders
            .iter()
            .filter(|f| u.includes(f, excluded))
            .map(|f| f.unread)
            .sum()
    };
    nodes[0].unread = unread(INBOX);
    let children = CHILDREN
        .iter()
        .filter(|u| {
            folders
                .iter()
                .any(|f| f.selectable && f.special.as_deref() == Some(u.role))
        })
        .map(|u| Node {
            key: u.key(),
            label: u.label.into(),
            depth: 1,
            folder: None,
            has_children: false,
            unread: unread(*u),
            special: Some(u.role.into()),
        });
    nodes.splice(1..1, children);
    nodes[0].has_children = nodes.get(1).is_some_and(|n| n.depth == 1);
    nodes
}
