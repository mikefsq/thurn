//! Account order in the sidebar.
use crate::folder_tree::Node;

pub fn sorted_roots(mut roots: Vec<Node>, order: &[String]) -> Vec<Node> {
    // Stable sort keeps new accounts in configuration order after saved ones.
    roots.sort_by_key(|node| {
        node.key
            .first()
            .filter(|name| !name.is_empty())
            .map(|name| order.iter().position(|n| n == name).unwrap_or(usize::MAX))
    });
    roots
}

pub fn relocate(order: &mut Vec<String>, source: &str, target: &str, after: bool) -> bool {
    let Some(from) = order.iter().position(|s| s == source) else {
        return false;
    };
    let Some(to) = order.iter().position(|s| s == target) else {
        return false;
    };
    let slot = to + usize::from(after);
    let index = slot - usize::from(from < slot);
    if index == from {
        return false;
    }
    let account = order.remove(from);
    order.insert(index, account);
    true
}

#[test]
fn saved_order_pins_all_inboxes_and_appends_new_accounts_in_config_order() {
    let roots = ["", "new2", "a", "new1", "b"].map(|name| Node {
        key: if name.is_empty() {
            vec![]
        } else {
            vec![name.to_owned()]
        },
        label: name.to_owned(),
        depth: 0,
        folder: None,
        has_children: false,
        unread: 0,
        special: None,
    });
    let sorted = sorted_roots(roots.into(), &["b".into(), "removed".into(), "a".into()]);
    assert_eq!(
        sorted.iter().map(|n| n.label.as_str()).collect::<Vec<_>>(),
        ["", "b", "a", "new2", "new1"]
    );
}

#[test]
fn move_in_both_directions_and_ignore_unchanged_or_missing_rows() {
    let mut order = vec!["a".into(), "b".into(), "c".into(), "d".into()];
    assert!(relocate(&mut order, "a", "c", true));
    assert_eq!(order, ["b", "c", "a", "d"]);
    assert!(relocate(&mut order, "d", "b", false));
    assert_eq!(order, ["d", "b", "c", "a"]);
    assert!(!relocate(&mut order, "d", "b", false));
    assert!(!relocate(&mut order, "c", "b", true));
    assert!(!relocate(&mut order, "a", "a", true));
    assert!(!relocate(&mut order, "a", "missing", false));
    assert!(!relocate(&mut order, "missing", "a", false));
    assert_eq!(order, ["d", "b", "c", "a"]);
}
