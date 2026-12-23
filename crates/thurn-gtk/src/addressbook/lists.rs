use super::*;
use thurn_app::people::{Recipients, Review, counted, recipients};

impl AddressBook {
    pub(super) fn wire_members(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.completion.attach_members(&self.member_input, move |q| {
            w.upgrade().map(|me| me.member_index.borrow().matches(q)).unwrap_or_default()
        });
        let w = Rc::downgrade(self);
        self.member_input.connect_activate(move |e| {
            let Some(me) = w.upgrade() else { return };
            let text = e.text();
            if text.trim().is_empty() { return; }
            let buf = me.members.buffer();
            let mut end = buf.end_iter();
            if !end.starts_line() { buf.insert(&mut end, "\n"); }
            buf.insert(&mut end, text.trim());
            e.set_text("");
            me.members.scroll_to_iter(&mut end, 0., false, 0., 0.);
        });
        let w = Rc::downgrade(self);
        self.members.buffer().connect_changed(move |_| {
            if let Some(me) = w.upgrade() { me.member_feedback(); }
        });
        let w = Rc::downgrade(self);
        self.member_input.connect_changed(move |_| {
            if let Some(me) = w.upgrade() { me.member_feedback(); }
        });
        let w = Rc::downgrade(self);
        self.destination.connect_selected_notify(move |_| {
            if let Some(me) = w.upgrade() { me.refresh_members(); }
        });
    }

    pub(super) fn refresh_members(&self) {
        let editing = self.editing.borrow();
        let (id, original) = match &*editing {
            Editing::New(_, c) if c.is_group() => (self.destination_id(), vec![]),
            Editing::Old(e) if e.card.is_group() => (Some(e.book), e.card.members()),
            _ => { self.member_index.take(); return; }
        };
        self.member_index.replace(id.map(|id| MemberIndex::new(id, &self.entries.borrow(), &original)).unwrap_or_default());
        self.member_feedback();
    }

    pub(super) fn review_members(&self) -> Review {
        self.member_index.borrow().review(&format!("{}\n{}", text_of(&self.members), self.member_input.text()))
    }

    fn member_feedback(&self) {
        if !self.group_box.get_visible() { return; }
        let report = self.review_members();
        self.member_status.set_text(&report.summary());
    }

    pub(super) fn recipients(&self, items: &[Item]) -> Recipients {
        recipients(items, &self.entries.borrow(), &self.collected.borrow())
    }

    pub(super) fn update_actions(&self, items: &[Item]) {
        let collected = !items.is_empty() && items.iter().all(|i| matches!(i, Item::Collected(_)));
        self.delete.set_label(if collected { "Remove…" } else { "Delete" });
        self.delete.set_sensitive(collected || items.len() == 1);
        let recipients = self.recipients(items);
        if items.len() > 1 {
            self.title.set_text(&format!("{} selected · {}", items.len(), counted(recipients.addresses.len(), "recipient")));
            self.title.set_visible(true);
            self.empty_new.set_visible(false);
            self.hint.set_text(if recipients.addresses.is_empty() { "No email addresses in this selection." }
                else { "Choose Write to review the recipients." });
        }
        self.write.set_visible(!items.is_empty());
        self.write.set_sensitive(!recipients.addresses.is_empty());
        self.write.set_tooltip_text(Some(if recipients.addresses.is_empty() {
            "Select contacts with email addresses"
        } else { "Compose a message to the selected contacts" }));
    }

    pub(super) fn write_to(self: &Rc<Self>) {
        let Some(gui) = self.gui() else { return };
        let items = self.selected_items();
        let recipients = self.recipients(&items);
        if recipients.addresses.is_empty() { return; }
        if self.dirty() { return self.status.set_text("Save or revert your changes before writing."); }
        if items.len() == 1 && recipients.lists.is_empty() { return gui.compose_to(recipients.addresses); }
        let detail = recipients.describe(items.len());
        let dialog = gtk::AlertDialog::builder().message(format!("Write to {}?", counted(recipients.addresses.len(), "recipient")))
            .detail(detail).buttons(["Cancel", "Compose"]).cancel_button(0).default_button(1).build();
        let weak = self.gui.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |answer| {
            if let (Ok(1), Some(g)) = (answer, weak.upgrade()) { g.compose_to(recipients.addresses); }
        });
    }
}
