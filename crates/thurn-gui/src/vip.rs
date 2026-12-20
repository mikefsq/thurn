//! A VIP is a local preference, never a sender authentication result.
use super::*;
use thurn_core::folder_tree::Node;

pub(super) fn key(id: i64) -> Vec<String> {
    let mut key = vec![String::new(), "vip".into()];
    if id != 0 { key.push(id.to_string()); }
    key
}

pub(super) fn node(key: &[String]) -> Option<i64> {
    match key {
        [a, role] if a.is_empty() && role == "vip" => Some(0),
        [a, role, id] if a.is_empty() && role == "vip" => id.parse().ok(),
        _ => None,
    }
}

pub(super) fn folders(folders: &[Folder], cfg: &Config) -> Vec<i64> {
    let enabled: HashSet<_> = cfg.mailbox_names().collect();
    folders.iter().filter(|f| f.selectable && enabled.contains(f.account.as_str())
        && !matches!(f.special.as_deref(), Some("sent" | "drafts" | "trash" | "junk" | "templates" | "all")))
        .map(|f| f.id).collect()
}

pub(super) fn append(nodes: &mut Vec<Node>, vips: &[store::Vip]) {
    if vips.is_empty() { return; }
    let at = nodes.iter().position(|n| searches::tree::is_search(&n.key)).unwrap_or(nodes.len());
    let entry = |id, label, unread| Node {
        key: key(id), label, unread, folder: None, special: Some("vip".into()),
        depth: usize::from(id != 0), has_children: id == 0,
    };
    let root = entry(0, "VIP".into(), vips.iter().map(|v| v.unread).sum());
    nodes.splice(at..at, std::iter::once(root).chain(vips.iter().map(|v| entry(v.id, v.address.clone(), v.unread))));
}

pub(super) fn starred(name: &str) -> String {
    format!(r##"<span foreground="#d89a16">☆</span> {}"##, glib::markup_escape_text(&thurn_core::visible_text(name)))
}

pub(super) fn action(on: bool) -> &'static str {
    if on { "Remove Sender from VIP" } else { "Add Sender to VIP" }
}

impl Gui {
    pub(super) fn toggle_vip(&self, address: &str) {
        if let Err(e) = self.store.is_vip(address).and_then(|on| self.set_vip(address, !on)) {
            self.set_status(&e.to_string(), true);
        }
    }

    fn set_vip(&self, address: &str, on: bool) -> anyhow::Result<()> {
        self.store.set_vip(address, on)?;
        let generation = &self.folder_state.vip_generation;
        generation.set(generation.get().wrapping_add(1));
        self.vip_header(&self.preview);
        for w in self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) {
            self.vip_header(&w.preview);
        }
        self.rows.cache.borrow_mut().remove_if(|_| true);
        self.rows.active.take();
        self.reload_folders();
        self.reload_rows();
        Ok(())
    }

    pub(super) fn vip_header(&self, p: &preview::Preview) {
        let address = p.address.text();
        let name = p.sender.tooltip_text().unwrap_or_default();
        let menu = gio::Menu::new();
        let actions = gio::SimpleActionGroup::new();
        if thurn_core::accounts::valid_mailbox(&address) {
            let on = self.store.is_vip(&address).unwrap_or(false);
            if on { p.sender.set_markup(&starred(&name)); } else { p.sender.set_text(&name); }
            menu.append(Some(action(on)), Some("sender.vip"));
            let toggle = gio::SimpleAction::new("vip", None);
            let weak = self.weak.clone();
            toggle.connect_activate(move |_, _| {
                if let Some(g) = weak.upgrade() { g.toggle_vip(&address); }
            });
            actions.add_action(&toggle);
        }
        for label in [&p.sender, &p.address] {
            label.insert_action_group("sender", Some(&actions));
            label.set_extra_menu(Some(&menu));
        }
    }

    pub(super) fn vip_menu(&self, pop: &gtk::Popover, id: i64) -> gtk::Box {
        let actions = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let add = |label: &str, address: Option<String>| {
            let button = gtk::Button::builder().label(label).css_classes(["flat"]).build();
            let (weak, pop) = (self.weak.clone(), pop.downgrade());
            button.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() { pop.popdown(); }
                if let Some(g) = weak.upgrade() {
                    if let Some(address) = &address { g.toggle_vip(address); }
                    else { g.manage_vips(&g.window); }
                }
            });
            actions.append(&button);
        };
        if let Some(v) = self.folder_state.vips.borrow().iter().find(|v| v.id == id) {
            add("Remove Sender from VIP", Some(v.address.clone()));
        }
        add("Manage VIP Senders…", None);
        actions
    }

    pub(super) fn manage_vips(&self, parent: &impl IsA<gtk::Window>) {
        let window = gtk::Window::builder().title("VIP Senders").transient_for(parent).modal(true)
            .destroy_with_parent(true).default_width(440).default_height(360).build();
        let body = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(10)
            .margin_start(16).margin_end(16).margin_top(16).margin_bottom(16).build();
        let info = gtk::Label::builder().label("VIP senders apply to all accounts on this device. Changes take effect immediately.")
            .wrap(true).xalign(0.).build();
        body.append(&info);
        let input = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let entry = gtk::Entry::builder().placeholder_text("Email address").hexpand(true).build();
        let add = gtk::Button::with_label("Add");
        input.append(&entry);
        input.append(&add);
        body.append(&input);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
        body.append(&gtk::ScrolledWindow::builder().vexpand(true).child(&list).build());
        let error = gtk::Label::builder().xalign(0.).css_classes(["error"]).wrap(true).build();
        body.append(&error);
        let done = gtk::Button::builder().label("Done").halign(gtk::Align::End).build();
        body.append(&done);
        let weak = window.downgrade();
        done.connect_clicked(move |_| { if let Some(w) = weak.upgrade() { w.close(); } });
        self.vip_list(&list, &error);
        let weak = self.weak.clone();
        let button = add.downgrade();
        entry.connect_activate(move |_| { if let Some(b) = button.upgrade() { b.emit_clicked(); } });
        add.connect_clicked(move |_| {
            let Some(g) = weak.upgrade() else { return };
            match g.set_vip(&entry.text(), true) {
                Ok(()) => { entry.set_text(""); g.vip_list(&list, &error); }
                Err(e) => error.set_text(&e.to_string()),
            }
        });
        window.set_child(Some(&body));
        window.present();
    }

    fn vip_list(&self, list: &gtk::Box, error: &gtk::Label) {
        while let Some(row) = list.first_child() { list.remove(&row); }
        error.set_text("");
        let vips = match self.store.vips(&[]) {
            Ok(v) => v,
            Err(e) => return error.set_text(&e.to_string()),
        };
        if vips.is_empty() { list.append(&gtk::Label::new(Some("No VIP senders yet"))); }
        for v in vips {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&gtk::Label::builder().label(&v.address).xalign(0.).hexpand(true).selectable(true)
                .ellipsize(gtk::pango::EllipsizeMode::Middle).build());
            let remove = gtk::Button::with_label("Remove");
            let (weak, weak_list, error) = (self.weak.clone(), list.downgrade(), error.clone());
            remove.connect_clicked(move |_| {
                let (Some(g), Some(list)) = (weak.upgrade(), weak_list.upgrade()) else { return };
                match g.set_vip(&v.address, false) {
                    Ok(()) => g.vip_list(&list, &error),
                    Err(e) => error.set_text(&e.to_string()),
                }
            });
            row.append(&remove);
            list.append(&row);
        }
    }
}

#[test]
#[ignore = "requires isolated GTK"]
fn vip_mailbox_and_sender_menu() -> anyhow::Result<()> {
    use crate::live::tests::{seeded_mailboxes, wait};
    let (_app, g, db, ..) = seeded_mailboxes(|db, folder| {
        for (uid, name) in [(1,"alice"), (2,"bob"), (3,"carol")] {
            let raw = format!("From: {name} <{name}@example.org>\r\nSubject: {name}\r\n\r\nHello");
            db.insert_headers(folder, &[store::parse_header(uid, raw.as_bytes(), Some(uid as i64), raw.len() as u32, 0)])?;
            db.store_body(folder, uid, raw.as_bytes())?;
        }
        Ok(())
    })?;
    let loaded = |n| g.rows.load.borrow().is_none() && g.list.total() == n;
    wait(|| loaded(6));
    g.list.selection.select_item(0, true);
    wait(|| g.preview.address.text().contains("@example.org"));
    let addr = g.preview.address.text();
    g.preview.address.activate_action("sender.vip", None)?;
    assert!(db.is_vip(&addr)?);
    assert!(g.preview.sender.text().starts_with('☆'));
    wait(|| g.folder_state.vips.borrow().len() == 1 && loaded(6));
    assert!(g.list.row_at(0).unwrap().vip);
    let pos = (0..6).find(|&i| g.list.row_at(i).is_some_and(|r| r.subject == "alice")).unwrap();
    g.list.selection.select_item(pos, false);
    let context = g.list.context.borrow().clone().unwrap();
    context(pos, g.list.view.upcast_ref(), 20., 20.);
    let pop = crate::local_pim_test::wait_for_popup(g.list.view.upcast_ref());
    pop.activate_action("clicked.vip", None)?;
    pop.popdown();
    assert!(db.is_vip("alice@example.org")? && db.is_vip(&addr)?);
    wait(|| g.folder_state.vips.borrow().len() == 2);
    g.folders.select_key(&key(0));
    assert_eq!(g.view.get(), View::Vip(0));
    wait(|| loaded(4));
    let id = g.folder_state.vips.borrow()[0].id;
    g.folders.select_key(&key(id));
    assert_eq!(g.view.get(), View::Vip(id));
    wait(|| loaded(2));
    assert_eq!(g.list.row_at(0).unwrap().subject, "alice");
    g.set_vip("alice@example.org", false)?;
    wait(|| g.view.get() == View::Unified(INBOX) && loaded(6));
    g.set_vip(&addr, false)?;
    wait(|| g.folder_state.vips.borrow().is_empty());
    g.window.close();
    Ok(())
}
