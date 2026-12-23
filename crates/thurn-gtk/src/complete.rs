//! Complete recipient and attendee addresses after the last comma. Arrow keys select a
//! suggestion, Tab or Enter accepts it, and Escape closes the list.

use crate::Gui;
use gtk::prelude::*;
use gtk::{gdk, glib};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

type MemberSource = Box<dyn Fn(&str) -> Vec<String>>;

pub struct AddressCompletion {
    generation: Cell<u64>,
    member_source: RefCell<Option<MemberSource>>,
    suggestions: RefCell<Vec<String>>,
    gui: Weak<Gui>,
    pub suggest: gtk::Popover,
    list: gtk::ListBox,
    /// Entry that owns the active suggestions.
    for_entry: RefCell<Option<gtk::Entry>>,
}

impl Drop for AddressCompletion {
    fn drop(&mut self) {
        if self.suggest.parent().is_some() { self.suggest.unparent(); }
    }
}

impl AddressCompletion {
    pub fn new(gui: &Rc<Gui>) -> Rc<Self> {
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        let suggest = gtk::Popover::builder().child(&list).autohide(false).has_arrow(false).build();
        suggest.set_can_focus(false);
        let me = Rc::new(AddressCompletion { generation: Cell::new(0), member_source: Default::default(), suggestions: Default::default(), gui: Rc::downgrade(gui), suggest, list: list.clone(), for_entry: RefCell::new(None) });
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
        self.generation.set(self.generation.get().wrapping_add(1));
        self.suggest.popdown();
    }

    /// List members must already belong to the chosen address book.
    pub fn attach_members(self: &Rc<Self>, entry: &gtk::Entry, source: impl Fn(&str) -> Vec<String> + 'static) {
        self.member_source.replace(Some(Box::new(source)));
        self.attach(entry);
    }

    pub fn attach(self: &Rc<Self>, e: &gtk::Entry) {
        let w = Rc::downgrade(self);
        e.connect_changed(move |e| {
            if let Some(me) = w.upgrade() {
                me.update(e);
            }
        });
        let keys = gtk::EventControllerKey::new();
        let (w, ent) = (Rc::downgrade(self), e.downgrade());
        if self.member_source.borrow().is_some() { keys.set_propagation_phase(gtk::PropagationPhase::Capture); }
        keys.connect_key_pressed(move |_, key, _, _| match (w.upgrade(), ent.upgrade()) {
            (Some(me), Some(ent)) => me.key(&ent, key),
            _ => glib::Propagation::Proceed,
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

    fn update(self: &Rc<Self>, e: &gtk::Entry) {
        let Some(g) = self.gui.upgrade() else { return };
        self.hide();
        self.list.remove_all();
        self.suggestions.borrow_mut().clear();
        let generation = self.generation.get();
        let token = if self.member_source.borrow().is_some() { e.text().trim().to_string() } else { Self::token(e) };
        let typing = e.root().and_then(|r| r.focus()).is_some_and(|f| f == *e.upcast_ref::<gtk::Widget>() || f.is_ancestor(e));
        if token.contains('<') || !typing { return; }
        if let Some(source) = self.member_source.borrow().as_ref() {
            let found = source(&token).into_iter().map(|s| (s.clone(), String::new(), s.clone(), s)).collect();
            self.present(e, &token, found);
            return;
        }
        if token.chars().count() < 2 { return; }
        let (weak, entry, book, query) = (Rc::downgrade(self), e.downgrade(), g.contacts.clone(), token.clone());
        glib::spawn_future_local(async move {
            let result = gtk::gio::spawn_blocking(move || book.query(&query, 8)).await;
            let (Some(me), Some(e)) = (weak.upgrade(), entry.upgrade()) else { return };
            if me.generation.get() != generation || Self::token(&e) != token { return; }
            let found = match result {
                Ok(Ok(contacts)) => contacts.into_iter().map(|c| {
                    let how = if c.in_book && c.sent == 0 { "address book".to_string() }
                        else { format!("you wrote {}×", c.sent) };
                    (c.label(), how, c.insert_text(), c.email)
                }).collect(),
                Ok(Err(e)) => { log::warn!("address completion: {e:#}"); vec![] },
                Err(_) => vec![],
            };
            me.present(&e, &token, found);
        });
    }

    fn present(&self, e: &gtk::Entry, token: &str, found: Vec<(String,String,String,String)>) {
        self.list.remove_all();
        self.suggestions.borrow_mut().clear();
        if found.is_empty() || (found.len() == 1 && found[0].3.eq_ignore_ascii_case(token)) {
            self.hide();
            return;
        }
        for (label, how, insert, _) in found {
            self.suggestions.borrow_mut().push(insert);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.append(&gtk::Label::builder().label(label).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(56).build());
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
    }

    fn key(&self, e: &gtk::Entry, key: gdk::Key) -> glib::Propagation {
        if key == gdk::Key::Escape && !self.is_visible() { self.hide(); }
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
        let (Some(e), Some(insert)) = (self.for_entry.borrow().clone(), self.suggestions.borrow().get(i).cloned()) else { return };
        if self.member_source.borrow().is_some() {
            self.hide();
            e.set_text(&insert);
            e.emit_activate();
            return;
        }
        let text = e.text().to_string();
        let keep = match text.rfind(',') {
            Some(at) => format!("{}, ", text[..at].trim_end()),
            None => String::new(),
        };
        self.hide();
        e.set_text(&format!("{keep}{insert}, "));
        e.set_position(-1);
    }
}

#[test]
#[ignore = "requires isolated GTK"]
fn database_completion_tracks_latest_entry_and_previous_recipients() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    let (app, gui, store, ..) = test_mailboxes()?;
    let sent = store.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    let raw = b"From: Incoming Only <incoming@example.org>\r\nTo: Alice <alice@example.org>, Bob <bob@example.org>\r\n\r\n";
    store.insert_headers(sent, &[thurn_store::store::parse_header(1, raw, Some(100), 200, 0)])?;
    let ready = gui.contacts.reload(&gui.paths);
    wait(|| ready.try_recv().is_ok()); // test-only receiver
    let entry = gtk::Entry::new();
    let window = gtk::Window::builder().application(&app).child(&entry).build();
    let completion = AddressCompletion::new(&gui);
    completion.attach(&entry);
    window.present();
    entry.grab_focus();
    wait(|| entry.is_mapped());
    entry.set_text("al");
    wait(|| completion.is_visible());
    assert_eq!(&*completion.suggestions.borrow(), &["Alice <alice@example.org>"]);
    entry.set_text("bo");
    entry.set_text("al");
    wait(|| completion.is_visible());
    assert_eq!(&*completion.suggestions.borrow(), &["Alice <alice@example.org>"]);
    completion.accept(0);
    assert_eq!(entry.text(), "Alice <alice@example.org>, ");
    assert!(!completion.is_visible());
    entry.set_text("inc");
    entry.set_text("bo");
    wait(|| completion.is_visible());
    assert_eq!(&*completion.suggestions.borrow(), &["Bob <bob@example.org>"]);
    completion.key(&entry, gdk::Key::Escape);
    assert!(!completion.is_visible());
    entry.set_text("a");
    assert!(!completion.is_visible());
    window.close();
    Ok(())
}
