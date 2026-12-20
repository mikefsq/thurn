use super::*;
use thurn_core::folder_tree::Node;
use crate::dialogs::{ask_text, confirm};
use thurn_core::actions::FolderOp;

impl Gui {
    pub(crate) fn command_folder(&self) -> Option<Folder> {
        self.resolve_folder(self.folders.selected().as_ref())
    }

    fn resolve_folder(&self, node: Option<&Node>) -> Option<Folder> {
        let n = node?;
        let id = n.folder?;
        let account = n.key.first()?;
        self.store.folders().ok()?.into_iter().find(|f| f.id == id && &f.account == account)
    }

    // A popup owns its target. Navigation and keyboard commands continue to use
    // the actual selection, even if the tree refreshes while the menu is open.
    pub(super) fn folder_menu(self: &Rc<Self>, pop: &gtk::PopoverMenu, node: &Node) {
        let Some(account) = node.key.first() else { return };
        let group = gio::SimpleActionGroup::new();
        let edit = gio::Menu::new();
        let manage = gio::Menu::new();
        let action = |section: &gio::Menu, label: &str, name: &str, run: fn(&Rc<Self>, Option<&Node>)| {
            let target = node.clone();
            add_action(&group, self, name, move |g| run(g, Some(&target)));
            section.append(Some(label), Some(&format!("folder.{name}")));
        };
        if node.depth == 0 || node.folder.is_some() {
            action(&edit, "New Folder…", "new", Self::folder_new);
        }
        if node.folder.is_some() {
            if node.depth > 0 {
                action(&edit, "Rename Folder…", "rename", Self::folder_rename);
                action(&edit, "Delete Folder…", "delete", Self::folder_delete);
            }
            action(&manage, "Mark Folder Read", "read", Self::folder_mark_read);
            if let Some(role @ ("trash" | "junk")) = node.special.as_deref() {
                let label = if role == "trash" { "Empty Trash…" } else { "Empty Spam…" };
                action(&manage, label, "empty", |g, n| g.folder_empty(n, None));
            }
        }
        if self.cfg().account(account).is_ok() {
            action(&manage, "Subscriptions…", "subscriptions", |g, n| g.subscriptions_for(n));
        }
        if node.depth == 0 {
            let account = account.clone();
            add_action(&group, self, "settings", move |g| {
                settings::Settings::edit_connection(g, account.clone(), false);
            });
            manage.append(Some("Account Settings…"), Some("folder.settings"));
        }
        let scans = gio::Menu::new();
        self.scan_menu(&scans, Some(node));
        for (prefix, rescan) in [("scan", false), ("rescan", true)] {
            let account = account.clone();
            add_action(&group, self, &format!("{prefix}-account"), move |g| {
                g.start_scan(scans::Target::Account(account.clone()), rescan);
            });
            if let Some(id) = node.folder {
                add_action(&group, self, &format!("{prefix}-folder"), move |g| {
                    g.start_scan(scans::Target::Folder(id), rescan);
                });
            }
        }
        pop.insert_action_group("folder", Some(&group));
        pop.set_menu_model(Some(&menus::menu(&[edit, manage, scans,
            menus::section(&[("Expand All Folders", "win.folders-expand"), ("Collapse All Folders", "win.folders-collapse")]),
        ])));
    }

    fn folder_cmd(&self, account: &str, op: FolderOp) {
        self.engine.send(account, Cmd::Folder(op));
        self.set_status("working on the folder…", false);
    }

    pub(crate) fn folder_new(self: &Rc<Self>, node: Option<&Node>) {
        if node.is_some_and(|n| searches::tree::is_search(&n.key)) {
            return self.name_search_folder(None);
        }
        let parent = self.resolve_folder(node.filter(|n| n.depth > 0));
        if node.is_some_and(|n| n.depth > 0) && parent.is_none() {
            return self.set_status("Choose an existing parent folder", false);
        }
        let (account, parent_name) = match &parent {
            Some(f) => (f.account.clone(), Some(f.name.clone())),
            None => { let Some(account) = node.and_then(|n| n.key.first()).filter(|a| !a.is_empty()).cloned().or_else(|| self.mail_account_for(None)) else { return }; (account, None) },
        };
        let label = self.account_label(&account);
        let inside = parent_name.as_deref().map(|p| format!("A new folder inside {p} ({label}):")).unwrap_or_else(|| format!("A new folder in {label}:"));
        let g = Rc::downgrade(self);
        ask_text(self.window.upcast_ref(), "New Folder", &inside, "", "Create", move |name| {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&account, FolderOp::Create { parent: parent_name.clone(), name });
            }
        });
    }

    pub(crate) fn folder_rename(self: &Rc<Self>, node: Option<&Node>) {
        if let Some(n) = node && n.special.as_deref() == Some("search-folder") && searches::tree::is_search(&n.key) {
            return self.name_search_folder(Some(n.label.clone()));
        }
        let Some(f) = self.resolve_folder(node) else { return self.set_status("choose a folder first", false) };
        let delim = f.delim.clone().unwrap_or_else(|| "/".into());
        let leaf = f.name.rsplit(delim.as_str()).next().unwrap_or(&f.name).to_string();
        let g = Rc::downgrade(self);
        ask_text(self.window.upcast_ref(), "Rename Folder", &format!("New name for {} ({}):", f.name, self.account_label(&f.account)), &leaf, "Rename", move |name| {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&f.account, FolderOp::Rename { folder: f.name.clone(), name });
            }
        });
    }

    pub(crate) fn folder_delete(self: &Rc<Self>, node: Option<&Node>) {
        if let Some(n) = node && n.special.as_deref() == Some("search-folder") && searches::tree::is_search(&n.key) {
            return self.delete_search_folder(&n.label);
        }
        let Some(f) = self.resolve_folder(node) else { return self.set_status("choose a folder first", false) };
        let g = Rc::downgrade(self);
        let detail = if self.cfg().local.iter().any(|l| l.name == f.account) {
            "The local folder must be empty before it can be removed.".to_owned()
        } else { format!("{} and the {} messages in it are deleted on the server. This can't be undone.", f.name, f.total) };
        confirm(self.window.upcast_ref(), &format!("Delete the folder {} ({})?", f.name, self.account_label(&f.account)), &detail, "Delete Folder", move || {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&f.account, FolderOp::Delete { folder: f.name.clone() });
            }
        });
    }

    /// Empty Trash / Empty Spam: the folder right-clicked if it's one of
    /// those, else `role` of the selected account.
    pub(crate) fn folder_empty(self: &Rc<Self>, node: Option<&Node>, role: Option<&str>) {
        let f = match (self.resolve_folder(node), role) {
            (Some(f), None) => Some(f),
            (Some(f), Some(r)) => {
                let (_, name) = self.store.special_folder(&f.account, r).ok().flatten().unwrap_or_default();
                self.store.folders().ok().and_then(|all| all.into_iter().find(|x| x.account == f.account && x.name == name))
            }
            (None, _) => None,
        };
        let Some(f) = f else { return self.set_status("no such folder in this account", false) };
        if !matches!(f.special.as_deref(), Some("trash" | "junk")) {
            return self.set_status("only Trash and Spam can be emptied", false);
        }
        let g = Rc::downgrade(self);
        let detail = format!("Permanently delete {} messages from {} ({})?", f.total, f.name, self.account_label(&f.account));
        confirm(self.window.upcast_ref(), &format!("Empty {}?", f.name), &detail, "Empty", move || {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&f.account, FolderOp::Empty { folder: f.name.clone() });
            }
        });
    }

    pub(crate) fn folder_mark_read(self: &Rc<Self>, node: Option<&Node>) {
        let Some(f) = self.resolve_folder(node) else { return self.set_status("choose a folder first", false) };
        let (weak, paths, cfg) = (Rc::downgrade(self), self.paths.clone(), self.cfg());
        self.set_status("Marking folder read…", false);
        glib::spawn_future_local(async move {
            let name = f.name.clone();
            let result = gio::spawn_blocking(move || {
                let store = store::Store::open(&paths)?;
                thurn_core::actions::mark_folder_read(&store, &paths, &cfg, &f.account, &name)
            }).await;
            let Some(g) = weak.upgrade() else { return };
            match result {
                Ok(Ok(n)) => {
                    g.set_status(&format!("{}: {n} marked read", f.name), false);
                    g.engine.sync_now();
                }
                Ok(Err(e)) => g.set_status(&format!("{e:#}"), true),
                Err(_) => g.set_status("Could not mark the folder read", true),
            }
            g.reload_folders();
            g.refresh_rows();
        });
    }
}
