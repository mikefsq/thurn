//! Manage local and synced contacts, groups, and collected addresses. Read from the local cache
//! and perform server requests on a worker thread.

mod lists;
mod transfer;
use lists::{MemberIndex, member_label};
use crate::Gui;
use thurn_core::{config::LOCAL_PIM, store::local_pim};
use gtk::prelude::*;
use gtk::{gio, glib};
use thurn_core::addressbook::{self as ab, Book, Entry};
use thurn_core::compose::Addr;
use thurn_core::contacts::Contact;
use thurn_dav::vcard::Card;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

#[derive(Clone)]
enum Editing {
    Nothing,
    Old(Entry),
    /// A new card for this book, not saved yet.
    New(Book, Card),
    /// An address collected from your mail (read only).
    Collected(Contact),
}

#[derive(Clone)]
enum Pick {
    All,
    Book(Book),
    Collected,
}

#[derive(Clone, Copy)]
enum Item {
    Card(usize),
    Collected(usize),
}

/// Collected addresses shown at most (search finds the rest).
const MAX_COLLECTED: usize = 1000;

struct People {
    rows: gio::ListStore,
    filter: gtk::CustomFilter,
    filtered: gtk::FilterListModel,
    visible: gtk::SliceListModel,
    selection: gtk::MultiSelection,
    view: gtk::ListView,
    factory: gtk::SignalListItemFactory,
    restore: Cell<Option<f64>>,
}

fn item_of(obj: &glib::Object) -> Item {
    *obj.downcast_ref::<glib::BoxedAnyObject>().unwrap().borrow::<Item>()
}

impl People {
    fn new() -> Self {
        let rows = gio::ListStore::new::<glib::BoxedAnyObject>();
        let filter = gtk::CustomFilter::new(|_| true);
        let filtered = gtk::FilterListModel::new(Some(rows.clone()), Some(filter.clone()));
        let visible = gtk::SliceListModel::new(Some(filtered.clone()), 0, MAX_COLLECTED as u32);
        let selection = gtk::MultiSelection::new(Some(visible.clone()));
        let factory = gtk::SignalListItemFactory::new();
        let view = gtk::ListView::new(Some(selection.clone()), Some(factory.clone()));
        Self { rows, filter, filtered, visible, selection, factory, view, restore: Cell::new(None) }
    }

    // Cards precede collected addresses. Apply the cap after filtering so a
    // search can still find addresses beyond the most frequently used ones.
    fn limit_collected(&self) -> (u32, u32) {
        let (mut low, mut high) = (0, self.filtered.n_items());
        while low < high {
            let mid = low + (high - low) / 2;
            match item_of(&self.filtered.item(mid).unwrap()) {
                Item::Card(_) => low = mid + 1,
                Item::Collected(_) => high = mid,
            }
        }
        self.visible.set_size(low.saturating_add(MAX_COLLECTED as u32));
        (low, self.filtered.n_items() - low)
    }

    fn preserve_scroll(&self) {
        let Some(adj) = self.view.vadjustment() else { return };
        if self.restore.get().is_some() || adj.value() == 0. { return; }
        self.restore.set(Some(adj.value()));
    }
}

pub struct AddressBook {
    pub window: gtk::Window,
    gui: Weak<Gui>,
    new_list: gtk::Button,
    books_list: gtk::ListBox,
    people: People,
    search: gtk::SearchEntry,
    books: RefCell<Vec<Book>>,
    picks: RefCell<Vec<Pick>>,
    entries: RefCell<Vec<Entry>>,
    /// Collected from your mail, most used first.
    collected: RefCell<Vec<Contact>>,
    collected_generation: Cell<u64>,
    editing: RefCell<Editing>,
    pristine_form: RefCell<Option<Vec<String>>>,
    shown_book: Cell<i32>,
    asking: Cell<bool>,
    saving: Cell<bool>,
    rebuilding_lists: Cell<bool>,
    loading: Cell<bool>,
    sidebar_request: RefCell<Option<SidebarRequest>>,
    again: Cell<bool>,
    jobs: crate::jobs::Serial<Self>,
    title: gtk::Label,
    empty: gtk::Box,
    hint: gtk::Label,
    empty_new: gtk::Button,
    write: gtk::Button,
    delete: gtk::Button,
    destination: gtk::DropDown,
    destination_row: gtk::Box,
    destination_ids: RefCell<Vec<i64>>,
    saved_match: Cell<Option<i64>>,
    member_input: gtk::Entry,
    member_status: gtk::Label,
    member_index: RefCell<MemberIndex>,
    completion: Rc<crate::complete::AddressCompletion>,
    /// a list's name (a contact's is in its form)
    name: gtk::Entry,
    name_row: gtk::Grid,
    contact: Rc<crate::contactform::ContactForm>,
    members: gtk::TextView,
    person_box: gtk::Box,
    group_box: gtk::Box,
    form: gtk::Box,
    save: gtk::Button,
    revert: gtk::Button,
    add: gtk::Button,
    status: gtk::Label,
}

fn text_of(t: &gtk::TextView) -> String {
    let b = t.buffer();
    b.text(&b.start_iter(), &b.end_iter(), false).to_string()
}

fn text_area(rows: i32) -> (gtk::TextView, gtk::ScrolledWindow) {
    let t = gtk::TextView::builder().wrap_mode(gtk::WrapMode::WordChar).accepts_tab(false).top_margin(4).bottom_margin(4).left_margin(6).right_margin(6).build();
    let s = gtk::ScrolledWindow::builder().child(&t).min_content_height(rows * 22).has_frame(true).build();
    (t, s)
}

enum SidebarRequest {
    New(bool, String, String, Option<String>),
    Find(String, Option<i64>),
    Sender(String, String, Option<String>),
}

impl AddressBook {
    pub(super) fn gui(&self) -> Option<Rc<Gui>> {
        self.gui.upgrade()
    }

    pub(crate) fn reload(self: &Rc<Self>) {
        if self.loading.replace(true) { self.again.set(true); return; }
        let me = self.clone();
        glib::spawn_future_local(async move {
            loop {
                me.again.set(false);
                if let Err(error) = me.read_book().await && me.current() {
                    me.status.set_text(&format!("Could not load contacts: {error:#}"));
                }
                if !me.again.get() { break; }
            }
            me.loading.set(false);
            let request = me.sidebar_request.take();
            if me.current() && let Some(request) = request {
                me.sidebar_action(request);
            }
        });
    }

    fn current(&self) -> bool {
        self.gui().is_some_and(|g| g.windows.address_book.borrow().as_deref().is_some_and(|w| std::ptr::eq(w,self)))
    }

    async fn read_book(self: &Rc<Self>) -> anyhow::Result<()> {
        let Some(g) = self.gui() else { return Ok(()) };
        let (cfg, paths) = (g.cfg(), g.paths.clone());
        self.collected_generation.set(self.collected_generation.get().wrapping_add(1));
        let generation = self.collected_generation.get();
        let query = self.search.text().to_string();
        let (books, entries, collected) = gio::spawn_blocking(move || {
            let timer = crate::profile::Timer::start();
            let store = thurn_core::store::Store::open_reader(&paths)?;
            let books = ab::books(&store, &cfg)?;
            let mut entries = ab::entries(&store, &books)?;
            entries.sort_by_key(|e| (e.card.name().to_lowercase(), e.id));
            timer.record("gtk_load_contacts", entries.len());
            let collected = store.collected_contacts(&query, MAX_COLLECTED + 1)?;
            anyhow::Ok((books, entries, collected))
        }).await.map_err(|_| anyhow::anyhow!("Contact worker interrupted"))??;
        if !self.current() || self.again.get() { return Ok(()); }
        // Rows point into the old vectors. Capture identities before replacing them.
        let selected_people = self.selected_items().into_iter().map(|i| self.person_key(i)).collect::<Vec<_>>();
        let destination = self.destination_id().and_then(|id| self.books.borrow().iter().find(|b| b.id == id).cloned());
        *self.books.borrow_mut() = books;
        *self.entries.borrow_mut() = entries;
        if self.collected_generation.get() == generation {
            *self.collected.borrow_mut() = collected;
        }
        // Restore the selected book after the list is rebuilt.
        self.rebuilding_lists.set(true);
        let selected = self.pick();
        self.books_list.remove_all();
        let row = |text: &str, sub: &str| {
            let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
            b.set_tooltip_text(Some(&format!("{text} {sub}")));
            b.append(&gtk::Label::builder().label(text).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build());
            if !sub.is_empty() {
                b.append(&gtk::Label::builder().label(sub).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["dim", "caption"]).build());
            }
            b.set_margin_top(4);
            b.set_margin_bottom(4);
            b.set_margin_start(6);
            b
        };
        let mut picks = vec![];
        if !self.books.borrow().is_empty() {
            picks.push(Pick::All);
            picks.extend(self.books.borrow().iter().cloned().map(Pick::Book));
        }
        picks.push(Pick::Collected);
        for p in &picks {
            match p {
                Pick::All => self.books_list.append(&row("All Address Books", "")),
                Pick::Book(bk) => self.books_list.append(&row(&bk.name, &self.owner(bk))),
                Pick::Collected => self.books_list.append(&row("Collected Addresses", "people you've written to")),
            }
        }
        *self.picks.borrow_mut() = picks;
        self.select_book(&selected);
        if let Editing::New(_, card) = &*self.editing.borrow() {
            self.set_destinations(destination.as_ref(), card.is_group());
        }
        self.refresh_people(true, &selected_people);
        self.refresh_members();
        if !g.contacts.ready() {
            self.status.set_text("Collecting addresses from your mail…");
        }
        Ok(())
    }

    fn reload_collected(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        self.collected_generation.set(self.collected_generation.get().wrapping_add(1));
        let generation = self.collected_generation.get();
        let (paths, query, weak) = (g.paths.clone(), self.search.text().to_string(), Rc::downgrade(self));
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || thurn_core::store::Store::open_reader(&paths)?.collected_contacts(&query, MAX_COLLECTED + 1)).await;
            let Some(me) = weak.upgrade() else { return };
            if !me.current() || me.collected_generation.get() != generation { return; }
            match result {
                Ok(Ok(contacts)) => {
                    if *me.collected.borrow() == contacts { return; }
                    let selected = me.selected_items().into_iter().map(|i| me.person_key(i)).collect::<Vec<_>>();
                    let rows = &me.people.rows;
                    let start = (0..rows.n_items()).find(|&i| matches!(item_of(&rows.item(i).unwrap()), Item::Collected(_)))
                        .unwrap_or(rows.n_items());
                    *me.collected.borrow_mut() = contacts;
                    if matches!(me.pick(), Pick::All | Pick::Collected) {
                        let replacement: Vec<_> = (0..me.collected.borrow().len()).map(|i| glib::BoxedAnyObject::new(Item::Collected(i))).collect();
                        me.rebuilding_lists.set(true);
                        rows.splice(start, rows.n_items() - start, &replacement);
                        me.rebuilding_lists.set(false);
                    }
                    me.refresh_people(false, &[]);
                    if !selected.is_empty() { me.select_people(&selected); }
                }
                Ok(Err(e)) => me.status.set_text(&format!("Could not load collected addresses: {e:#}")),
                Err(_) => me.status.set_text("Contact worker interrupted"),
            }
        });
    }

    fn pick(&self) -> Pick {
        let i = self.books_list.selected_row().map(|r| r.index()).unwrap_or(0);
        self.picks.borrow().get(i as usize).cloned().unwrap_or(Pick::All)
    }

    /// The book picked on the left (None: all, or collected).
    fn book(&self) -> Option<Book> {
        match self.pick() {
            Pick::Book(b) => Some(b),
            _ => None,
        }
    }

    fn selected_items(&self) -> Vec<Item> {
        let selected = self.people.selection.selection();
        (0..selected.size() as u32).filter_map(|i| self.people.visible.item(selected.nth(i))).map(|o| item_of(&o)).collect()
    }

    fn item_editing(&self, item: Item) -> Option<Editing> {
        match item {
            Item::Card(i) => self.entries.borrow().get(i).cloned().map(Editing::Old),
            Item::Collected(i) => self.collected.borrow().get(i).cloned().map(Editing::Collected),
        }
    }

    fn wire_rows(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.people.factory.connect_setup(move |_, obj| {
            let row = obj.downcast_ref::<gtk::ListItem>().unwrap();
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            b.set_margin_top(3);
            b.set_margin_bottom(3);
            b.set_margin_start(4);
            let icon = gtk::Image::new();
            b.append(&icon);
            let t = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let label = || gtk::Label::builder().xalign(0.).ellipsize(gtk::pango::EllipsizeMode::End).build();
            let (name, sub) = (label(), label());
            sub.set_css_classes(&["dim", "caption"]);
            t.append(&name);
            t.append(&sub);
            b.append(&t);
            row.set_child(Some(&b));
            let weak = weak.clone();
            row.connect_item_notify(move |row| {
                let (Some(me), Some(item)) = (weak.upgrade(), row.item()) else { return };
                let (image, title, detail) = match item_of(&item) {
                    Item::Card(i) => {
                        let entries = me.entries.borrow();
                        let Some(e) = entries.get(i) else { return };
                        if e.card.is_group() {
                            ("system-users-symbolic", e.card.name(), format!("{} members", e.card.members().len()))
                        } else {
                            ("avatar-default-symbolic", e.card.name(), e.card.emails().into_iter().next().map(|x| x.1).unwrap_or_default())
                        }
                    }
                    Item::Collected(i) => {
                        let collected = me.collected.borrow();
                        let Some(c) = collected.get(i) else { return };
                        match c.name.as_ref().filter(|n| !n.is_empty()) {
                            Some(n) => ("mail-unread-symbolic", n.clone(), c.email.clone()),
                            None => ("mail-unread-symbolic", c.email.clone(), String::new()),
                        }
                    }
                };
                icon.set_icon_name(Some(image));
                name.set_text(&title);
                sub.set_text(&detail);
                sub.set_visible(!detail.is_empty());
            });
        });
    }

    fn owner(&self, book: &Book) -> String {
        if book.account == LOCAL_PIM { "On this computer".into() }
        else { format!("Synced · {}", self.gui().map(|g| g.account_label(&book.account)).unwrap_or_default()) }
    }

    fn book_label(&self, book: &Book) -> String { format!("{} · {}", book.name, self.owner(book)) }

    fn destination_id(&self) -> Option<i64> {
        self.destination_ids.borrow().get(self.destination.selected() as usize).copied()
    }

    fn set_destinations(&self, selected: Option<&Book>, group: bool) {
        let books = self.books.borrow();
        let choices = books.iter().filter(|b| !group || self.supports_lists(b)).collect::<Vec<_>>();
        let names = choices.iter().map(|b| self.book_label(b)).collect::<Vec<_>>();
        let ids = choices.iter().map(|b| b.id).collect::<Vec<_>>();
        let index = choices.iter().position(|b| selected.is_some_and(|s| s.id == b.id && s.url == b.url && s.account == b.account));
        self.destination_ids.replace(ids);
        self.destination.set_model(Some(&gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>())));
        self.destination.set_selected(index.map_or(gtk::INVALID_LIST_POSITION, |i| i as u32));
        if index.is_none() { self.status.set_text("That address book is unavailable. Choose another destination."); }
    }

    fn fill_people(self: &Rc<Self>) { self.refresh_people(true, &[]); }

    fn refresh_people(self: &Rc<Self>, rebuild: bool, previous: &[(i64, String)]) {
        let dirty = self.dirty();
        self.shown_book.set(self.books_list.selected_row().map_or(0, |r| r.index()));
        let q = self.search.text().to_lowercase();
        let pick = self.pick();
        let book = self.book();
        self.new_list.set_visible(self.books.borrow().iter().any(|b| self.supports_lists(b)));
        let cards = !matches!(pick, Pick::Collected);
        let keep = match &*self.editing.borrow() {
            Editing::Old(e) => Some((e.id, String::new())),
            Editing::Collected(c) => Some((0, c.email.clone())),
            _ => None,
        };
        self.rebuilding_lists.set(true);
        let people = &self.people;
        if rebuild {
            if !previous.is_empty() || keep.is_some() { people.preserve_scroll(); }
            // The old indices may refer to a previous book.
            people.rows.remove_all();
        }
        let weak = Rc::downgrade(self);
        let pinned = keep.clone().filter(|k| dirty || self.saved_match.get() == Some(k.0));
        people.filter.set_filter_func(move |obj| {
            let Some(me) = weak.upgrade() else { return false };
            match item_of(obj) {
                Item::Card(i) => me.entries.borrow().get(i).is_some_and(|e|
                    pinned.as_ref().is_some_and(|k| k.0 == e.id) || e.card.matches(&q)),
                Item::Collected(i) => me.collected.borrow().get(i).is_some_and(|c|
                    q.is_empty() || c.email.to_lowercase().contains(&q)
                    || c.name.as_ref().is_some_and(|n| n.to_lowercase().contains(&q))),
            }
        });
        if rebuild {
            let mut rows = vec![];
            if cards {
                for (i, e) in self.entries.borrow().iter().enumerate() {
                    if book.as_ref().is_none_or(|b| b.id == e.book) {
                        rows.push(glib::BoxedAnyObject::new(Item::Card(i)));
                    }
                }
            }
            if matches!(pick, Pick::All | Pick::Collected) {
                rows.extend((0..self.collected.borrow().len()).map(|i| glib::BoxedAnyObject::new(Item::Collected(i))));
            }
            people.rows.splice(0, 0, &rows);
        }
        let (n_cards, n_collected) = people.limit_collected();
        if rebuild && previous.len() > 1 {
            self.select_people(previous);
        } else if let Some(key) = keep && (rebuild || people.selection.selection().size() == 0) {
            self.select_people(&[key]);
        }
        self.rebuilding_lists.set(false);
        if !dirty { self.selection_changed(); }
        if people.restore.get().is_some() {
            let w = Rc::downgrade(self);
            let laid_out = Cell::new(false);
            people.view.add_tick_callback(move |view, _| {
                if !laid_out.replace(true) { return glib::ControlFlow::Continue; }
                if let Some(me) = w.upgrade() && let Some(y) = me.people.restore.take() && let Some(adj) = view.vadjustment() {
                    adj.set_value(y);
                }
                glib::ControlFlow::Break
            });
        }
        if !self.jobs.busy() {
            let mut parts = vec![];
            if cards {
                parts.push(format!("{n_cards} contacts"));
            }
            if matches!(pick, Pick::All | Pick::Collected) {
                parts.push(if n_collected > MAX_COLLECTED as u32 {
                    format!("more than {MAX_COLLECTED} collected addresses")
                } else { format!("{n_collected} collected addresses") });
            }
            let mut text = parts.join(", ");
            if n_collected > MAX_COLLECTED as u32 {
                text.push_str(&format!(" (the {MAX_COLLECTED} you use most are shown; search for the rest)"));
            }
            self.status.set_text(&text);
        }
    }

    fn selection_changed(self: &Rc<Self>) {
        let items = self.selected_items();
        match items.as_slice() {
            [] if !matches!(*self.editing.borrow(), Editing::New(..)) => self.show(Editing::Nothing),
            [] => {}
            [one] => {
                let Some(selected) = self.item_editing(*one) else { return };
                let keep = match (&selected, &*self.editing.borrow()) {
                    (Editing::Old(a), Editing::Old(b)) if a.id == b.id => {
                        a.etag == b.etag
                    }
                    (Editing::Collected(a), Editing::Collected(b)) => a.email == b.email,
                    _ => false,
                };
                if !keep {
                    self.show(selected);
                }
            }
            _ => self.show(Editing::Nothing),
        }
        self.update_actions(&items);
    }

    fn show(self: &Rc<Self>, what: Editing) {
        let new = matches!(what, Editing::New(..));
        let collected = matches!(what, Editing::Collected(_));
        let empty = matches!(what, Editing::Nothing);
        let editable = new || matches!(what, Editing::Old(_));
        self.form.set_visible(editable);
        self.empty.set_visible(empty);
        self.hint.set_text("Select a contact or create one.");
        self.empty_new.set_visible(true);
        self.title.set_visible(!empty);
        self.save.set_visible(editable);
        self.revert.set_visible(editable);
        self.destination_row.set_visible(new);
        self.add.set_visible(collected);
        if empty || new { self.update_actions(&[]); }
        let card = match &what {
            Editing::Old(e) => Some(&e.card),
            Editing::New(_, c) => Some(c),
            _ => None,
        };
        let group = card.is_some_and(Card::is_group);
        self.title.set_markup(&match &what {
            Editing::Nothing => String::new(),
            Editing::Old(e) => {
                let source = self.books.borrow().iter().find(|b| b.id == e.book).map(|b| self.book_label(b)).unwrap_or_default();
                format!("<big><b>{}</b></big>\n<small>{}</small>", glib::markup_escape_text(&e.card.name()), glib::markup_escape_text(&source))
            }
            Editing::New(_, _) => if group { "<b>New list</b>" } else { "<b>New contact</b>" }.into(),
            Editing::Collected(c) => {
                let when = thurn_core::format_local(c.last, "%Y-%m-%d");
                let mut how = vec![];
                if c.sent > 0 {
                    how.push(format!("you wrote to them {}", if c.sent == 1 { "once".to_string() } else { format!("{} times", c.sent) }));
                }
                if c.received > 0 {
                    how.push(format!("{} message{} from them", c.received, if c.received == 1 { "" } else { "s" }));
                }
                format!(
                    "<big><b>{}</b></big>\n{}\n\nCollected from sent mail · {}\nLast message · {when}\n\nRemoving this address hides it from suggestions until you write again. Your mail stays intact.",
                    glib::markup_escape_text(c.name.as_deref().unwrap_or("Collected address")),
                    glib::markup_escape_text(&c.email), how.join(", ")
                )
            }
        });
        self.member_input.set_text("");
        if let Editing::New(b, _) = &what { self.set_destinations(Some(b), group); }
        if let Some(card) = card {
            if group {
                self.name.set_text(&card.name());
                let entries = self.entries.borrow();
                let members = card.members().into_iter().map(|uid| {
                    entries.iter().find(|e| matches!(&what, Editing::Old(old) if old.book == e.book) && e.card.uid() == uid)
                        .map(|e| member_label(&e.card)).unwrap_or(uid)
                }).collect::<Vec<_>>();
                self.members.buffer().set_text(&members.join("\n"));
            } else {
                self.contact.load(card, new);
            }
        }
        self.person_box.set_visible(!group);
        self.group_box.set_visible(group);
        self.name_row.set_visible(group);
        *self.editing.borrow_mut() = what;
        self.refresh_members();
        if let Some(scroll) = self.form.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>() {
            scroll.vadjustment().set_value(0.);
        }
        *self.pristine_form.borrow_mut() = matches!(*self.editing.borrow(), Editing::Old(_) | Editing::New(..))
            .then(|| self.form_snapshot());
    }

    fn form_snapshot(&self) -> Vec<String> {
        let mut fields = if self.group_box.get_visible() {
            vec![self.name.text().to_string(), text_of(&self.members), self.member_input.text().to_string()]
        } else { self.contact.snapshot() };
        if self.destination_row.get_visible() { fields.push(format!("{:?}", self.destination_id())); }
        fields
    }

    pub(super) fn dirty(&self) -> bool {
        self.pristine_form.borrow().as_ref().is_some_and(|p| *p != self.form_snapshot())
    }

    pub(super) fn leave_form(self: &Rc<Self>, then: impl FnOnce(&Rc<Self>) + 'static) {
        if self.saving.get() || self.asking.get() { return; }
        if !self.dirty() { return then(self); }
        self.asking.set(true);
        let name = if self.group_box.is_visible() { self.name.text().to_string() } else { self.contact.display_name() };
        let ask = gtk::AlertDialog::builder().message(format!("Save changes to {name}?"))
            .buttons(["Cancel", "Discard", "Save"]).cancel_button(0).default_button(2).build();
        let me = self.clone();
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |answer| {
            me.asking.set(false);
            match answer {
                Ok(2) => me.save_and(then),
                Ok(1) => { me.show(Editing::Nothing); then(&me); }
                _ => me.cancel_leave(),
            }
        });
    }

    fn cancel_leave(&self) {
        if let Some(g) = self.gui() {
            g.send_queue.quit_after_compose.set(false);
            g.restart_requested.set(false);
            g.archive_request.take();
        }
    }

    // Restore the old selection before prompting. A save or a sync can
    // reorder both lists, so remember destinations by identity, never index.
    pub(crate) fn find_person(self: &Rc<Self>, query: &str) {
        self.sidebar_action(SidebarRequest::Find(query.to_owned(), None));
    }

    pub(crate) fn open_sidebar_contact(self: &Rc<Self>, card: Option<i64>, name: &str, email: &str, account: Option<String>) {
        self.sidebar_action(match card {
            Some(id) => SidebarRequest::Find(if email.is_empty() { name } else { email }.to_owned(), Some(id)),
            None => SidebarRequest::Sender(name.to_owned(), email.to_owned(), account),
        });
    }

    pub(crate) fn new_person(self: &Rc<Self>) {
        self.new_card(false, "", "", None);
    }

    fn sidebar_action(self: &Rc<Self>, request: SidebarRequest) {
        if self.loading.get() {
            self.sidebar_request.replace(Some(request));
            return;
        }
        let (query, card) = match request {
            SidebarRequest::New(group, name, email, account) => return self.new_card(group, &name, &email, account.as_deref()),
            SidebarRequest::Find(query, card) => (query, card),
            SidebarRequest::Sender(name, email, account) => return self.open_sender(name, email, account),
        };
        self.leave_form(move |me| {
            me.select_book(&Pick::All);
            me.search.set_text(&query);
            me.fill_people();
            if let Some(id) = card {
                me.select_people(&[(id, String::new())]);
                me.selection_changed();
            } else if !query.is_empty() && me.people.visible.n_items() == 1 {
                me.people.selection.select_item(0, true);
            }
        });
    }

    fn open_sender(self: &Rc<Self>, name: String, email: String, account: Option<String>) {
        let found = self.entries.borrow().iter().find(|e| e.card.emails().iter().any(|x| x.1.eq_ignore_ascii_case(&email))).cloned();
        match found {
            Some(e) => self.leave_form(move |w| {
                let Some(e) = w.entries.borrow().iter().find(|entry| entry.id == e.id).cloned() else { return };
                w.select_book(&Pick::All);
                w.search.set_text(&email);
                w.show(Editing::Old(e));
                w.fill_people();
                w.status.set_text(&format!("{email} is already in the address book"));
            }),
            None => {
                let n = if name.is_empty() { email.split('@').next().unwrap_or("").to_string() } else { name };
                self.new_card(false, &n, &email, account.as_deref());
            }
        }
    }

    fn select_book(&self, pick: &Pick) {
        let index = self.picks.borrow().iter().position(|p| match (p, pick) {
            (Pick::Book(a), Pick::Book(b)) => a.id == b.id,
            (Pick::All, Pick::All) | (Pick::Collected, Pick::Collected) => true,
            _ => false,
        }).unwrap_or(0);
        self.rebuilding_lists.set(true);
        self.books_list.select_row(self.books_list.row_at_index(index as i32).as_ref());
        self.rebuilding_lists.set(false);
    }

    fn person_key(&self, item: Item) -> (i64, String) {
        match item {
            Item::Card(i) => (self.entries.borrow()[i].id, String::new()),
            Item::Collected(i) => (0, self.collected.borrow()[i].email.clone()),
        }
    }

    fn change_person(self: &Rc<Self>) {
        if !self.dirty() { return self.selection_changed(); }
        let target: Vec<_> = self.selected_items().into_iter().map(|i| self.person_key(i)).collect();
        let current = match &*self.editing.borrow() {
            Editing::Old(e) => vec![(e.id, String::new())],
            _ => vec![],
        };
        if current == target { return; }
        self.select_people(&current);
        self.leave_form(move |me| {
            me.select_people(&target);
            me.selection_changed();
        });
    }

    fn select_people(&self, keys: &[(i64, String)]) {
        self.rebuilding_lists.set(true);
        self.people.selection.unselect_all();
        let mut remaining = keys.iter().collect::<std::collections::HashSet<_>>();
        for i in 0..self.people.visible.n_items() {
            if remaining.is_empty() { break; }
            if remaining.remove(&self.person_key(item_of(&self.people.visible.item(i).unwrap()))) {
                self.people.selection.select_item(i, false);
            }
        }
        self.rebuilding_lists.set(false);
    }

    /// Apply form edits to the loaded card so undisplayed properties survive.
    fn card_from_form(&self) -> Result<(Book, Option<Entry>, Card), String> {
        let (book, entry, mut card) = match &*self.editing.borrow() {
            Editing::Nothing | Editing::Collected(_) => return Err("nothing to save".into()),
            Editing::Old(e) => {
                let b = self.books.borrow().iter().find(|b| b.id == e.book).cloned().ok_or("its address book is gone")?;
                (b, Some(e.clone()), e.card.clone())
            }
            Editing::New(_, c) => (self.books.borrow().iter().find(|v| Some(v.id) == self.destination_id()).cloned().ok_or("Choose a destination address book.")?, None, c.clone()),
        };
        if card.is_group() {
            let name = self.name.text().trim().to_string();
            if name.is_empty() {
                return Err("give it a name".into());
            }
            if card.name() != name || card.get("FN").is_none() {
                card.set_text("FN", &name);
                card.props.retain(|p| p.name != "N");
                card.props.push(thurn_dav::vcard::Prop::new("N", &format!("{};;;;", thurn_dav::vcard::escape(&name))));
            }
            let uids = self.review_members().validated()?;
            card.set_members(&uids);
        } else {
            self.contact.store(&mut card)?;
        }
        Ok((book, entry, card))
    }

    /// Run server I/O off the GTK thread and refresh from the local cache after completion.
    fn run(self: &Rc<Self>, what: &str, job: impl FnOnce() -> Result<String, String> + Send + 'static, after: impl FnOnce(&Rc<Self>, &str) + 'static) {
        self.run_job(what, false, job, after);
    }

    fn run_job(self: &Rc<Self>, what: &str, saving: bool, job: impl FnOnce() -> Result<String, String> + Send + 'static, after: impl FnOnce(&Rc<Self>, &str) + 'static) {
        if self.jobs.begin_or_queue() {
            let what = what.to_owned();
            self.jobs.enqueue(Box::new(move |me| me.run_job(&what, saving, job, after)));
            return;
        }
        if self.current() {
            self.status.set_text(&format!("{what}…"));
            self.window.set_cursor_from_name(Some("progress"));
        }
        let me = Rc::clone(self);
        glib::spawn_future_local(async move {
            let result = crate::jobs::work("contacts", job).await.and_then(|r| r);
            if let Some(g) = me.gui() {
                g.engine.pim_sync_finished();
                if let Err(e) = &result { g.set_status(e, true); }
                g.reload_contacts();
            }
            if me.current() && result.is_ok() {
                me.reload();
                while me.loading.get() { glib::timeout_future(std::time::Duration::from_millis(10)).await; }
            }
            if me.current() {
                me.window.set_cursor_from_name(None);
                if saving {
                    me.saving.set(false);
                    me.window.set_sensitive(true);
                    if result.is_err() { me.cancel_leave(); }
                }
                match result {
                    Ok(msg) => {
                        me.status.set_text(if saving { "Saved" } else { &msg });
                        after(&me, &msg);
                    }
                    Err(e) => {
                        me.status.set_text("");
                        gtk::AlertDialog::builder().message("Address book operation failed").detail(&e).build().show(Some(&me.window));
                    }
                }
            }
            me.jobs.complete(&me);
        });
    }

    fn save(self: &Rc<Self>) { self.save_and(|_| {}); }

    fn save_and(self: &Rc<Self>, after: impl FnOnce(&Rc<Self>) + 'static) {
        if self.asking.get() || self.saving.get() || !self.save.get_visible() { return; }
        let (book, entry, card) = match self.card_from_form() {
            Ok(x) => x,
            Err(e) => {
                self.cancel_leave();
                gtk::AlertDialog::builder().message("Not saved").detail(&e).build().show(Some(&self.window));
                return;
            }
        };
        if entry.as_ref().is_some_and(|e| e.card == card) {
            self.status.set_text("No changes");
            *self.pristine_form.borrow_mut() = Some(self.form_snapshot());
            after(self);
            return;
        }
        let Some(g) = self.gui() else { return };
        let Ok(acct) = g.cfg().pim_account(&book.account) else { return };
        let paths = g.paths.clone();
        let book_id = book.id;
        // Reloading the contact cache can rebuild the list more than once during a save.
        let scroll = entry.as_ref().and_then(|_| self.people.view.vadjustment()).map(|adj| adj.value());
        self.saving.set(true);
        self.window.set_sensitive(false);
        self.run_job("Saving", true, move || {
            thurn_core::send::block_on(ab::save(&acct, &paths, &book, entry.as_ref(), &card)).map_err(|e| format!("{e:#}"))
        }, move |me, url| {
            let found = me.entries.borrow().iter().find(|e| e.book == book_id && e.url == url).cloned();
            if let Some(e) = found {
                if matches!(me.pick(), Pick::Collected) || me.book().is_some_and(|b| b.id != book_id) {
                    me.select_book(&Pick::All);
                }
                me.people.restore.set(scroll);
                me.saved_match.set(Some(e.id));
                me.show(Editing::Old(e));
                me.fill_people();
                after(me);
            } else {
                me.cancel_leave();
                me.status.set_text("Saved, but the contact could not be reloaded.");
            }
        });
    }

    fn delete(self: &Rc<Self>) {
        if self.dirty() {
            self.status.set_text("Save or revert the contact before deleting it.");
            return;
        }
        let items = self.selected_items();
        let collected: Vec<Contact> = items
            .iter()
            .filter_map(|i| match i {
                Item::Collected(i) => self.collected.borrow().get(*i).cloned(),
                _ => None,
            })
            .collect();
        if !collected.is_empty() {
            if collected.len() != items.len() {
                gtk::AlertDialog::builder()
                    .message("Select either contacts or collected addresses")
                    .detail("Collected addresses are removed from the list; contacts are deleted from their address book.")
                    .build()
                    .show(Some(&self.window));
                return;
            }
            return self.forget(collected);
        }
        let e = match items.as_slice() {
            [Item::Card(i)] => match self.entries.borrow().get(*i).cloned() {
                Some(e) => e,
                None => return,
            },
            [] => return,
            _ => {
                gtk::AlertDialog::builder().message("Delete contacts one at a time").build().show(Some(&self.window));
                return;
            }
        };
        let Some(g) = self.gui() else { return };
        let Some(book) = self.books.borrow().iter().find(|b| b.id == e.book).cloned() else { return };
        let ask = gtk::AlertDialog::builder()
            .message(format!("Delete {}?", e.card.name()))
            .detail(if book.account == LOCAL_PIM {
                format!("This permanently deletes the contact from {} on this computer.", book.name)
            } else {
                format!("It is deleted from {} on the server, and so from every device using it.", book.name)
            })
            .buttons(["Cancel", "Delete"])
            .cancel_button(0)
            .default_button(0)
            .build();
        let me = Rc::downgrade(self);
        let (cfg, paths) = (g.cfg(), g.paths.clone());
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(me), Ok(1)) = (me.upgrade(), r) else { return };
            let Ok(acct) = cfg.pim_account(&book.account) else { return };
            let name = e.card.name();
            me.run(
                "Deleting",
                move || thurn_core::send::block_on(ab::delete(&acct, &paths, &e)).map(|_| format!("Deleted {name}")).map_err(|e| format!("{e:#}")),
                |_, _| {},
            );
        });
    }

    /// Removes collected addresses: completion stops offering them until
    /// you write to them again.
    fn forget(self: &Rc<Self>, list: Vec<Contact>) {
        let what = match list.as_slice() {
            [one] => one.email.clone(),
            many => format!("these {} addresses", many.len()),
        };
        let ask = gtk::AlertDialog::builder()
            .message(format!("Remove {what} from Collected Addresses?"))
            .detail("This hides the address from suggestions until you write again. Your messages and saved contacts stay intact.")
            .buttons(["Cancel", "Remove"])
            .cancel_button(0)
            .default_button(0)
            .build();
        let me = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(me), Ok(1)) = (me.upgrade(), r) else { return };
            let Some(g) = me.gui() else { return };
            let emails: Vec<String> = list.iter().map(|c| c.email.clone()).collect();
            if let Err(e) = g.store.forget_addresses(&emails) {
                return g.set_status(&format!("{e:#}"), true);
            }
            me.collected_generation.set(me.collected_generation.get().wrapping_add(1));
            me.collected.borrow_mut().retain(|c| !emails.contains(&c.email));
            me.show(Editing::Nothing);
            me.fill_people();
            me.status.set_text(&format!("Removed {}", if emails.len() == 1 { emails[0].clone() } else { format!("{} addresses", emails.len()) }));
            g.reload_contacts();
        });
    }

    fn local_book_dialog(self: &Rc<Self>, book: Option<Book>) {
        let rename = book.is_some();
        let dialog = gtk::Window::builder()
            .title(if rename { "Rename Local Address Book" } else { "New Local Address Book" })
            .modal(true).transient_for(&self.window).destroy_with_parent(true).default_width(360).build();
        let panel = crate::dialogs::dialog_panel();
        dialog.set_child(Some(&panel));
        crate::dialogs::dismiss_on_escape(&dialog);
        let name = gtk::Entry::new();
        if let Some(b) = &book { name.set_text(&b.name); }
        let label = gtk::Label::builder().label("Address book name").xalign(0.).build();
        label.set_mnemonic_widget(Some(&name));
        panel.append(&label);
        panel.append(&name);
        panel.append(&gtk::Label::builder().label("Contacts stay on this computer.").xalign(0.0).css_classes(["dim"]).build());
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let ok = gtk::Button::with_label(if rename { "Rename" } else { "Create" });
        ok.add_css_class("suggested-action");
        crate::dialogs::require_text(&name, &ok);
        actions.append(&cancel);
        actions.append(&ok);
        panel.append(&actions);
        dialog.set_default_widget(Some(&ok));
        let win = dialog.downgrade();
        cancel.connect_clicked(move |_| { if let Some(w) = win.upgrade() { w.close(); } });
        let (weak, win) = (Rc::downgrade(self), dialog.downgrade());
        let input = name.clone();
        ok.connect_clicked(move |_| {
            let Some(me) = weak.upgrade() else { return };
            let Some(g) = me.gui() else { return };
            let title = input.text().trim().to_owned();
            let (paths, book, selected) = (g.paths.clone(), book.clone(), title.clone());
            if let Some(w) = win.upgrade() { w.close(); }
            me.run("Saving address book", move || {
                match book {
                    Some(b) => local_pim::rename_book(&paths, &b, &title),
                    None => local_pim::create_book(&paths, &title).map(drop),
                }.map_err(|e| format!("{e:#}"))?;
                Ok(format!("Saved {title} on this computer"))
            }, move |me, _| {
                let index = me.picks.borrow().iter().position(|p| matches!(p, Pick::Book(b) if b.account == LOCAL_PIM && b.name == selected));
                if let Some(i) = index && let Some(r) = me.books_list.row_at_index(i as i32) {
                    me.books_list.select_row(Some(&r));
                }
            });
        });
        dialog.present();
        name.grab_focus();
        name.select_region(0, -1);
    }

    fn delete_local_book(self: &Rc<Self>) {
        if self.dirty() {
            self.status.set_text("Save or revert the contact before deleting the address book.");
            return;
        }
        let Some(book) = self.book().filter(|b| b.account == LOCAL_PIM) else { return };
        let ask = gtk::AlertDialog::builder().message(format!("Delete the local address book {}?", book.name))
            .detail("This permanently deletes all its contacts and lists from this computer. Export the address book first to keep a copy.")
            .buttons(["Cancel", "Delete"]).default_button(0).cancel_button(0).build();
        let weak = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |answer| {
            let (Ok(1), Some(me)) = (answer, weak.upgrade()) else { return };
            let Some(g) = me.gui() else { return };
            let paths = g.paths.clone();
            me.run("Deleting address book", move || {
                local_pim::delete_book(&paths, &book).map_err(|e| format!("{e:#}"))?;
                Ok(format!("Deleted {}", book.name))
            }, |_, _| {});
        });
    }

    pub fn sync(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        if ab::accounts(&g.cfg()).is_empty() {
            self.reload();
            self.status.set_text("Local address books are saved on this computer.");
            return;
        }
        g.contact_sync.request();
        self.status.set_text(if g.connectivity.network.online() { "Syncing…" } else { "Offline · Sync will resume on reconnect" });
    }

    fn supports_lists(&self, book: &Book) -> bool {
        self.gui().and_then(|g| g.cfg().pim_account(&book.account).ok()).is_some_and(|a| !ab::uses_graph(&a))
    }

    pub(crate) fn new_card(self: &Rc<Self>, group: bool, name: &str, email: &str, account: Option<&str>) {
        if self.loading.get() {
            return self.sidebar_action(SidebarRequest::New(group, name.into(), email.into(), account.map(str::to_string)));
        }
        let eligible = |b: &Book| !group || self.supports_lists(b);
        let book = self.book().filter(eligible).or_else(|| {
            let books = self.books.borrow();
            books.iter().filter(|b| eligible(b)).find(|b| Some(b.account.as_str()) == account)
                .or_else(|| books.iter().find(|b| eligible(b))).cloned()
        });
        let Some(book) = book else {
            gtk::AlertDialog::builder()
                .message("No address book")
                .detail("Choose + Local Address Book in the sidebar, or enable an address book in Account Settings.")
                .build()
                .show(Some(&self.window));
            return;
        };
        let uid = ab::new_uid();
        let mut card = if group { Card::new_group(&uid, name) } else { Card::new(&uid, name) };
        if !email.is_empty() {
            card.set_list("EMAIL", &[(vec![], email.to_string())]);
        }
        self.leave_form(move |me| {
            me.select_people(&[]);
            me.show(Editing::New(book, card));
            if group { me.name.grab_focus(); } else { me.contact.focus_name(); }
        });
    }

    /// Wait for sync before selecting the first contact for a screenshot.
    #[cfg(feature = "dev-shots")]
    pub fn select_first_later(self: &Rc<Self>) {
        if let Ok(t) = std::env::var("THURN_SHOT_CONTACT") {
            self.search.set_text(&t);
        }
        let w = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
            if let Some(me) = w.upgrade()
                && me.people.visible.n_items() > 0
            {
                me.people.selection.select_item(0, true);
            }
        });
    }

}

struct Widgets {
    me: Rc<AddressBook>,
    book_actions: gtk::Box,
    new_book: gtk::Button,
    rename_book: gtk::Button,
    remove_book: gtk::Button,
    import: gtk::Button,
    export: gtk::Button,
    new_contact: gtk::Button,
    write: gtk::Button,
    delete: gtk::Button,
    sync: gtk::Button,
}

impl Widgets {
    fn build_window(gui: &Rc<Gui>) -> Self {
        let window = gtk::Window::builder().title("Address Book — thurn").default_width(1100).default_height(720).build();
        window.set_application(gui.window.application().as_ref());
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let new_contact = gtk::Button::with_label("New Contact");
        let import = gtk::Button::with_label("Import…");
        let export = gtk::Button::with_label("Export…");
        export.set_tooltip_text(Some("Save all cached contacts in the selected address book as a vCard file"));
        let new_list = gtk::Button::with_label("New List");
        let write = gtk::Button::with_label("Write");
        let delete = gtk::Button::with_label("Delete");
        delete.set_tooltip_text(Some("Delete the contact, or remove collected addresses from the list (Delete key)"));
        let sync = gtk::Button::with_label("Sync");
        let search = gtk::SearchEntry::builder().placeholder_text("Search names, addresses, organizations").hexpand(true).build();
        for b in [&new_contact, &new_list, &import, &export, &delete] {
            bar.append(b);
        }
        bar.append(&search);
        bar.append(&sync);
        let books_list = gtk::ListBox::new();
        books_list.add_css_class("navigation-sidebar");
        let people = People::new();
        let grid = gtk::Grid::builder().row_spacing(6).column_spacing(10).build();
        let label = |t: &str| gtk::Label::builder().label(t).xalign(1.0).yalign(0.0).width_chars(13).justify(gtk::Justification::Right).css_classes(["dim"]).build();
        let name = gtk::Entry::builder().hexpand(true).build();
        let (members, members_s) = text_area(8);
        grid.attach(&label("Name"), 0, 0, 1, 1);
        grid.attach(&name, 1, 0, 1, 1);
        let contact = crate::contactform::ContactForm::new(&window);
        let person_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        person_box.append(&contact.widget);
        let group_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let member_input = gtk::Entry::builder().placeholder_text("Find a contact in this address book").hexpand(true).build();
        let insert = gtk::Button::with_label("Add");
        let input = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        input.append(&member_input);
        input.append(&insert);
        group_box.append(&input);
        group_box.append(&gtk::Label::builder().label("Or paste one name or email address per line.").xalign(0.0).wrap(true).css_classes(["dim"]).build());
        group_box.append(&members_s);
        let member_status = gtk::Label::builder().xalign(0.).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(50).selectable(true).build();
        group_box.append(&member_status);
        let field = member_input.downgrade();
        insert.connect_clicked(move |_| if let Some(e) = field.upgrade() { e.emit_activate(); });
        members_s.set_vexpand(true);
        let save = gtk::Button::with_label("Save");
        save.add_css_class("suggested-action");
        let revert = gtk::Button::with_label("Revert");
        let add = gtk::Button::with_label("Save as Contact…");
        add.set_visible(false);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        buttons.append(&add);
        buttons.append(&revert);
        buttons.append(&save);
        let title = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).build();
        let form = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let destination_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        destination_row.append(&gtk::Label::builder().label("Save in").css_classes(["dim"]).build());
        let destination = gtk::DropDown::from_strings(&[]);
        destination.set_hexpand(true);
        destination_row.append(&destination);
        form.append(&destination_row);
        form.append(&grid);
        form.append(&person_box);
        form.append(&group_box);
        let empty = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).valign(gtk::Align::Center).vexpand(true).build();
        let hint = gtk::Label::builder().wrap(true).css_classes(["dim"]).build();
        empty.append(&hint);
        let empty_new = gtk::Button::builder().label("New Contact").halign(gtk::Align::Center).build();
        empty.append(&empty_new);
        let right = gtk::Box::new(gtk::Orientation::Vertical, 8);
        right.set_margin_start(12);
        right.set_margin_end(12);
        right.set_margin_top(8);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        title.set_hexpand(true);
        title.set_max_width_chars(54);
        title.set_selectable(true);
        write.set_valign(gtk::Align::Start);
        header.append(&title);
        header.append(&write);
        right.append(&header);
        right.append(&empty);
        let scroll = gtk::ScrolledWindow::builder().child(&form).vexpand(true).build();
        form.bind_property("visible", &scroll, "visible").sync_create().build();
        crate::adaptive::fields(&grid, &scroll);
        right.append(&scroll);
        right.append(&buttons);
        let mid = gtk::Paned::new(gtk::Orientation::Horizontal);
        mid.set_start_child(Some(&gtk::ScrolledWindow::builder().child(&people.view).width_request(260).build()));
        mid.set_end_child(Some(&right));
        mid.set_position(300);
        mid.set_shrink_start_child(false);
        mid.set_shrink_end_child(false);
        let outer = gtk::Paned::new(gtk::Orientation::Horizontal);
        let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 4);
        sidebar.append(&gtk::ScrolledWindow::builder().child(&books_list).width_request(170).vexpand(true).build());
        let book_actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let new_book = gtk::Button::with_label("+ Local Address Book");
        new_book.add_css_class("flat");
        let rename_book = gtk::Button::from_icon_name("document-edit-symbolic");
        let remove_book = gtk::Button::from_icon_name("user-trash-symbolic");
        rename_book.set_tooltip_text(Some("Rename local address book"));
        remove_book.set_tooltip_text(Some("Delete local address book"));
        book_actions.append(&rename_book);
        book_actions.append(&remove_book);
        sidebar.append(&book_actions);
        sidebar.append(&new_book);
        outer.set_start_child(Some(&sidebar));
        outer.set_end_child(Some(&mid));
        outer.set_shrink_start_child(false);
        outer.set_shrink_end_child(false);
        outer.set_position(190);
        outer.set_vexpand(true);
        let status = gtk::Label::builder().xalign(0.0).css_classes(["dim"]).ellipsize(gtk::pango::EllipsizeMode::End).build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.set_margin_start(8);
        root.set_margin_end(8);
        root.set_margin_top(8);
        root.set_margin_bottom(6);
        root.append(&crate::adaptive::toolbar(&bar, &[(&new_list, ""), (&import, ""), (&export, "")]));
        root.append(&outer);
        root.append(&status);
        window.set_child(Some(&root));

        let me = Rc::new(AddressBook {
            window: window.clone(),
            gui: Rc::downgrade(gui),
            new_list: new_list.clone(),
            books_list: books_list.clone(),
            people,
            search: search.clone(),
            books: Default::default(),
            picks: Default::default(),
            entries: Default::default(),
            collected: Default::default(),
            collected_generation: Cell::new(0),
            editing: RefCell::new(Editing::Nothing),
            pristine_form: RefCell::default(),
            shown_book: Cell::new(0),
            asking: Cell::new(false),
            saving: Cell::new(false),
            rebuilding_lists: Cell::new(false),
            loading: Cell::new(false),
            sidebar_request: Default::default(),
            again: Cell::new(false),
            jobs: Default::default(),
            title, hint, empty, empty_new, destination, destination_row, destination_ids: Default::default(),
            write: write.clone(), delete: delete.clone(), saved_match: Cell::new(None),
            member_status, member_input, member_index: Default::default(), completion: crate::complete::AddressCompletion::new(gui),
            name,
            name_row: grid.clone(),
            contact,
            members,
            person_box,
            group_box,
            form,
            save: save.clone(),
            revert: revert.clone(),
            add: add.clone(),
            status,
        });
        Self { me, book_actions, new_book, rename_book, remove_book, import, export, new_contact, write, delete, sync }
    }

    fn wire(self) -> Rc<AddressBook> {
        let Self { me, book_actions, new_book, rename_book, remove_book, import, export, new_contact, write, delete, sync } = self;
        me.wire_rows();
        me.wire_members();
        let (books_list, people, search, window) = (&me.books_list, &me.people.view, &me.search, &me.window);
        let w = Rc::downgrade(&me);
        let actions = book_actions.clone();
        actions.set_visible(false);
        books_list.connect_row_selected(move |_, _| {
            actions.set_visible(w.upgrade().and_then(|me| me.book()).is_some_and(|b| b.account == LOCAL_PIM));
            if let Some(me) = w.upgrade() && !me.rebuilding_lists.get() {
                let target = me.pick();
                let previous = me.picks.borrow().get(me.shown_book.get() as usize).cloned().unwrap_or(Pick::All);
                if me.dirty() { me.select_book(&previous); }
                me.leave_form(move |me| {
                    me.select_book(&target);
                    me.show(Editing::Nothing);
                    me.fill_people();
                });
            }
        });
        let w = Rc::downgrade(&me);
        me.people.selection.connect_selection_changed(move |_, _, _| {
            if let Some(me) = w.upgrade() && !me.rebuilding_lists.get() {
                me.change_person();
            }
        });
        // Write has its own button. Clicking the selected row or the space below it clears the
        // selection.
        let unselect = gtk::GestureClick::new();
        unselect.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(&me);
        unselect.connect_pressed(move |gesture, n, x, y| {
            let Some(me) = w.upgrade() else { return };
            let mods = gesture.current_event_state();
            if n != 1 || mods.intersects(crate::SHORTCUT | gtk::gdk::ModifierType::SHIFT_MASK) {
                return;
            }
            let view = &me.people.view;
            let mut hit = view.pick(x, y, gtk::PickFlags::DEFAULT);
            while let Some(widget) = hit {
                if widget == *view {
                    me.people.selection.unselect_all();
                    break;
                }
                hit = widget.parent();
                if hit.as_ref() == Some(view.upcast_ref()) {
                    if me.people.selection.selection().size() == 1 && widget.state_flags().contains(gtk::StateFlags::SELECTED) {
                        me.people.selection.unselect_all();
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                    }
                    break;
                }
            }
        });
        people.add_controller(unselect);
        let w = Rc::downgrade(&me);
        search.connect_search_changed(move |_| {
            if let Some(me) = w.upgrade() {
                me.saved_match.set(None);
                me.people.restore.take();
                me.refresh_people(false, &[]);
                me.reload_collected();
            }
        });
        let on = |b: &gtk::Button, f: fn(&Rc<AddressBook>)| {
            let w = Rc::downgrade(&me);
            b.connect_clicked(move |_| {
                if let Some(me) = w.upgrade() {
                    f(&me);
                }
            });
        };
        on(&new_book, |me| me.local_book_dialog(None));
        on(&rename_book, |me| {
            if let Some(b) = me.book().filter(|b| b.account == LOCAL_PIM) { me.local_book_dialog(Some(b)); }
        });
        on(&remove_book, AddressBook::delete_local_book);
        on(&import, AddressBook::choose_contact_file);
        on(&export, AddressBook::export_book);
        for button in [&new_contact, &me.empty_new] { on(button, AddressBook::new_person); }
        on(&me.new_list, |me| me.new_card(true, "New List", "", None));
        on(&write, |me| me.write_to());
        on(&delete, |me| me.delete());
        on(&sync, |me| me.sync());
        on(&me.save, |me| me.save());
        on(&me.add, |me| {
            let current = me.editing.borrow().clone();
            if let Editing::Collected(c) = current {
                me.new_card(false, c.name.as_deref().unwrap_or(""), &c.email, None);
            }
        });
        on(&me.revert, |me| {
            let e = match me.editing.borrow().clone() {
                Editing::Old(old) => me.entries.borrow().iter().find(|e| e.id == old.id).cloned().map(Editing::Old).unwrap_or(Editing::Nothing),
                other => other,
            };
            me.show(e);
        });
        let keys = gtk::EventControllerKey::new();
        let w = Rc::downgrade(&me);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(me) = w.upgrade() else { return glib::Propagation::Proceed };
            let ctrl = state.intersects(crate::SHORTCUT);
            match key {
                gtk::gdk::Key::s if ctrl => me.save(),
                gtk::gdk::Key::n if ctrl => me.new_card(false, "", "", None),
                gtk::gdk::Key::f if ctrl => {
                    me.search.grab_focus();
                }
                gtk::gdk::Key::Escape => me.window.close(),
                gtk::gdk::Key::Delete | gtk::gdk::Key::KP_Delete
                    if GtkWindowExt::focus(&me.window).is_some_and(|f| f == *me.people.view.upcast_ref::<gtk::Widget>() || f.is_ancestor(&me.people.view)) =>
                {
                    me.delete()
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        window.add_controller(keys);
        let w = Rc::downgrade(&me);
        window.connect_close_request(move |_| {
            let Some(me) = w.upgrade() else { return glib::Propagation::Proceed };
            if me.saving.get() || me.asking.get() { return glib::Propagation::Stop; }
            if me.dirty() {
                me.leave_form(|me| me.window.close());
                return glib::Propagation::Stop;
            }
            if let Some(g) = me.gui() { g.windows.address_book.take(); }
            glib::Propagation::Proceed
        });
        me
    }
}

impl Gui {
    pub(crate) fn address_book(self: &Rc<Self>) -> Rc<AddressBook> {
        if let Some(w) = self.windows.address_book.borrow().as_ref() {
            w.window.present();
            return w.clone();
        }
        let me = Widgets::build_window(self).wire();
        *self.windows.address_book.borrow_mut() = Some(me.clone());
        if !self.contacts.ready() {
            self.reload_contacts();
        }
        me.reload();
        me.show(Editing::Nothing);
        me.window.present();
        if !ab::accounts(&self.cfg()).is_empty() {
            me.sync();  // Refresh remote entries without blocking the window.
        }
        me
    }

    /// Open the sender's existing card when present, otherwise prefill a new contact.
    pub(crate) fn add_sender(self: &Rc<Self>) {
        let Some(row) = self.list.selected() else { return };
        let email = self.store.sender_addr(row.id).ok().flatten().unwrap_or_default();
        if email.is_empty() {
            return;
        }
        let name = if row.sender.contains('@') { String::new() } else { row.sender.clone() };
        let account = self.account_of(row.folder_id);
        self.address_book().sidebar_action(SidebarRequest::Sender(name, email, account));
    }

    pub(crate) fn compose_to(self: &Rc<Self>, to: Vec<Addr>) {
        let Some(account) = self.mail_account_for(self.list.selected().map(|r| r.folder_id)) else { return };
        let Ok(mut d) = thurn_core::compose::Draft::new(&self.cfg(), &account) else { return };
        d.to = to;
        crate::compose::Compose::open(self, d, None, None);
    }

    /// Rebuilds the completion list (and the checks' history) from the index.
    pub(crate) fn reload_contacts(self: &Rc<Self>) {
        let generation = self.contacts_generation.get() + 1;
        self.contacts_generation.set(generation);
        let rx = self.contacts.reload(&self.paths);
        let g = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if crate::jobs::reply(rx).await.is_err() { return; }
            if let Some(g) = g.upgrade() && g.contacts_generation.get() == generation {
                g.refresh_sidebar(crate::sidebar::Tab::Contacts);
                if let Some(w) = g.windows.address_book.borrow().as_ref() { w.reload(); }
            }
        });
    }

    /// Refresh address books on startup and every 15 minutes. Report errors in Activity.
    pub(crate) fn start_contacts_sync(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_secs(5), move || {
            if let Some(g) = weak.upgrade() { g.contact_sync.request(); }
        });
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_secs(15 * 60), move || {
            let Some(g) = weak.upgrade() else { return glib::ControlFlow::Break };
            g.contact_sync.request();
            glib::ControlFlow::Continue
        });
    }

    pub(crate) fn refresh_contacts_if_due(self: &Rc<Self>) {
        if self.windows.address_book.borrow().as_ref().is_some_and(|w| w.jobs.busy()) || !self.contact_sync.start() { return; }
        let accounts = ab::accounts(&self.cfg());
        if accounts.is_empty() { self.contact_sync.finish(false); return; }
        let network = self.connectivity.network.clone();
        let paths = self.paths.clone();
        let weak = Rc::downgrade(self);
        crate::jobs::run("contact-sync", move || {
            let mut batch = crate::tools::PimBatch::default();
            let mut retry = false;
            for a in accounts {
                if !network.online() { retry = true; break; }
                let result = thurn_core::send::block_on(network.read(ab::sync(&a, &paths)));
                retry |= batch.add(a.name, result);
            }
            Ok((batch, retry))
        }, move |result| {
            let Some(g) = weak.upgrade() else { return };
            let mut lines = vec![];
            g.engine.pim_sync_finished();
            let (batch, retry) = result.unwrap_or_else(|e| {
                g.record_activity(&e, true);
                lines.push((e, true));
                (Default::default(), false)
            });
            g.contact_sync.finish(retry);
            batch.finish(&g, crate::tools::Service::Contacts, &mut lines);
            if let Some(book) = g.windows.address_book.borrow().as_ref() {
                book.reload();
                book.status.set_text(crate::connectivity::refresh_status(&lines, retry, g.connectivity.network.online()));
            }
            if lines.iter().any(|(_, error)| !error) { g.reload_contacts(); }
        });
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;

    #[test]
    fn preserves_and_removes_unresolved_members_by_uid() {
        let book = Book { id: 1, account: "test".into(), url: String::new(), name: "Contacts".into() };
        let original = vec!["missing-a".into(), "missing-b".into()];
        let index = MemberIndex::new(book.id, &[], &original);
        assert_eq!(index.review("missing-b").validated().unwrap(), ["missing-b"]);
        assert!(index.review("unknown").validated().is_err());
    }
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn contact_edits_survive_navigation_refresh_and_failed_save() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    use crate::local_pim_test::find;
    let (_app, g, _db, _, _) = test_mailboxes()?;
    local_pim::create_book(&g.paths, "Friends")?;
    let closed = g.address_book();
    closed.reload();
    assert!(closed.loading.get());
    closed.window.close();
    let a = g.address_book();
    wait(|| !closed.loading.get());
    assert!(!closed.current() && closed.books.borrow().is_empty());
    wait(|| !a.loading.get());
    let book = a.books.borrow()[0].clone();
    let acct = g.cfg().pim_account(&book.account)?;
    for name in ["Alice", "Bob"] {
        let mut card = Card::new(&ab::new_uid(), name);
        card.set_list("TEL", &[(vec![], "12345".into())]);
        thurn_core::send::block_on(ab::save(&acct, &g.paths, &book, None, &card))?;
    }
    a.reload();
    wait(|| !a.loading.get());
    let select = |index| a.people.selection.select_item(index, true);
    let phone = || find(a.contact.widget.upcast_ref(), &|e: &gtk::Entry| e.text() == "12345").unwrap();
    select(0);
    let field = phone();
    field.set_text("67890");
    assert!(a.dirty());
    a.search.set_text("Bob");
    a.fill_people();
    a.reload();
    wait(|| !a.loading.get());
    assert_eq!(a.people.visible.n_items(), 2);
    assert_eq!(a.people.selection.selection().minimum(), 0);
    select(1);
    click_dialog("Cancel");
    wait(|| !a.asking.get());
    assert_eq!(a.people.selection.selection().minimum(), 0);
    assert_eq!(field.text(), "67890");
    select(1);
    click_dialog("Save");
    wait(|| !a.saving.get() && !a.asking.get());
    assert!(a.entries.borrow().iter().any(|e| e.card.to_string().contains("67890")));
    assert!(matches!(&*a.editing.borrow(), Editing::Old(e) if e.card.name() == "Bob"));

    // Force a real optimistic concurrency failure while editing the same card.
    let field = phone();
    field.set_text("98765");
    let bob = a.entries.borrow()[1].clone();
    thurn_core::send::block_on(ab::save(&acct, &g.paths, &book, Some(&bob), &bob.card))?;
    a.search.set_text("");
    a.reload();
    wait(|| !a.loading.get());
    select(0);
    click_dialog("Save");
    wait(|| !a.saving.get() && !a.asking.get());
    assert!(a.dirty());
    assert_eq!(field.text(), "98765");
    assert_eq!(a.people.selection.selection().minimum(), 1);
    click_dialog("Close");

    a.books_list.select_row(a.books_list.row_at_index(1).as_ref());
    click_dialog("Cancel");
    wait(|| !a.asking.get());
    assert!(matches!(a.pick(), Pick::All));
    a.new_card(true, "Group", "", None);
    click_dialog("Discard");
    wait(|| matches!(*a.editing.borrow(), Editing::New(..)));
    a.name.set_text("");
    assert!(a.dirty() && a.card_from_form().is_err());
    a.window.close();
    click_dialog("Save");
    wait(|| !a.asking.get());
    click_dialog("Close");
    assert!(a.window.is_visible() && a.dirty());
    g.request_quit();
    click_dialog("Cancel");
    wait(|| !a.asking.get());
    assert!(!g.quitting.get() && a.dirty());
    g.request_quit();
    click_dialog("Discard");
    wait(|| g.quitting.get());
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn search_refresh_keeps_selection_state() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    let (_app, gui, _store, _, _) = test_mailboxes()?;
    local_pim::create_book(&gui.paths, "Friends")?;
    let book = gui.address_book();
    wait(|| !book.loading.get());
    let target = book.books.borrow()[0].clone();
    let account = gui.cfg().pim_account(&target.account)?;
    for name in ["Bob Brown", "Bob Smith"] {
        let card = Card::new(&ab::new_uid(), name);
        thurn_core::send::block_on(ab::save(&account, &gui.paths, &target, None, &card))?;
    }
    book.reload();
    wait(|| !book.loading.get() && book.people.visible.n_items() >= 2);
    book.people.selection.select_item(1, true);
    let delete = crate::local_pim_test::find(book.window.upcast_ref(), &|b: &gtk::Button| b.label().as_deref() == Some("Delete")).unwrap();
    let selected = || matches!(&*book.editing.borrow(), Editing::Old(e) if e.card.name() == "Bob Smith");
    wait(selected);
    // Exercise a large book without doing thousands of individual disk writes.
    book.entries.borrow_mut().extend((2..3000).map(|i| Entry {
        id: 10_000 + i, book: target.id, url: String::new(), etag: String::new(),
        card: Card::new(&ab::new_uid(), &format!("Contact {i}")),
    }));
    book.fill_people();
    assert_eq!(book.people.visible.n_items(), 3000);
    let row = book.people.rows.item(1).unwrap();
    let mutations = Rc::new(std::cell::Cell::new(0));
    let count = mutations.clone();
    let handler = book.people.rows.connect_items_changed(move |_, _, removed, added|
        count.set(count.get() + removed + added));
    wait(|| book.people.view.is_mapped() && book.people.view.height() > 0);
    book.people.selection.select_item(0, false);
    let keys = || book.selected_items().into_iter().map(|item| book.person_key(item)).collect::<Vec<_>>();
    let before = keys();
    assert_eq!(before.len(), 2);
    assert!(matches!(*book.editing.borrow(), Editing::Nothing));
    // Let GTK allocate the initial visible rows and its overscan buffer.
    let frame = book.people.view.frame_clock().unwrap();
    let initial = frame.frame_counter();
    book.people.view.add_tick_callback(move |_, clock| {
        if clock.frame_counter() > initial + 2 { glib::ControlFlow::Break } else { glib::ControlFlow::Continue }
    });
    wait(|| frame.frame_counter() > initial + 2);
    let setups = Rc::new(std::cell::Cell::new(0));
    let count = setups.clone();
    let setup = book.people.factory.connect_setup(move |_, _| count.set(count.get() + 1));
    book.search.set_text("Bob");
    wait(|| book.people.visible.n_items() == 2);
    assert_eq!(keys(), before);
    assert!(matches!(*book.editing.borrow(), Editing::Nothing));
    assert_eq!(setups.get(), 0);
    book.search.insert_text(" S", &mut 3);
    wait(|| book.people.visible.n_items() == 1);
    assert_eq!(book.people.visible.item(0), Some(row));
    assert!(book.people.selection.is_selected(0));
    assert_eq!(mutations.get(), 0);
    assert_eq!(setups.get(), 0);
    book.people.factory.disconnect(setup);
    book.people.rows.disconnect(handler);
    book.reload();
    wait(|| !book.loading.get());
    assert!(selected() && delete.is_sensitive());
    assert_eq!(book.people.selection.selection().size(), 1);
    book.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn contact_details_destinations_and_lists() -> anyhow::Result<()> {
    use crate::{live::tests::{click_dialog, test_mailboxes, wait}, local_pim_test::find};
    let (_app, gui, store, ..) = test_mailboxes()?;
    for name in ["A","B"] { local_pim::create_book(&gui.paths, name)?; }
    let books = ab::books(&store, &gui.cfg())?;
    for (book, name, email) in [(&books[0], "Alice", "alice@example.org"), (&books[1], "Bea", "bea@example.org")] {
        let mut card = Card::new("common", name);
        card.set_list("EMAIL", &[(vec![], email.into())]);
        local_pim::import_cards(&gui.paths, book, vec![card])?;
    }
    let a = gui.address_book();
    wait(|| !a.loading.get() && a.window.is_mapped());
    assert!(a.empty.get_visible() && !a.form.get_visible() && !a.write.is_sensitive());
    a.empty_new.emit_clicked();
    assert!(a.destination_row.get_visible());
    a.destination.set_selected(1);
    let entry = |name: &str| find(a.form.upcast_ref(), &|e: &gtk::Entry| e.placeholder_text().as_deref() == Some(name)).unwrap();
    entry("First").set_text("Chris");
    entry("address").set_text("chris@example.org");
    assert!(!entry("Job title").get_visible());
    let menu = find(a.form.upcast_ref(), &|m: &gtk::MenuButton| m.label().as_deref() == Some("Add Field")).unwrap();
    find(menu.popover().unwrap().upcast_ref(), &|b: &gtk::Button| b.label().as_deref() == Some("Job title")).unwrap().emit_clicked();
    entry("Job title").set_text("Director");
    a.reload();
    wait(|| !a.loading.get());
    assert_eq!(a.destination_id(), Some(books[1].id));
    a.save.emit_clicked();
    wait(|| !a.saving.get() && !a.loading.get());
    assert!(matches!(&*a.editing.borrow(), Editing::Old(e) if e.book == books[1].id && e.card.text("TITLE") == "Director"));
    assert!(entry("Job title").get_visible() && a.write.is_sensitive());
    a.new_list.emit_clicked();
    wait(|| a.group_box.get_visible());
    a.name.set_text("Team");
    a.members.buffer().set_text("Bea\nbea@example.org");
    assert!(a.card_from_form().is_err());
    a.destination.set_selected(1);
    assert!(a.member_status.text().contains("1 duplicate"));
    a.member_input.grab_focus();
    a.member_input.set_text("ch");
    wait(|| a.completion.is_visible());
    a.completion.accept(0);
    assert_eq!(a.card_from_form().unwrap().2.members().len(), 2);
    a.save.emit_clicked();
    wait(|| !a.saving.get() && !a.loading.get());
    let selected = a.selected_items();
    let recipients = a.recipients(&selected);
    assert_eq!(recipients.addresses.iter().map(|a| a.email.as_str()).collect::<Vec<_>>(), ["bea@example.org", "chris@example.org"]);
    a.write.emit_clicked();
    click_dialog("Cancel");
    a.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn contact_import_review_and_collected() -> anyhow::Result<()> {
    use crate::{live::tests::{test_mailboxes, wait}, local_pim_test::find};
    let (_app, gui, store, ..) = test_mailboxes()?;
    for name in ["A", "B"] { local_pim::create_book(&gui.paths, name)?; }
    let books = ab::books(&store, &gui.cfg())?;
    local_pim::import_cards(&gui.paths, &books[0], vec![Card::new("same", "Original")])?;
    let a = gui.address_book();
    wait(|| !a.loading.get() && a.window.is_mapped());
    a.reload();
    for name in ["contacts.vcf", "second.vcf"] {
        let file = gui.paths.data_dir.join(name);
        std::fs::write(&file, Card::new("same", "Changed").to_string())?;
        a.open_contact_file(&gio::File::for_path(file));
    }
    let dialogs = || gtk::Window::list_toplevels().into_iter().filter_map(|x| x.downcast::<gtk::Window>().ok())
        .filter(|w| w.title().as_deref() == Some("Import Contacts")).collect::<Vec<_>>();
    wait(|| dialogs().len() == 2);
    let mut files = dialogs();
    files.pop().unwrap().close();
    let dlg = files.pop().unwrap().upcast::<gtk::Widget>();
    let button = find(&dlg, &|b: &gtk::Button| b.label().as_deref() == Some("Import")).unwrap();
    let toggle = find(&dlg, &|b: &gtk::CheckButton| b.label().is_some_and(|s| s.contains("matching IDs"))).unwrap();
    wait(|| toggle.get_visible());
    assert!(!button.is_sensitive());
    toggle.set_active(true);
    wait(|| button.label().as_deref() == Some("Import and Replace"));
    find(&dlg, &|_: &gtk::DropDown| true).unwrap().set_selected(1);
    wait(|| button.is_sensitive() && !toggle.get_visible());
    assert!(!toggle.is_active());
    button.emit_clicked();
    wait(|| !a.jobs.busy() && !a.loading.get() && a.entries.borrow().len() == 2);
    let entries = a.entries.borrow();
    assert!(entries.iter().any(|e| e.book == books[1].id && e.card.name() == "Changed"));
    assert!(entries.iter().any(|e| e.book == books[0].id && e.card.name() == "Original"));
    drop(entries);
    a.collected.borrow_mut().push(Contact {
        name: Some("Sender".into()), email: "sender@example.org".into(), sent: 1, received: 0,
        last: 1000, in_book: false, members: vec![], forgotten: false, last_sent: 1000,
    });
    a.select_book(&Pick::Collected);
    a.fill_people();
    a.people.selection.select_item(0, true);
    assert!(a.add.get_visible() && !a.form.get_visible() && a.title.text().contains("sent mail"));
    a.add.emit_clicked();
    assert!(a.destination_row.get_visible());
    assert_eq!(a.card_from_form().unwrap().2.emails()[0].1, "sender@example.org");
    a.window.close();
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn save_keeps_filtered_contact_and_scroll() -> anyhow::Result<()> {
    use crate::{live::tests::{test_mailboxes, wait}, local_pim_test::find};
    let (_app, gui, store, ..) = test_mailboxes()?;
    local_pim::create_book(&gui.paths, "Test")?;
    let target = &ab::books(&store, &gui.cfg())?[0];
    let cards = (0..120).map(|n| Card::new(&n.to_string(), &format!("Person {n:03}")));
    local_pim::import_cards(&gui.paths, target, cards.chain([Card::new("other", "Other")]).collect())?;
    let a = gui.address_book();
    wait(|| !a.loading.get() && a.people.view.is_mapped());
    a.search.set_text("Person");
    let adj = a.people.view.vadjustment().unwrap();
    wait(|| a.people.visible.n_items() == 120 && adj.upper() > 2000.);
    let settle = || {
        let frame = a.people.view.frame_clock().unwrap();
        let until = frame.frame_counter() + 3;
        a.people.view.add_tick_callback(move |_, clock| {
            if clock.frame_counter() >= until { glib::ControlFlow::Break } else { glib::ControlFlow::Continue }
        });
        wait(|| frame.frame_counter() >= until);
    };
    settle();
    adj.set_value(1350.);
    let select = |i| a.people.selection.select_item(i, true);
    select(33);
    settle();
    let y = adj.value();
    assert!(y > 1000.);
    let first = find(a.form.upcast_ref(), &|e: &gtk::Entry| e.placeholder_text().as_deref() == Some("First")).unwrap();
    first.set_text("Changed");
    a.save.emit_clicked();
    wait(|| !a.saving.get() && !a.loading.get() && a.people.restore.get().is_none());
    settle();
    assert_eq!(a.search.text(), "Person");
    assert!(matches!(&*a.editing.borrow(), Editing::Old(e) if e.card.name() == "Changed 033"));
    assert!((adj.value() - y).abs() < 2., "expected {y} got {}", adj.value());
    a.search.set_text("");
    wait(|| a.people.visible.n_items() == 121);
    select(33);
    a.people.selection.select_item(34, false);
    let before: Vec<_> = a.selected_items().into_iter().map(|item| a.person_key(item)).collect();
    a.reload();
    wait(|| !a.loading.get());
    let after: Vec<_> = a.selected_items().into_iter().map(|item| a.person_key(item)).collect();
    assert_eq!(before, after);
    a.window.close();
    Ok(())
}
