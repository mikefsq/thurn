//! Address Book window: books, contacts, selection, and the card being edited.
use super::form::{PersonForm, Snapshot, focus};
use crate::{Gui, addresses::strings, ui::contacts::{self as area, AddressBookWindow, BookRow, Choices, ListCard, Page, PersonKind, PersonRow}, windows::Frame};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{cell::{Cell, RefCell}, collections::{BTreeSet, HashSet}, rc::{Rc, Weak}};
use thurn_app::{config::LOCAL_PIM, jobs::{self, Serial}, people::{self, Item, MAX_COLLECTED, MemberIndex, Recipients, Review, counted, member_label}, runtime::spawn};
use thurn_ical::vcard::Card;
use thurn_pim::addressbook::{self as ab, Book, Entry};
use thurn_store::{contacts::Contact, store::Store};

#[derive(Clone)]
pub enum Editing {
    Nothing,
    Old(Entry),
    /// Not saved yet.
    New(Book, Card),
    /// From the user's mail. Read only.
    Collected(Contact),
}

#[derive(Clone)]
pub enum Pick { All, Book(Book), Collected }

impl Pick {
    fn same(&self, other: &Pick) -> bool {
        match (self, other) {
            (Pick::Book(a), Pick::Book(b)) => a.id == b.id,
            (Pick::All, Pick::All) | (Pick::Collected, Pick::Collected) => true,
            _ => false,
        }
    }
}

/// Entry ID, or 0 and a collected address. Survives a reload, an index does not.
pub type Key = (i64, String);

#[derive(PartialEq)]
struct Clean { person: Snapshot, list: ListCard, destination: Option<i64> }

pub struct AddressBook {
    pub gui: Weak<Gui>,
    pub screen: AddressBookWindow,
    pub frame: Rc<Frame>,
    pub books: RefCell<Vec<Book>>,
    picks: RefCell<Vec<Pick>>,
    picked: Cell<usize>,
    pub entries: RefCell<Vec<Entry>>,
    /// Most used first.
    pub collected: RefCell<Vec<Contact>>,
    generation: Cell<u64>,
    /// Rows on screen, and the selected ones among them.
    visible: RefCell<Vec<Item>>,
    selected: RefCell<BTreeSet<usize>>,
    anchor: Cell<usize>,
    people: Rc<VecModel<PersonRow>>,
    pub editing: RefCell<Editing>,
    pub form: PersonForm,
    clean: RefCell<Option<Clean>>,
    destinations: RefCell<Vec<(i64, String)>>,
    pub destination: Cell<Option<i64>>,
    members: RefCell<MemberIndex>,
    /// Just saved. Stays listed even when the search no longer matches.
    pub saved: Cell<Option<i64>>,
    pub asking: Cell<bool>,
    pub saving: Cell<bool>,
    pub loading: Cell<bool>,
    again: Cell<bool>,
    waiting: RefCell<Vec<async_channel::Sender<()>>>,
    pub jobs: Serial<Self>,
}

impl AddressBook {
    pub fn new(gui: &Gui, screen: AddressBookWindow, frame: Rc<Frame>) -> Rc<Self> {
        let me = Rc::new(Self {
            gui: gui.weak(), screen, frame,
            books: RefCell::default(), picks: RefCell::default(), picked: Cell::default(),
            entries: RefCell::default(), collected: RefCell::default(), generation: Cell::default(),
            visible: RefCell::default(), selected: RefCell::default(), anchor: Cell::default(), people: Rc::default(),
            editing: RefCell::new(Editing::Nothing), form: PersonForm::default(), clean: RefCell::default(),
            destinations: RefCell::default(), destination: Cell::default(), members: RefCell::default(),
            saved: Cell::default(), asking: Cell::default(), saving: Cell::default(), loading: Cell::default(),
            again: Cell::default(), waiting: RefCell::default(), jobs: Serial::default(),
        });
        me.global().set_people(me.people.clone().into());
        me.form.attach(&me.fields());
        me
    }

    pub fn global(&self) -> area::Contacts<'_> { self.screen.global::<area::Contacts>() }
    pub fn fields(&self) -> area::Form<'_> { self.screen.global::<area::Form>() }
    pub fn status(&self, text: &str) { self.global().set_status(text.into()); }

    pub fn alert(&self, title: &str, detail: &str) {
        if let Some(g) = self.gui.upgrade() { g.alert_in(Some(&self.frame), title, detail); }
    }

    pub fn current(&self) -> bool { self.frame.is_open() }

    pub fn reload(self: &Rc<Self>) {
        if self.loading.replace(true) { self.again.set(true); return; }
        let me = self.clone();
        spawn(async move {
            loop {
                me.again.set(false);
                if let Err(e) = me.read().await && me.current() { me.status(&format!("Could not load contacts: {e:#}")); }
                if !me.again.get() { break; }
            }
            me.loading.set(false);
            me.waiting.take();
        });
    }

    /// Wait for a running reload.
    pub async fn ready(&self) {
        if !self.loading.get() { return; }
        let (tx, rx) = async_channel::bounded(1);
        self.waiting.borrow_mut().push(tx);
        let _ = rx.recv().await;
    }

    fn next_generation(&self) -> u64 {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.generation.get()
    }

    async fn read(self: &Rc<Self>) -> anyhow::Result<()> {
        let Some(g) = self.gui.upgrade() else { return Ok(()) };
        let (cfg, paths, query) = (g.cfg(), g.paths.clone(), self.global().get_query().to_string());
        let generation = self.next_generation();
        let (books, entries, collected) = jobs::work("contacts-read", move || people::read(&paths, &cfg, &query))
            .await.map_err(|_| anyhow::anyhow!("Contact worker interrupted"))??;
        if !self.current() || self.again.get() { return Ok(()); }
        // Rows point into the old lists. Take the keys before those go.
        let selected = self.selected_keys();
        let destination = self.books.borrow().iter().find(|b| Some(b.id) == self.destination.get()).cloned();
        let pick = self.pick();
        self.books.replace(books);
        self.entries.replace(entries);
        if self.generation.get() == generation { self.collected.replace(collected); }
        self.fill_books(&pick);
        let new = match &*self.editing.borrow() { Editing::New(_, card) => Some(card.is_group()), _ => None };
        if let Some(group) = new { self.set_destinations(destination.as_ref(), group); }
        self.refresh(&selected);
        self.refresh_members();
        if !g.app.contacts.ready() { self.status("Collecting addresses from your mail…"); }
        Ok(())
    }

    fn fill_books(&self, pick: &Pick) {
        let mut picks = vec![];
        if !self.books.borrow().is_empty() {
            picks.push(Pick::All);
            picks.extend(self.books.borrow().iter().cloned().map(Pick::Book));
        }
        picks.push(Pick::Collected);
        let row = |name: &str, detail: String| BookRow { name: name.into(), detail: detail.into() };
        let rows: Vec<_> = picks.iter().map(|p| match p {
            Pick::All => row("All Address Books", String::new()),
            Pick::Book(b) => row(&b.name, self.owner(b)),
            Pick::Collected => row("Collected Addresses", "people you've written to".into()),
        }).collect();
        self.picks.replace(picks);
        if !self.global().get_books().iter().eq(rows.iter().cloned()) { self.global().set_books(ModelRc::new(VecModel::from(rows))); }
        self.global().set_can_list(self.books.borrow().iter().any(|b| self.supports_lists(b)));
        self.select_book(pick);
    }

    /// Look up collected addresses for the search text.
    pub fn reload_collected(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        let generation = self.next_generation();
        let (paths, query, weak) = (g.paths.clone(), self.global().get_query().to_string(), Rc::downgrade(self));
        spawn(async move {
            let result = jobs::work("contacts-collected", move || Store::open_reader(&paths)?.collected_contacts(&query, MAX_COLLECTED + 1)).await;
            let Some(me) = weak.upgrade().filter(|me| me.current() && me.generation.get() == generation) else { return };
            match result {
                Ok(Ok(contacts)) => {
                    if *me.collected.borrow() == contacts { return; }
                    let selected = me.selected_keys();
                    me.collected.replace(contacts);
                    me.refresh(&selected);
                }
                Ok(Err(e)) => me.status(&format!("Could not load collected addresses: {e:#}")),
                Err(_) => me.status("Contact worker interrupted"),
            }
        });
    }

    pub fn pick(&self) -> Pick { self.picks.borrow().get(self.picked.get()).cloned().unwrap_or(Pick::All) }

    /// None for all books and for collected addresses.
    pub fn book(&self) -> Option<Book> {
        match self.pick() { Pick::Book(b) => Some(b), _ => None }
    }

    pub fn select_book(&self, pick: &Pick) {
        let index = self.picks.borrow().iter().position(|p| p.same(pick)).unwrap_or(0);
        self.picked.set(index);
        self.global().set_book(index as i32);
        self.global().set_local_book(self.book().is_some_and(|b| b.account == LOCAL_PIM));
    }

    pub fn change_book(self: &Rc<Self>, index: usize) {
        if index == self.picked.get() { return; }
        let Some(target) = self.picks.borrow().get(index).cloned() else { return };
        let me = self.clone();
        spawn(async move {
            if !me.leave().await { return; }
            me.select_book(&target);
            me.show(Editing::Nothing);
            me.global().set_people_y(0.);
            me.refresh(&[]);
        });
    }

    fn owner(&self, book: &Book) -> String {
        if book.account == LOCAL_PIM { "On this computer".into() }
        else { format!("Synced · {}", self.gui.upgrade().map(|g| g.account_label(&book.account)).unwrap_or_default()) }
    }

    pub fn book_label(&self, book: &Book) -> String { format!("{} · {}", book.name, self.owner(book)) }

    pub fn supports_lists(&self, book: &Book) -> bool {
        self.gui.upgrade().and_then(|g| g.cfg().pim_account(&book.account).ok()).is_some_and(|a| !ab::uses_graph(&a))
    }

    pub fn set_destination(&self, index: usize) {
        self.destination.set(self.destinations.borrow().get(index).map(|d| d.0));
        self.refresh_members();
    }

    fn set_destinations(&self, selected: Option<&Book>, group: bool) {
        let books = self.books.borrow();
        let choices: Vec<_> = books.iter().filter(|b| !group || self.supports_lists(b)).collect();
        let index = choices.iter().position(|b| selected.is_some_and(|s| s.id == b.id && s.url == b.url && s.account == b.account));
        let names: Vec<_> = choices.iter().map(|b| (b.id, self.book_label(b))).collect();
        let id = index.map(|i| names[i].0);
        if *self.destinations.borrow() != names || self.destination.get() != id {
            self.global().set_destination(index.map_or(-1, |i| i as i32));
            // A new model builds a new ComboBox. A reused one would turn "none" into the first book.
            let choices = Choices { names: strings(names.iter().map(|n| n.1.clone())) };
            self.global().set_destinations(ModelRc::new(VecModel::from(vec![choices])));
            self.destinations.replace(names);
            self.destination.set(id);
        }
        if index.is_none() { self.status("That address book is unavailable. Choose another destination."); }
    }

    fn key(&self, item: Item) -> Key {
        match item {
            Item::Card(i) => (self.entries.borrow()[i].id, String::new()),
            Item::Collected(i) => (0, self.collected.borrow()[i].email.clone()),
        }
    }

    pub fn selected_items(&self) -> Vec<Item> {
        let visible = self.visible.borrow();
        self.selected.borrow().iter().filter_map(|&i| visible.get(i).copied()).collect()
    }

    pub fn selected_keys(&self) -> Vec<Key> { self.selected_items().into_iter().map(|i| self.key(i)).collect() }

    fn editing_key(&self) -> Option<Key> {
        match &*self.editing.borrow() {
            Editing::Old(e) => Some((e.id, String::new())),
            Editing::Collected(c) => Some((0, c.email.clone())),
            _ => None,
        }
    }

    fn row(&self, item: Item) -> PersonRow {
        let row = |kind, name: &str, detail: &str| PersonRow { kind, name: name.into(), detail: detail.into(), selected: false };
        match item {
            Item::Card(i) => {
                let card = &self.entries.borrow()[i].card;
                if card.is_group() { row(PersonKind::List, &card.name(), &format!("{} members", card.members().len())) }
                else { row(PersonKind::Person, &card.name(), card.emails().first().map_or("", |e| &e.1)) }
            }
            Item::Collected(i) => {
                let c = &self.collected.borrow()[i];
                match c.name.as_deref().filter(|n| !n.is_empty()) {
                    Some(name) => row(PersonKind::Collected, name, &c.email),
                    None => row(PersonKind::Collected, &c.email, ""),
                }
            }
        }
    }

    /// Filter again and select `keys`, or the edited card when none of them is listed.
    pub fn refresh(self: &Rc<Self>, keys: &[Key]) {
        let dirty = self.dirty();
        let query = self.global().get_query().to_lowercase();
        let pick = self.pick();
        let keep = self.editing_key();
        // An edited or just saved card stays listed.
        let pinned = keep.as_ref().map(|k| k.0).filter(|&id| dirty || self.saved.get() == Some(id));
        let mut visible = vec![];
        if !matches!(pick, Pick::Collected) {
            let book = self.book().map(|b| b.id);
            visible.extend(self.entries.borrow().iter().enumerate()
                .filter(|(_, e)| book.is_none_or(|b| b == e.book) && (pinned == Some(e.id) || e.card.matches(&query)))
                .map(|(i, _)| Item::Card(i)));
        }
        let (n_cards, mut n_collected) = (visible.len(), 0);
        if matches!(pick, Pick::All | Pick::Collected) {
            for (i, c) in self.collected.borrow().iter().enumerate() {
                let found = query.is_empty() || c.email.to_lowercase().contains(&query)
                    || c.name.as_ref().is_some_and(|n| n.to_lowercase().contains(&query));
                if !found { continue; }
                n_collected += 1;
                if n_collected <= MAX_COLLECTED { visible.push(Item::Collected(i)); }
            }
        }
        self.visible.replace(visible);
        let rows: Vec<_> = self.visible.borrow().iter().map(|&i| self.row(i)).collect();
        if rows.len() == self.people.row_count() {
            for (i, mut row) in rows.into_iter().enumerate() {
                let old = self.people.row_data(i).unwrap_or_default();
                row.selected = old.selected;
                if row != old { self.people.set_row_data(i, row); }
            }
        } else {
            self.people.set_vec(rows);
        }
        self.select_people(keys);
        if self.selected.borrow().is_empty() && let Some(key) = keep { self.select_people(&[key]); }
        if !dirty { self.selection_changed(); }
        if self.jobs.busy() { return; }
        let mut parts = vec![];
        if !matches!(pick, Pick::Collected) { parts.push(format!("{n_cards} contacts")); }
        let more = n_collected > MAX_COLLECTED;
        if matches!(pick, Pick::All | Pick::Collected) {
            parts.push(if more { format!("more than {MAX_COLLECTED} collected addresses") } else { format!("{n_collected} collected addresses") });
        }
        let mut text = parts.join(", ");
        if more { text += &format!(" (the {MAX_COLLECTED} you use most are shown; search for the rest)"); }
        self.status(&text);
    }

    pub fn select_people(&self, keys: &[Key]) {
        let mut wanted: HashSet<&Key> = keys.iter().collect();
        let mut rows = BTreeSet::new();
        for (i, &item) in self.visible.borrow().iter().enumerate() {
            if wanted.is_empty() { break; }
            if wanted.remove(&self.key(item)) { rows.insert(i); }
        }
        if let Some(&first) = rows.first() { self.set_cursor(first); self.anchor.set(first); }
        self.publish(rows);
    }

    pub fn select_only(self: &Rc<Self>) {
        if self.visible.borrow().len() == 1 { self.choose_rows(BTreeSet::from([0])); }
    }

    pub fn drop_collected(self: &Rc<Self>, emails: &[String]) {
        self.next_generation();
        self.collected.borrow_mut().retain(|c| !emails.contains(&c.email));
        // The rows still point at the old list. Nothing may read them before the refresh.
        self.visible.take();
        self.selected.take();
        self.show(Editing::Nothing);
        self.refresh(&[]);
    }

    fn set_cursor(&self, row: usize) { self.global().set_cursor(row as i32); }

    fn publish(&self, rows: BTreeSet<usize>) {
        for i in 0..self.people.row_count() {
            let mut row = self.people.row_data(i).unwrap_or_default();
            if row.selected != rows.contains(&i) {
                row.selected = !row.selected;
                self.people.set_row_data(i, row);
            }
        }
        self.selected.replace(rows);
    }

    /// The user changed the selection. Unsaved edits ask first.
    pub fn choose_rows(self: &Rc<Self>, rows: BTreeSet<usize>) {
        if !self.dirty() {
            self.publish(rows);
            return self.selection_changed();
        }
        let target: Vec<Key> = { let visible = self.visible.borrow(); rows.iter().filter_map(|&i| visible.get(i)).map(|&i| self.key(i)).collect() };
        let current = Vec::from_iter(self.editing_key());
        self.select_people(&current);
        if current == target { return; }
        let me = self.clone();
        spawn(async move {
            if me.leave().await {
                me.select_people(&target);
                me.selection_changed();
            }
        });
    }

    pub fn click(self: &Rc<Self>, row: usize, toggle: bool, extend: bool) {
        if row >= self.visible.borrow().len() { return; }
        self.set_cursor(row);
        let mut rows = self.selected.borrow().clone();
        if extend {
            let anchor = self.anchor.get().min(self.visible.borrow().len() - 1);
            if !toggle { rows.clear(); }
            rows.extend(anchor.min(row)..=anchor.max(row));
        } else {
            self.anchor.set(row);
            // A click on the only selected row clears it.
            let only = rows.len() == 1 && rows.contains(&row);
            if toggle { if !rows.remove(&row) { rows.insert(row); } }
            else { rows = if only { BTreeSet::new() } else { BTreeSet::from([row]) }; }
        }
        self.choose_rows(rows);
    }

    pub fn step(self: &Rc<Self>, row: usize, select: bool, extend: bool) {
        if row >= self.visible.borrow().len() { return; }
        self.set_cursor(row);
        if extend { return self.click(row, !select, true); }
        if !select { return; }
        self.anchor.set(row);
        self.choose_rows(BTreeSet::from([row]));
    }

    pub fn select_all(self: &Rc<Self>, on: bool) {
        let all = if on { self.visible.borrow().len() } else { 0 };
        self.choose_rows((0..all).collect());
    }

    pub fn selection_changed(self: &Rc<Self>) {
        let items = self.selected_items();
        match items.as_slice() {
            [] if matches!(*self.editing.borrow(), Editing::New(..)) => {}
            [one] => {
                let selected = match *one {
                    Item::Card(i) => Editing::Old(self.entries.borrow()[i].clone()),
                    Item::Collected(i) => Editing::Collected(self.collected.borrow()[i].clone()),
                };
                let same = match (&selected, &*self.editing.borrow()) {
                    (Editing::Old(a), Editing::Old(b)) => a.id == b.id && a.etag == b.etag,
                    (Editing::Collected(a), Editing::Collected(b)) => a.email == b.email,
                    _ => false,
                };
                if !same { self.show(selected); }
            }
            _ => self.show(Editing::Nothing),
        }
        self.update_actions(&items);
    }

    pub fn show(&self, what: Editing) {
        let (c, f) = (self.global(), self.fields());
        focus(&f, "");
        let card = match &what {
            Editing::Old(Entry { card, .. }) | Editing::New(_, card) => Some(card),
            _ => None,
        };
        let page = match &what {
            Editing::Nothing => Page::None,
            Editing::Collected(_) => Page::Collected,
            _ if card.is_some_and(Card::is_group) => Page::List,
            _ => Page::Person,
        };
        let (title, about) = match &what {
            Editing::Nothing => Default::default(),
            Editing::Old(e) => (e.card.name(), self.books.borrow().iter().find(|b| b.id == e.book).map(|b| self.book_label(b)).unwrap_or_default()),
            Editing::New(..) => (if page == Page::List { "New list" } else { "New contact" }.into(), String::new()),
            Editing::Collected(c) => (c.name.clone().unwrap_or_else(|| "Collected address".into()), describe(c)),
        };
        let fresh = matches!(what, Editing::New(..));
        c.set_title(title.into());
        c.set_title_big(!fresh);
        c.set_about(about.into());
        c.set_about_small(page != Page::Collected);
        c.set_hint("Select a contact or create one.".into());
        c.set_offer_new(true);
        c.set_fresh(fresh);
        self.destination.set(None);
        if let Editing::New(book, _) = &what { self.set_destinations(Some(book), page == Page::List); }
        let mut list = ListCard::default();
        if let Some(card) = card {
            if card.is_group() {
                let entries = self.entries.borrow();
                let book = match &what { Editing::Old(e) => Some(e.book), _ => None };
                let members: Vec<_> = card.members().into_iter()
                    .map(|uid| entries.iter().find(|e| Some(e.book) == book && e.card.uid() == uid).map(|e| member_label(&e.card)).unwrap_or(uid)).collect();
                list = ListCard { name: card.name().into(), members: members.join("\n").into(), input: "".into() };
            } else {
                self.form.load(&f, card, fresh);
            }
        }
        c.set_list(list);
        c.set_page(page);
        c.set_form_y(0.);
        self.editing.replace(what);
        self.refresh_members();
        if page == Page::None || fresh { self.update_actions(&[]); }
        self.mark_clean();
    }

    pub fn focus(&self, field: &str) { focus(&self.fields(), field); }

    fn snapshot(&self) -> Clean {
        Clean { person: self.form.snapshot(&self.fields()), list: self.global().get_list(), destination: self.destination.get() }
    }

    pub fn mark_clean(&self) {
        let editable = matches!(*self.editing.borrow(), Editing::Old(_) | Editing::New(..));
        self.clean.replace(editable.then(|| self.snapshot()));
    }

    pub fn dirty(&self) -> bool { self.clean.borrow().as_ref().is_some_and(|c| *c != self.snapshot()) }

    fn recipients(&self, items: &[Item]) -> Recipients { people::recipients(items, &self.entries.borrow(), &self.collected.borrow()) }

    fn update_actions(&self, items: &[Item]) {
        let c = self.global();
        let collected = !items.is_empty() && items.iter().all(|i| matches!(i, Item::Collected(_)));
        c.set_delete_text(if collected { "Remove…" } else { "Delete" }.into());
        c.set_can_delete(collected || items.len() == 1);
        let recipients = self.recipients(items).addresses.len();
        if items.len() > 1 {
            c.set_about(format!("{} selected · {}", items.len(), counted(recipients, "recipient")).into());
            c.set_about_small(false);
            c.set_offer_new(false);
            c.set_hint(if recipients == 0 { "No email addresses in this selection." } else { "Choose Write to review the recipients." }.into());
        }
        c.set_show_write(!items.is_empty());
        c.set_can_write(recipients > 0);
        c.set_write_tip(if recipients == 0 { "Select contacts with email addresses" } else { "Compose a message to the selected contacts" }.into());
    }

    /// Lists take members from their own book only.
    fn refresh_members(&self) {
        let target = match &*self.editing.borrow() {
            Editing::New(_, card) if card.is_group() => Some((self.destination.get(), vec![])),
            Editing::Old(e) if e.card.is_group() => Some((Some(e.book), e.card.members())),
            _ => None,
        };
        let index = target.map(|(book, original)| book.map(|b| MemberIndex::new(b, &self.entries.borrow(), &original)).unwrap_or_default());
        let list = index.is_some();
        self.members.replace(index.unwrap_or_default());
        if list { self.members_changed(); }
    }

    pub fn member_matches(&self, query: &str) -> Vec<String> { self.members.borrow().matches(query) }

    pub fn review_members(&self) -> Review {
        let list = self.global().get_list();
        self.members.borrow().review(&format!("{}\n{}", list.members, list.input))
    }

    pub fn members_changed(&self) { self.global().set_member_status(self.review_members().summary().into()); }

    /// Move the typed member to the end of the list.
    pub fn insert_member(&self) {
        let mut list = self.global().get_list();
        if list.input.trim().is_empty() { return; }
        let gap = if list.members.is_empty() || list.members.ends_with('\n') { "" } else { "\n" };
        list.members = format!("{}{gap}{}", list.members, list.input.trim()).into();
        list.input = "".into();
        self.global().set_list(list);
        self.members_changed();
    }

    pub fn write(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        let items = self.selected_items();
        let recipients = self.recipients(&items);
        if recipients.addresses.is_empty() { return; }
        if self.dirty() { return self.status("Save or revert your changes before writing."); }
        let me = self.clone();
        spawn(async move {
            if items.len() > 1 || !recipients.lists.is_empty() {
                let title = format!("Write to {}?", counted(recipients.addresses.len(), "recipient"));
                if g.choose(Some(&me.frame), &title, &recipients.describe(items.len()), &["Cancel", "Compose"], Some(1)).await != 1 { return; }
            }
            let Some(account) = g.mail_account_for(g.selected_row().map(|r| r.folder_id)) else { return };
            let Ok(mut draft) = thurn_mail::compose::Draft::new(&g.cfg(), &account) else { return };
            draft.to = recipients.addresses;
            g.compose_draft(draft);
        });
    }
}

fn describe(c: &Contact) -> String {
    let when = thurn_base::format_local(c.last, "%Y-%m-%d");
    let mut how = vec![];
    if c.sent > 0 { how.push(format!("you wrote to them {}", if c.sent == 1 { "once".into() } else { format!("{} times", c.sent) })); }
    if c.received > 0 { how.push(format!("{} from them", counted(c.received as usize, "message"))); }
    format!("{}\n\nCollected from sent mail · {}\nLast message · {when}\n\nRemoving this address hides it from suggestions until you write again. Your mail stays intact.",
        c.email, how.join(", "))
}
