use super::*;
use thurn_core::{accounts, config::SavedSearch};

impl Gui {
    pub(crate) fn new_saved_search(self: &Rc<Self>) {
        self.create_search(self.selected_search_folder());
    }

    pub(super) fn create_search(self: &Rc<Self>, folder: Option<String>) {
        let mut query = self.search.text().trim().to_string();
        for (toggle, term) in &self.toggles {
            if toggle.is_active() {
                if !query.is_empty() {
                    query.push(' ');
                }
                query.push_str(term);
            }
        }
        self.search_editor(
            None,
            &SavedSearch {
                name: String::new(),
                query,
                folder,
            },
        );
    }

    pub(super) fn search_editor(self: &Rc<Self>, old: Option<&str>, search: &SavedSearch) {
        let title = if old.is_some() {
            "Edit Saved Search"
        } else {
            "New Saved Search"
        };
        let dialog = gtk::Window::builder()
            .title(title)
            .modal(true)
            .transient_for(&self.window)
            .default_width(460)
            .resizable(false)
            .build();
        let cancel = gtk::Button::with_label("Cancel");
        let save = gtk::Button::with_label("Save");
        save.add_css_class("suggested-action");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        buttons.append(&cancel);
        buttons.append(&save);
        let window = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(window) = window.upgrade() {
                window.close();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let window = dialog.downgrade();
        keys.connect_key_pressed(move |_, k, _, _| {
            if k == gdk::Key::Escape
                && let Some(window) = window.upgrade()
            {
                window.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        dialog.add_controller(keys);
        let grid = gtk::Grid::builder()
            .column_spacing(12)
            .row_spacing(10)
            .margin_top(16)
            .margin_bottom(16)
            .margin_start(16)
            .margin_end(16)
            .build();
        let name = gtk::Entry::builder()
            .text(&search.name)
            .activates_default(true)
            .hexpand(true)
            .build();
        let query = gtk::Entry::builder()
            .text(&search.query)
            .activates_default(true)
            .placeholder_text("from:alice subject:invoice is:unread")
            .build();
        let folders = self.cfg().search_folders.clone();
        let choices: Vec<_> = std::iter::once("Searches")
            .chain(folders.iter().map(String::as_str))
            .collect();
        let dest = gtk::DropDown::from_strings(&choices);
        if let Some(i) = folders
            .iter()
            .position(|f| Some(f) == search.folder.as_ref())
        {
            dest.set_selected(i as u32 + 1);
        }
        for (row, (label, widget)) in [
            ("Name", name.upcast_ref::<gtk::Widget>()),
            ("Search", query.upcast_ref()),
            ("Folder", dest.upcast_ref()),
        ]
        .into_iter()
        .enumerate()
        {
            grid.attach(
                &gtk::Label::builder()
                    .label(label)
                    .xalign(1.)
                    .mnemonic_widget(widget)
                    .build(),
                0,
                row as i32,
                1,
                1,
            );
            grid.attach(widget, 1, row as i32, 1, 1);
        }
        let error = gtk::Label::builder()
            .wrap(true)
            .xalign(0.)
            .css_classes(["error"])
            .visible(false)
            .build();
        grid.attach(&error, 1, 3, 1, 1);
        grid.attach(&buttons, 0, 4, 2, 1);
        dialog.set_child(Some(&grid));
        dialog.set_default_widget(Some(&save));
        let old = old.map(str::to_owned);
        let weak = self.weak.clone();
        let window = dialog.downgrade();
        save.connect_clicked(move |_| {
            let Some(dialog) = window.upgrade() else {
                return;
            };
            if let Some(g) = weak.upgrade() {
                let name = name.text();
                let query = query.text();
                let folder = dest
                    .selected()
                    .checked_sub(1)
                    .and_then(|i| folders.get(i as usize))
                    .map(String::as_str);
                let result = thurn_core::search::parse(&g.cfg().resolve_search(query.trim()))
                    .and_then(|_| {
                        accounts::save_search(
                            &g.paths.config_file,
                            old.as_deref(),
                            name.trim(),
                            query.trim(),
                            folder,
                        )
                    });
                match result {
                    Ok(cfg) => {
                        g.update_searches(cfg);
                        g.open_search(name.trim());
                    }
                    Err(e) => {
                        error.set_text(&format!("{e:#}"));
                        error.set_visible(true);
                        return;
                    }
                }
            }
            dialog.close();
        });
        dialog.present();
    }

    pub(super) fn forget_search(self: &Rc<Self>, name: &str) {
        match accounts::remove_search(&self.paths.config_file, name) {
            Ok(cfg) => self.update_searches(cfg),
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }

    pub(crate) fn delete_search_folder(self: &Rc<Self>, name: &str) {
        let (weak, folder) = (self.weak.clone(), name.to_owned());
        dialogs::confirm(
            self.window.upcast_ref(),
            &format!("Delete “{name}”?"),
            "Saved searches will move to the top level of Searches.",
            "Delete",
            move || {
                if let Some(g) = weak.upgrade() {
                    g.change_search_folder(Some(&folder), None);
                }
            },
        );
    }

    pub(crate) fn name_search_folder(self: &Rc<Self>, old: Option<String>) {
        let title = if old.is_some() {
            "Rename Search Folder"
        } else {
            "New Search Folder"
        };
        let weak = self.weak.clone();
        let initial = old.clone().unwrap_or_default();
        dialogs::ask_text(
            self.window.upcast_ref(),
            title,
            "Folder name",
            &initial,
            "Save",
            move |name| {
                if let Some(g) = weak.upgrade() {
                    g.change_search_folder(old.as_deref(), Some(&name));
                }
            },
        );
    }

    pub(super) fn change_search_folder(self: &Rc<Self>, old: Option<&str>, name: Option<&str>) {
        match accounts::edit_search_folder(&self.paths.config_file, old, name) {
            Ok(cfg) => {
                self.update_searches(cfg);
                self.show_search_folder(name);
            }
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }
}
