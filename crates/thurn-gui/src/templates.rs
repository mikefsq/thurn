use super::*;

impl Gui {
    /// List templates across all accounts and open the selection as a new composition.
    pub(crate) fn template_dialog(self: &Rc<Self>) {
        let mut items: Vec<(i64, String, String)> = vec![];
        for f in self.store.folders().unwrap_or_default().into_iter().filter(|f| f.special.as_deref() == Some("templates")) {
            for (id, _) in self.store.uids_in(f.id).unwrap_or_default() {
                if let Ok(Some(r)) = self.store.row(id) {
                    items.push((id, f.account.clone(), r.subject));
                }
            }
        }
        if items.is_empty() {
            return self.set_status("no templates yet: write a message and choose Save as Template", false);
        }
        items.sort_by(|a, b| a.2.to_lowercase().cmp(&b.2.to_lowercase()));
        let dlg = gtk::Window::builder().title("New Message from Template").transient_for(&self.window).modal(true).default_width(460).default_height(360).build();
        let list = gtk::ListBox::new();
        for (id, acct, subject) in &items {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&gtk::Label::builder().label(if subject.is_empty() { "(no subject)" } else { subject }).xalign(0.0).hexpand(true).build());
            row.append(&gtk::Label::builder().label(acct).css_classes(["dim"]).build());
            let r = gtk::ListBoxRow::new();
            r.set_child(Some(&row));
            r.set_widget_name(&id.to_string());
            list.append(&r);
        }
        let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
        b.set_margin_start(8);
        b.set_margin_end(8);
        b.set_margin_top(8);
        b.set_margin_bottom(8);
        b.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        let go = gtk::Button::with_label("Write");
        go.add_css_class("suggested-action");
        go.set_halign(gtk::Align::End);
        b.append(&go);
        dlg.set_child(Some(&b));
        let choose = {
            let (g, d, l) = (Rc::downgrade(self), dlg.clone(), list.clone());
            Rc::new(move || {
                let (Some(g), Some(r)) = (g.upgrade(), l.selected_row()) else { return };
                let Ok(id) = r.widget_name().parse::<i64>() else { return };
                d.close();
                g.new_from_template(id);
            })
        };
        let c = choose.clone();
        list.connect_row_activated(move |_, _| c());
        go.connect_clicked(move |_| choose());
        if let Some(r) = list.row_at_index(0) {
            list.select_row(Some(&r));
        }
        dlg.present();
    }

    /// A new message from a template (its recipients, subject, text and attachments).
    pub(crate) fn new_from_template(self: &Rc<Self>, id: i64) {
        let Some(account) = self.store.account_of(id).ok().flatten() else { return };
        let Some(raw) = self.store.load_body(id).ok().flatten() else {
            self.engine.send(&account, Cmd::FetchBody(id));
            return self.set_status("the template is still downloading — try again in a moment", false);
        };
        match thurn_core::compose::Draft::edit_as_new(&self.cfg(), &account, &raw, false) {
            Ok(d) => {
                compose::Compose::open(self, d, None, None);
            }
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }
}
