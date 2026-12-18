use super::*;
use crate::dialogs::{ask_text, confirm};
use thurn_core::actions::FolderOp;

impl Gui {
    /// The folder a folder command is about: the one selected in the folder
    /// pane (a right click selects it first).
    pub(crate) fn command_folder(&self) -> Option<Folder> {
        let id = self.folders.selected().and_then(|n| n.folder)?;
        self.store.folders().ok()?.into_iter().find(|f| f.id == id)
    }

    fn folder_cmd(&self, account: &str, op: FolderOp) {
        self.engine.send(account, Cmd::Folder(op));
        self.set_status("working on the folder…", false);
    }

    pub(crate) fn folder_new(self: &Rc<Self>) {
        let parent = self.command_folder();
        let (account, parent_name) = match &parent {
            Some(f) => (f.account.clone(), Some(f.name.clone())),
            None => { let Some(account) = self.mail_account_for(None) else { return }; (account, None) },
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

    pub(crate) fn folder_rename(self: &Rc<Self>) {
        let Some(f) = self.command_folder() else { return self.set_status("choose a folder first", false) };
        let delim = f.delim.clone().unwrap_or_else(|| "/".into());
        let leaf = f.name.rsplit(delim.as_str()).next().unwrap_or(&f.name).to_string();
        let g = Rc::downgrade(self);
        ask_text(self.window.upcast_ref(), "Rename Folder", &format!("New name for {} ({}):", f.name, self.account_label(&f.account)), &leaf, "Rename", move |name| {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&f.account, FolderOp::Rename { folder: f.name.clone(), name });
            }
        });
    }

    pub(crate) fn folder_delete(self: &Rc<Self>) {
        let Some(f) = self.command_folder() else { return self.set_status("choose a folder first", false) };
        let g = Rc::downgrade(self);
        let detail = if self.cfg().local.iter().any(|l| l.name == f.account) {
            "The local folder must be empty before it can be removed.".to_owned()
        } else { format!("{} and the {} messages in it are deleted on the server. This can't be undone.", f.name, f.total) };
        confirm(self.window.upcast_ref(), &format!("Delete the folder {}?", f.name), &detail, "Delete Folder", move || {
            if let Some(g) = g.upgrade() {
                g.folder_cmd(&f.account, FolderOp::Delete { folder: f.name.clone() });
            }
        });
    }

    /// Empty Trash / Empty Spam: the folder right-clicked if it's one of
    /// those, else `role` of the selected account.
    pub(crate) fn folder_empty(self: &Rc<Self>, role: Option<&str>) {
        let f = match (self.command_folder(), role) {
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

    pub(crate) fn folder_mark_read(self: &Rc<Self>) {
        let Some(f) = self.command_folder() else { return self.set_status("choose a folder first", false) };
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
