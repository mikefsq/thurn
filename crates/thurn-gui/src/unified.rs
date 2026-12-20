//! Combined views are projections of real folders. They never own messages
//! and are never destinations for moves or account operations.
use super::*;
use thurn_core::folder_tree::Node;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) struct Unified {
    pub role: &'static str,
    pub label: &'static str,
}

pub(super) const INBOX: Unified = Unified {
    role: "inbox",
    label: "All Inboxes",
};
const CHILDREN: &[Unified] = &[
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

pub(super) fn build(cfg: &Config, folders: &[Folder], excluded: &HashSet<String>) -> Vec<Node> {
    let mut nodes = thurn_core::folder_tree::build(cfg, folders);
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

impl Gui {
    pub(super) fn unified_menu(&self) -> gtk::Box {
        let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let heading = gtk::Label::builder()
            .label("Included accounts")
            .xalign(0.)
            .css_classes(["heading"])
            .build();
        body.append(&heading);
        let checks = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&checks)
            .hscrollbar_policy(gtk::PolicyType::Never)
            // Allow wheel and keyboard navigation if the accounts exceed the display.
            .vscrollbar_policy(gtk::PolicyType::External)
            .propagate_natural_height(true)
            .build();
        body.append(&scroll);
        let cfg = self.cfg();
        let order = self.folders.account_order.borrow();
        let mut accounts: Vec<_> = cfg.mailbox_names().collect();
        accounts.sort_by_key(|key| order.iter().position(|n| n == key).unwrap_or(usize::MAX));
        for name in accounts {
            let check = gtk::CheckButton::with_label(cfg.account_label(name));
            check.set_active(!self.folder_state.excluded.borrow().contains(name));
            let weak = self.weak.clone();
            let key = name.to_owned();
            check.connect_toggled(move |check| {
                let Some(g) = weak.upgrade() else { return };
                let mut excluded = g.folder_state.excluded.borrow_mut();
                if check.is_active() {
                    excluded.remove(&key);
                } else {
                    excluded.insert(key.clone());
                }
                drop(excluded);
                if let Some(row) = check.parent() {
                    update_checks(&row);
                }
                g.rebuild_sidebar();
                if matches!(g.view.get(), View::Unified(_)) {
                    g.reload_rows();
                }
                g.save_state();
            });
            checks.append(&check);
        }
        update_checks(checks.upcast_ref());
        body
    }
}

// Keep the final included account checked. The menu stays open for multiple edits.
fn update_checks(parent: &gtk::Widget) {
    let checks = || {
        std::iter::successors(parent.first_child(), |w| w.next_sibling())
            .filter_map(|w| w.downcast::<gtk::CheckButton>().ok())
    };
    let multiple = checks().filter(|c| c.is_active()).count() > 1;
    for c in checks() {
        c.set_sensitive(multiple || !c.is_active());
    }
}

#[test]
#[ignore = "requires isolated GTK"]
fn unified_folders_share_account_choices() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    let (_app, g, db, first, second) = test_mailboxes()?;
    let loaded = |n| g.rows.load.borrow().is_none() && g.list.total() == n;
    wait(|| loaded(400));
    let add = |folder, uid| {
        db.insert_headers(
            folder,
            &[store::parse_header(
                uid,
                b"Subject: Receipt\r\n\r\n",
                Some(uid as i64),
                40,
                0,
            )],
        )
    };
    add(first, 201)?;
    add(second, 201)?;
    let sent = db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    let other = db.upsert_folder("second", "Sent Items", None, Some("sent"), true)?;
    add(sent, 1)?;
    add(other, 1)?;
    add(other, 2)?;
    for role in ["drafts", "junk", "trash", "archive"] {
        db.upsert_folder("second", role, None, Some(role), true)?;
    }
    g.apply_folders(db.folders()?);
    assert_eq!(g.folders.inbox_unread(), 2);
    assert!(g.folders.collapsed().contains(&INBOX.key()));
    let margin = |position| {
        crate::local_pim_test::find(g.folders.view.upcast_ref(), &|w: &gtk::TreeExpander| {
            w.is_mapped() && w.list_row().is_some_and(|r| r.position() == position)
        })
        .and_then(|w| w.parent())
        .map(|row| row.margin_top())
    };
    wait(|| margin(2) == Some(8) && margin(3) == Some(8));
    assert_eq!(margin(1), Some(0));
    assert_eq!(g.folders.node_at(1).unwrap().label, "Flagged");
    assert_eq!(g.folders.node_at(2).unwrap().label, "Searches");
    for u in CHILDREN {
        g.folders.select_key(&u.key());
        assert_eq!(g.view.get(), View::Unified(*u));
        assert!(g.command_folder().is_none());
    }
    let combined = Unified::child("sent").unwrap();
    g.folders.select_key(&combined.key());
    wait(|| loaded(3));
    assert_eq!(g.view_folders(), [sent, other]);
    g.folders.expand_all(false);
    assert!(g.folders.selected().is_none());
    g.folders.expand_all(true);
    wait(|| margin(CHILDREN.len() as u32 + 2) == Some(8));
    assert_eq!(margin(CHILDREN.len() as u32 + 3), Some(8));
    assert_eq!(margin(1), Some(0)); // Sent belongs to the combined group.
    assert_eq!(g.folders.selected().unwrap().key, combined.key());
    assert_eq!(g.view.get(), View::Unified(combined));
    let menu = g.unified_menu();
    let check = |name| {
        crate::local_pim_test::find(menu.upcast_ref(), &|c: &gtk::CheckButton| {
            c.label().as_deref() == Some(name)
        })
        .unwrap()
    };
    let a = check("first");
    let b = check("second");
    assert!(a.is_active() && b.is_active());
    b.set_active(false);
    wait(|| loaded(1));
    assert_eq!(g.view_folders(), [sent]);
    assert_eq!(g.folders.inbox_unread(), 1);
    assert!(!a.is_sensitive());
    let saved = UiState::load(&g.state_path);
    assert!(saved.excluded_accounts.contains("second"));
    assert_eq!(saved.unified, Some(combined));
    assert!(!saved.collapsed.contains(&INBOX.key()));
    g.search.set_text("subject:Receipt");
    g.folders.select_key(&INBOX.key());
    wait(|| {
        loaded(1)
            && g.view.get() == View::Unified(INBOX)
            && g.rows
                .context
                .borrow()
                .as_ref()
                .is_some_and(|(_, q)| q == "subject:Receipt")
    });
    assert_eq!(g.view_folders(), [first]);
    assert!(g.folders.select_folder(second));
    wait(|| loaded(1));
    assert_eq!(g.view.get(), View::Folder(second));
    g.folders.select_key(&INBOX.key());
    b.set_active(true);
    wait(|| loaded(2));
    assert_eq!(g.folders.inbox_unread(), 2);
    assert!(a.is_sensitive());
    g.search.set_text("");
    wait(|| loaded(402));
    Ok(())
}
