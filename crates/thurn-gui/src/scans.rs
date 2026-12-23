//! Manual ClamAV jobs. Only the worker reads Maildir files or runs ClamAV.
use crate::Gui;
use gtk::gio;
pub(super) use thurn_app::mailbox::scans::Target;
use thurn_core::config::ClamMode;

impl Gui {
    pub(super) fn scan_menu(&self, section: &gio::Menu, folder: Option<&thurn_core::folder_tree::Node>) {
        section.remove_all();
        if self.cfg().filters.virus == ClamMode::Off {
            return;
        }
        let menu = gio::Menu::new();
        if self.manual_scan.borrow().is_some() {
            menu.append(Some("Cancel Scan"), Some("win.scan-cancel"));
        } else if folder.is_none() {
            if self.list.selected().is_none() {
                return;
            }
            menu.append(Some("Scan Message"), Some("win.scan-message"));
            menu.append(Some("Rescan Message"), Some("win.rescan-message"));
        } else {
            let Some(node) = folder else {
                return;
            };
            if node.key.first().is_none_or(String::is_empty) {
                return;
            }
            if node.folder.is_some() {
                menu.append(Some("Scan Folder"), Some("folder.scan-folder"));
                menu.append(Some("Rescan Folder"), Some("folder.rescan-folder"));
            }
            menu.append(Some("Scan Account"), Some("folder.scan-account"));
            menu.append(Some("Rescan Account"), Some("folder.rescan-account"));
        }
        section.append_submenu(Some("ClamAV"), &menu);
    }

    pub(super) fn scan_selection(&self, kind: &str, rescan: bool) {
        let target = match kind {
            "message" => {
                let Some(row) = self.list.selected() else {
                    return;
                };
                Target::Message {
                    id: row.id,
                    fetch: !row.has_body || self.store.is_partial(row.id).unwrap_or(false),
                    batch: false,
                }
            }
            "folder" => {
                let Some(f) = self.command_folder() else {
                    return;
                };
                Target::Folder(f.id)
            }
            "account" => {
                let Some(name) = self
                    .folders
                    .selected()
                    .and_then(|n| n.key.into_iter().next().filter(|key| !key.is_empty()))
                else {
                    return;
                };
                Target::Account(name)
            }
            _ => return,
        };
        self.start_scan(target, rescan);
    }

    pub(super) fn refresh_scan_views(&self) {
        self.show_selected_again();
        for w in self
            .windows.messages
            .borrow()
            .iter()
            .filter_map(std::rc::Weak::upgrade)
        {
            w.body_ready(self, w.id());
        }
    }
}
