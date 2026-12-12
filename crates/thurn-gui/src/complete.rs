//! Complete recipient and attendee addresses after the last comma. Arrow keys select a
//! suggestion, Tab or Enter accepts it, and Escape closes the list.

use crate::Gui;
use gtk::prelude::*;
use gtk::{gdk, glib};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

pub struct AddressCompletion {
    gui: Weak<Gui>,
    pub suggest: gtk::Popover,
    list: gtk::ListBox,
    /// Entry that owns the active suggestions.
    for_entry: RefCell<Option<gtk::Entry>>,
}

impl AddressCompletion {
    pub fn new(gui: &Rc<Gui>) -> Rc<Self> {
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        let suggest = gtk::Popover::builder().child(&list).autohide(false).has_arrow(false).build();
        suggest.set_can_focus(false);
        let me = Rc::new(AddressCompletion { gui: Rc::downgrade(gui), suggest, list: list.clone(), for_entry: RefCell::new(None) });
        me.connect_list();
        me
    }

    fn connect_list(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.list.connect_row_activated(move |_, row| {
            if let Some(me) = w.upgrade() {
                me.accept(row.index() as usize);
            }
        });
    }

    fn hide(&self) {
        self.suggest.popdown();
    }

    pub fn attach(self: &Rc<Self>, e: &gtk::Entry) {
        let w = Rc::downgrade(self);
        e.connect_changed(move |e| {
            if let Some(me) = w.upgrade() {
                me.update(e);
            }
        });
        let keys = gtk::EventControllerKey::new();
        let (w, ent) = (Rc::downgrade(self), e.clone());
        keys.connect_key_pressed(move |_, key, _, _| match w.upgrade() {
            Some(me) => me.key(&ent, key),
            None => glib::Propagation::Proceed,
        });
        e.add_controller(keys);
        let w = Rc::downgrade(self);
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(move |_| {
            if let Some(me) = w.upgrade() {
                me.hide();
            }
        });
        e.add_controller(focus);
        // Destroy the suggestions popover with its entry.
        let w = Rc::downgrade(self);
        e.connect_destroy(move |e| {
            if let Some(me) = w.upgrade()
                && me.suggest.parent().is_some_and(|p| p == *e.upcast_ref::<gtk::Widget>())
            {
                me.suggest.unparent();
            }
        });
    }

    fn token(e: &gtk::Entry) -> String {
        e.text().rsplit(',').next().unwrap_or("").trim().to_string()
    }

    pub fn is_visible(&self) -> bool {
        self.suggest.is_visible()
    }

    fn update(&self, e: &gtk::Entry) {
        let Some(g) = self.gui.upgrade() else { return };
        let token = Self::token(e);
        while let Some(r) = self.list.first_child() {
            self.list.remove(&r);
        }
        // GTK gives keyboard focus to the entry’s inner text widget.
        let typing = e.root().and_then(|r| r.focus()).is_some_and(|f| f == *e.upcast_ref::<gtk::Widget>() || f.is_ancestor(e));
        let found: Vec<thurn_core::contacts::Contact> = if token.contains('<') || !typing {
            vec![]
        } else {
            g.contacts.get().map(|c| thurn_core::contacts::complete(&c, &token, 8).into_iter().cloned().collect()).unwrap_or_default()
        };
        if found.is_empty() || (found.len() == 1 && found[0].email.eq_ignore_ascii_case(&token)) {
            self.hide();
            return;
        }
        for c in &found {
            let how = if c.in_book && c.sent == 0 {
                "address book".to_string()
            } else if c.sent > 0 {
                format!("you wrote {}×", c.sent)
            } else {
                format!("wrote to you {}×", c.received)
            };
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.append(&gtk::Label::builder().label(c.label()).xalign(0.0).hexpand(true).build());
            row.append(&gtk::Label::builder().label(how).css_classes(["dim"]).build());
            self.list.append(&row);
        }
        self.list.select_row(self.list.row_at_index(0).as_ref());
        *self.for_entry.borrow_mut() = Some(e.clone());
        if self.suggest.parent().is_some_and(|p| p != *e.upcast_ref::<gtk::Widget>()) {
            self.suggest.unparent();
        }
        if self.suggest.parent().is_none() {
            self.suggest.set_parent(e);
        }
        self.suggest.popup();
        e.grab_focus_without_selecting();
        e.set_position(-1);
    }

    fn key(&self, e: &gtk::Entry, key: gdk::Key) -> glib::Propagation {
        if !self.is_visible() || self.for_entry.borrow().as_ref() != Some(e) {
            return glib::Propagation::Proceed;
        }
        let cur = self.list.selected_row().map(|r| r.index()).unwrap_or(0);
        let mut n = 0;
        while self.list.row_at_index(n).is_some() {
            n += 1;
        }
        match key {
            gdk::Key::Down => self.list.select_row(self.list.row_at_index((cur + 1).min(n - 1)).as_ref()),
            gdk::Key::Up => self.list.select_row(self.list.row_at_index((cur - 1).max(0)).as_ref()),
            gdk::Key::Tab | gdk::Key::Return | gdk::Key::KP_Enter => self.accept(cur as usize),
            gdk::Key::Escape => self.hide(),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    /// Replace only the address fragment after the last comma.
    pub fn accept(&self, i: usize) {
        let (Some(g), Some(e)) = (self.gui.upgrade(), self.for_entry.borrow().clone()) else { return };
        let text = e.text().to_string();
        let token = Self::token(&e);
        let Some(c) = g.contacts.get().and_then(|c| thurn_core::contacts::complete(&c, &token, 8).get(i).map(|c| (*c).clone())) else { return };
        let keep = match text.rfind(',') {
            Some(at) => format!("{}, ", text[..at].trim_end()),
            None => String::new(),
        };
        self.hide();
        e.set_text(&format!("{keep}{}, ", c.insert_text()));
        e.set_position(-1);
    }
}
