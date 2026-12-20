//! Saved searches are shortcuts into the current mailbox's search field.
//! The empty account prefix keeps them separate from all real mail folders.
use super::*;
use thurn_core::{config::SavedSearch, folder_tree::Node};

fn key(folder: Option<&str>, search: Option<&str>) -> Vec<String> {
    let mut key = vec![String::new(), "searches".into()];
    if let Some(name) = folder {
        key.push(format!("folder:{name}"));
    }
    if let Some(name) = search {
        key.push(format!("query:{name}"));
    }
    key
}

pub(crate) fn is_search(key: &[String]) -> bool {
    matches!(key, [account, kind, ..] if account.is_empty() && kind == "searches")
}

pub(crate) fn append(nodes: &mut Vec<Node>, cfg: &Config) {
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

impl Gui {
    pub(crate) fn selected_search_folder(&self) -> Option<String> {
        let node = self.folders.selected()?;
        if !is_search(&node.key) {
            return None;
        }
        node.key.get(2)?.strip_prefix("folder:").map(str::to_owned)
    }

    // Once edited, the live query no longer represents the saved shortcut.
    // Show its underlying mailbox again so a single click can reapply it.
    pub(crate) fn leave_saved_search(&self) {
        if self.folder_state.restoring.get()
            || !self
                .folders
                .selected()
                .is_some_and(|n| is_search(&n.key) && n.special.as_deref() == Some("query"))
        {
            return;
        }
        self.folder_state.restoring.set(true);
        match self.view.get() {
            View::Unified(u) => self.folders.select_key(&u.key()),
            View::Flagged(color) => self.folders.select_key(&flagged::key(color)),
            View::Vip(id) => self.folders.select_key(&vip::key(id)),
            View::Folder(id) => {
                self.folders.select_folder(id);
            }
        }
        self.folder_state.restoring.set(false);
    }

    pub(crate) fn move_search(self: &Rc<Self>, name: &str, folder: Option<&str>) {
        let selected = self.folders.selected().is_some_and(|n| {
            is_search(&n.key) && n.special.as_deref() == Some("query") && n.label == name
        });
        match thurn_core::accounts::move_search(&self.paths.config_file, name, folder) {
            Ok(cfg) => {
                self.update_searches(cfg);
                // Reveal the result even when the destination was collapsed.
                // Moving an inactive shortcut must not run its query.
                self.folder_state.restoring.set(true);
                self.folders.reveal_key(&key(folder, Some(name)), selected);
                self.folder_state.restoring.set(false);
            }
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }

    pub(crate) fn open_search(&self, name: &str) {
        let cfg = self.cfg();
        let Some(s) = cfg.searches.iter().find(|s| s.name == name) else {
            return;
        };
        self.folder_state.restoring.set(true);
        let folder = s.folder.as_ref().filter(|f| cfg.search_folders.contains(f));
        self.folders
            .select_key(&key(folder.map(String::as_str), Some(name)));
        for (toggle, _) in &self.toggles {
            toggle.set_active(false);
        }
        self.search.set_text(&s.query);
        self.folder_state.restoring.set(false);
        if self
            .rows
            .context
            .borrow()
            .as_ref()
            .is_none_or(|(_, q)| *q != self.query())
        {
            self.reload_rows();
        }
    }

    pub(super) fn show_search_folder(&self, folder: Option<&str>) {
        self.folders.select_key(&key(folder, None));
    }

    pub(crate) fn search_menu(self: &Rc<Self>, pop: &gtk::Popover, node: &Node) -> gtk::Box {
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let action = |label: &str, run: GuiAction| {
            let button = gtk::Button::builder()
                .label(label)
                .css_classes(["flat"])
                .build();
            if let Some(text) = button.child().and_downcast::<gtk::Label>() {
                text.set_xalign(0.);
            }
            let (g, pop) = (self.weak.clone(), pop.downgrade());
            button.connect_clicked(move |_| {
                if let Some(p) = pop.upgrade() {
                    p.popdown();
                }
                if let Some(g) = g.upgrade() {
                    run(&g);
                }
            });
            menu.append(&button);
        };
        let name = node.label.clone();
        match node.special.as_deref() {
            Some("query") => {
                let Some(saved) = self.cfg().searches.iter().find(|s| s.name == name).cloned()
                else {
                    return menu;
                };
                let edit = saved.clone();
                action(
                    "Edit Search…",
                    Box::new(move |g| g.search_editor(Some(&edit.name), &edit)),
                );
                let copy = SavedSearch {
                    name: format!("{} copy", saved.name),
                    ..saved
                };
                action(
                    "Duplicate Search…",
                    Box::new(move |g| g.search_editor(None, &copy)),
                );
                action(
                    "Delete Search…",
                    Box::new(move |g| {
                        let (weak, key) = (g.weak.clone(), name.clone());
                        dialogs::confirm(
                            g.window.upcast_ref(),
                            &format!("Delete “{name}”?"),
                            "Messages will stay in their mailboxes.",
                            "Delete",
                            move || {
                                if let Some(g) = weak.upgrade() {
                                    g.forget_search(&key);
                                }
                            },
                        );
                    }),
                );
            }
            Some("search-folder") => {
                let folder = name.clone();
                action(
                    "New Search…",
                    Box::new(move |g| g.create_search(Some(folder.clone()))),
                );
                let folder = name.clone();
                action(
                    "Rename Folder…",
                    Box::new(move |g| g.name_search_folder(Some(folder.clone()))),
                );
                action(
                    "Delete Folder…",
                    Box::new(move |g| g.delete_search_folder(&name)),
                );
            }
            _ => {
                action("New Search…", Box::new(|g| g.create_search(None)));
                action("New Folder…", Box::new(|g| g.name_search_folder(None)));
            }
        }
        menu
    }
}

#[test]
#[ignore = "requires isolated GTK"]
fn searches_tree_round_trip() -> anyhow::Result<()> {
    use crate::{
        live::tests::{test_mailboxes, wait},
        local_pim_test::find,
    };
    use thurn_core::accounts;
    let (_app, g, _db, first, second) = test_mailboxes()?;
    let loaded = |n| g.rows.load.borrow().is_none() && g.list.total() == n;
    wait(|| loaded(400));
    let file = &g.paths.config_file;
    let root = g.folders.node_at(2).unwrap();
    assert_eq!(root.key, key(None, None));
    let menu = g.search_menu(&gtk::Popover::new(), &root);
    let has_button = |name| {
        find(menu.upcast_ref(), &|b: &gtk::Button| {
            b.label().as_deref() == Some(name)
        })
        .is_some()
    };
    assert!(has_button("New Search…") && has_button("New Folder…"));
    assert!(g.folders.select_folder(first));
    wait(|| loaded(200));
    g.change_search_folder(None, Some("Work"));
    assert_eq!(g.selected_search_folder().as_deref(), Some("Work"));
    g.new_saved_search();
    let dialog = gtk::Window::list_toplevels()
        .into_iter()
        .find(|w| {
            w.downcast_ref::<gtk::Window>()
                .is_some_and(|w| w.title().as_deref() == Some("New Saved Search"))
        })
        .unwrap();
    assert_eq!(
        find(&dialog, &|_: &gtk::DropDown| true).unwrap().selected(),
        1
    );
    find(&dialog, &|e: &gtk::Entry| e.placeholder_text().is_none())
        .unwrap()
        .set_text("Receipts");
    find(&dialog, &|e: &gtk::Entry| e.placeholder_text().is_some())
        .unwrap()
        .set_text("subject:Receipt");
    find(&dialog, &|b: &gtk::Button| {
        b.label().as_deref() == Some("Save")
    })
    .unwrap()
    .emit_clicked();
    wait(|| loaded(0));
    assert_eq!(g.folders.selected().unwrap().label, "Receipts");
    g.search.set_text("");
    wait(|| loaded(200));
    assert_eq!(g.folders.selected().unwrap().folder, Some(first));
    g.update_searches(accounts::add_search(file, "Read", "is:read")?);
    g.folders.select_key(&key(Some("Work"), Some("Receipts")));
    wait(|| loaded(0));
    assert_eq!(g.view.get(), View::Folder(first));
    assert_eq!(g.search.text(), "subject:Receipt");
    assert!(g.command_folder().is_none());
    g.folders.select_key(&key(None, Some("Read")));
    wait(|| loaded(200));
    assert_eq!(g.search.text(), "is:read");
    assert!(g.folders.select_folder(second));
    wait(|| loaded(200));
    assert_eq!(g.query(), "is:read");
    g.change_search_folder(Some("Work"), Some("Business"));
    g.folders.expand_all(false);
    let star = g.saved_btn.popover().unwrap();
    find(star.upcast_ref(), &|b: &gtk::Button| {
        b.label().as_deref() == Some("Business › Receipts")
    })
    .unwrap()
    .emit_clicked();
    wait(|| loaded(0));
    assert_eq!(g.selected_search_folder().as_deref(), Some("Business"));
    assert_eq!(g.view.get(), View::Folder(second));

    // Exercise the sidebar controller with actual row positions. Moving an
    // inactive search should leave the current mail view and query alone.
    let view = &g.folders.view;
    let gesture = view
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
        .filter_map(|c| c.downcast::<gtk::GestureDrag>().ok())
        .find(|c| c.name().as_deref() == Some("sidebar-drag"))
        .unwrap();
    let drag = |from: &str, to: &str| {
        let center = |name: &str| {
            let label = find(view.upcast_ref(), &|l: &gtk::Label| {
                l.is_mapped() && l.text() == name
            })?;
            let bounds = label.compute_bounds(view)?;
            (bounds.height() > 0.).then_some(f64::from(bounds.y() + bounds.height() / 2.))
        };
        wait(|| center(from).is_some() && center(to).is_some());
        let y = center(from).unwrap();
        let dy = center(to).unwrap() - y;
        gesture.emit_by_name::<()>("drag-begin", &[&120f64, &y]);
        gesture.emit_by_name::<()>("drag-update", &[&0f64, &dy]);
        gesture.emit_by_name::<()>("drag-end", &[&0f64, &dy]);
    };
    drag("Read", "Business");
    assert_eq!(
        Config::existing(file)?.searches[1].folder.as_deref(),
        Some("Business")
    );
    assert_eq!(g.folders.selected().unwrap().label, "Receipts");
    assert_eq!(g.query(), "subject:Receipt");
    drag("Receipts", "Searches");
    assert!(Config::existing(file)?.searches[0].folder.is_none());
    assert_eq!(
        g.folders.selected().unwrap().key,
        key(None, Some("Receipts"))
    );
    drag("Receipts", "Read");
    drag("Receipts", "All Inboxes");
    assert!(Config::existing(file)?.searches[0].folder.is_none());
    assert_eq!(g.view.get(), View::Folder(second));
    g.change_search_folder(Some("Business"), None);
    assert!(
        Config::existing(file)?
            .searches
            .iter()
            .all(|s| s.folder.is_none())
    );
    g.folders.select_key(&key(None, Some("Receipts")));
    assert_eq!(g.folders.selected().unwrap().label, "Receipts");
    g.forget_search("Receipts");
    assert_eq!(g.cfg().searches.len(), 1);
    assert_eq!(g.cfg().searches[0].name, "Read");
    Ok(())
}
