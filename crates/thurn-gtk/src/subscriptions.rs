use super::*;
use thurn_app::mailbox::subscriptions as folders;

impl Gui {
    /// Edit server subscriptions used by the subscribed-folders view and sync.
    pub(crate) fn subscriptions_dialog(self: &Rc<Self>) {
        self.subscriptions_for(self.folders.selected().as_ref());
    }

    pub(super) fn subscriptions_for(self: &Rc<Self>, node: Option<&thurn_store::folder_tree::Node>) {
        let Some(account) = node.and_then(|n| n.key.first()).filter(|k| !k.is_empty()).cloned() else {
            return self.set_status("Choose an account or one of its folders first", false);
        };
        let Ok(acct) = self.cfg().account(&account).cloned() else { return };
        let dlg = gtk::Window::builder()
            .title(format!("Subscriptions — {}", self.account_label(&account)))
            .transient_for(&self.window)
            .modal(true)
            .default_width(460)
            .default_height(560)
            .build();
        let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
        b.set_margin_start(10);
        b.set_margin_end(10);
        b.set_margin_top(10);
        b.set_margin_bottom(10);
        let filter = gtk::SearchEntry::builder().placeholder_text("Filter folders").build();
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        let loading = gtk::Label::builder().label("Asking the server for its folders…").css_classes(["dim"]).vexpand(true).build();
        let only = gtk::CheckButton::with_label("Show and sync only subscribed folders");
        only.set_active(true);
        let note = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["dim"]).build();
        note.set_text("Subscriptions are kept on the server, for every mail program. Folders left out are dropped from thurn's index; the mail stays on the server.");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let apply = gtk::Button::with_label("Apply");
        apply.add_css_class("suggested-action");
        apply.set_sensitive(false);
        buttons.append(&cancel);
        buttons.append(&apply);
        b.append(&filter);
        b.append(&loading);
        let scroll = gtk::ScrolledWindow::builder().child(&list).vexpand(true).visible(false).build();
        b.append(&scroll);
        b.append(&only);
        b.append(&note);
        b.append(&buttons);
        dlg.set_child(Some(&b));
        let d = dlg.clone();
        cancel.connect_clicked(move |_| d.close());

        let rows: Rc<RefCell<Vec<(thurn_mail::actions::ServerFolder, gtk::CheckButton)>>> = Default::default();
        let (a2, p2) = (acct.clone(), self.paths.clone());
        let (l2, r2, s2, ld, ap, only2) = (list.clone(), rows.clone(), scroll.clone(), loading.clone(), apply.clone(), only.clone());
        let was_only = self.subscribed_only(&account);
        only2.set_active(was_only);
        crate::jobs::run("folders", move ||
            folders::load(&a2, &p2), move |r| match r {
            Ok(folders) => {
                for f in folders {
                    let depth = f.delim.as_deref().map_or(0, |d| f.name.matches(d).count());
                    let leaf = f.delim.as_deref().and_then(|d| f.name.rsplit(d).next()).unwrap_or(&f.name).to_string();
                    let check = gtk::CheckButton::with_label(&leaf);
                    check.set_active(f.subscribed);
                    check.set_margin_start(16 * depth as i32);
                    check.set_tooltip_text(Some(&f.name));
                    if folders::locked(&f) {
                        check.set_sensitive(false);
                    }
                    let row = gtk::ListBoxRow::new();
                    row.set_child(Some(&check));
                    row.set_widget_name(&f.name.to_lowercase());
                    l2.append(&row);
                    r2.borrow_mut().push((f, check));
                }
                ld.set_visible(false);
                s2.set_visible(true);
                ap.set_sensitive(true);
            }
            Err(e) => ld.set_text(&format!("No response from the server: {e}")),
        });
        let l3 = list.clone();
        filter.connect_search_changed(move |f| {
            let q = f.text().to_lowercase();
            l3.set_filter_func(move |r| q.is_empty() || r.widget_name().contains(&q));
        });

        let (g, d) = (Rc::downgrade(self), dlg.clone());
        apply.connect_clicked(move |btn| {
            let Some(g) = g.upgrade() else { return };
            let changes = folders::changes(rows.borrow().iter().map(|(f, c)| (f, c.is_active())));
            btn.set_sensitive(false);
            let (button, dlg) = (btn.downgrade(), d.clone());
            g.save_subscriptions(acct.clone(), changes, only.is_active(), move |ok| {
                if let Some(button) = button.upgrade() { button.set_sensitive(true); }
                if ok { dlg.close(); }
            });
        });
        dlg.present();
    }
}
