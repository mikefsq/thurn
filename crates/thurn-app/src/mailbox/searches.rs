//! Saved searches are shortcuts into the current mailbox's search field.
//! The empty account prefix keeps them separate from all real mail folders.
use crate::{config::Config, folder_tree::Node};

pub fn key(folder: Option<&str>, search: Option<&str>) -> Vec<String> {
    let mut key = vec![String::new(), "searches".into()];
    if let Some(name) = folder {
        key.push(format!("folder:{name}"));
    }
    if let Some(name) = search {
        key.push(format!("query:{name}"));
    }
    key
}

pub fn is_search(key: &[String]) -> bool {
    matches!(key, [account, kind, ..] if account.is_empty() && kind == "searches")
}

pub fn append(nodes: &mut Vec<Node>, cfg: &Config) {
    let root = nodes
        .iter()
        .skip(1)
        .position(|n| n.depth == 0)
        .map_or(nodes.len(), |i| i + 1);
    let mut entries = Vec::new();
    let mut add = |label: &str, folder: Option<&str>, query: Option<&str>, children| {
        let key = key(folder, query);
        entries.push(Node {
            depth: key.len() - 2,
            key,
            label: label.into(),
            folder: None,
            special: Some(
                if query.is_some() {
                    "query"
                } else if folder.is_some() {
                    "search-folder"
                } else {
                    "searches"
                }
                .into(),
            ),
            has_children: children,
            unread: 0,
        });
    };
    add(
        "Searches",
        None,
        None,
        !cfg.search_folders.is_empty() || !cfg.searches.is_empty(),
    );
    for folder in &cfg.search_folders {
        let mut children = cfg
            .searches
            .iter()
            .filter(|s| s.folder.as_ref() == Some(folder))
            .peekable();
        add(folder, Some(folder), None, children.peek().is_some());
        for s in children {
            add(&s.name, Some(folder), Some(&s.name), false);
        }
    }
    // Keep hand-edited searches accessible if their folder is missing.
    for s in &cfg.searches {
        if s.folder
            .as_ref()
            .is_none_or(|f| !cfg.search_folders.contains(f))
        {
            add(&s.name, None, Some(&s.name), false);
        }
    }
    nodes.splice(root..root, entries);
}
