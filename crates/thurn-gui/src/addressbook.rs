//! Manage local and synced contacts, groups, and collected addresses. Read from the local cache
//! and perform server requests on a worker thread.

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

fn group_member_ids(text: &str, original_members: &[String], book: &Book, entries: &[Entry]) -> Result<Vec<String>, String> {
    let mut uids = vec![];
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if original_members.iter().any(|uid| uid == l) {
            uids.push(l.to_string());
            continue;
        }
        let a = thurn_core::compose::parse_addrs(l).into_iter().next();
        let found = entries.iter().filter(|e| e.book == book.id && !e.card.is_group()).find(|e| match &a {
            Some(a) if !a.email.is_empty() => e.card.emails().iter().any(|x| x.1.eq_ignore_ascii_case(&a.email)),
            _ => e.card.name().eq_ignore_ascii_case(l),
        });
        match found {
            Some(e) => uids.push(e.card.uid()),
            None => return Err(format!("{l}: not a contact in {}; add them first", book.name)),
        }
    }
    Ok(uids)
}

/// Collected addresses shown at most (search finds the rest).
const MAX_COLLECTED: usize = 1000;

pub struct AddressBook {
    pub window: gtk::Window,
    gui: Weak<Gui>,
    new_list: gtk::Button,
    books_list: gtk::ListBox,
    people: gtk::ListBox,
    search: gtk::SearchEntry,
    books: RefCell<Vec<Book>>,
    picks: RefCell<Vec<Pick>>,
    entries: RefCell<Vec<Entry>>,
    /// Collected from your mail, most used first.
    collected: RefCell<Vec<Contact>>,
    shown: RefCell<Vec<Item>>,
    editing: RefCell<Editing>,
    pristine_card: RefCell<Option<String>>,
    rebuilding_lists: Cell<bool>,
    busy: Cell<bool>,
    jobs: crate::QueuedJobs<Self>,
    title: gtk::Label,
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

impl AddressBook {
    fn gui(&self) -> Option<Rc<Gui>> {
        self.gui.upgrade()
    }

    pub(crate) fn reload(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        *self.books.borrow_mut() = ab::books(&g.store, &g.pim_config()).unwrap_or_default();
        let mut entries = ab::entries(&g.store, &self.books.borrow()).unwrap_or_default();
        entries.sort_by_key(|e| (e.card.name().to_lowercase(), e.id));
        *self.entries.borrow_mut() = entries;
        *self.collected.borrow_mut() = g
            .contacts
            .get()
            .map(|all| all.iter().filter(|c| !c.in_book && c.members.is_empty() && c.offered()).cloned().collect())
            .unwrap_or_default();
        // Restore the selected book after the list is rebuilt.
        self.rebuilding_lists.set(true);
        let selected = self.pick();
        while let Some(c) = self.books_list.first_child() {
            self.books_list.remove(&c);
        }
        let row = |text: &str, sub: &str| {
            let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
            b.append(&gtk::Label::builder().label(text).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build());
            if !sub.is_empty() {
                b.append(&gtk::Label::builder().label(sub).xalign(0.0).css_classes(["dim", "caption"]).build());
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
                Pick::Book(bk) => self.books_list.append(&row(&bk.name, &g.account_label(&bk.account))),
                Pick::Collected => self.books_list.append(&row("Collected Addresses", "people you've written to")),
            }
        }
        let sel = picks.iter().position(|p| match (&selected, p) {
            (Pick::Book(a), Pick::Book(b)) => a.id == b.id,
            (Pick::All, Pick::All) | (Pick::Collected, Pick::Collected) => true,
            _ => false,
        }).unwrap_or(0);
        *self.picks.borrow_mut() = picks;
        if let Some(r) = self.books_list.row_at_index(sel as i32) {
            self.books_list.select_row(Some(&r));
        }
        self.rebuilding_lists.set(false);
        let lost_target = matches!(&*self.editing.borrow(), Editing::New(book, _) if !self.books.borrow().iter().any(|b| b.id == book.id));
        if lost_target { self.show(Editing::Nothing); }
        self.fill_people();
        if g.contacts.get().is_none() {
            self.status.set_text("Collecting addresses from your mail…");
        }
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
        let shown = self.shown.borrow();
        self.people.selected_rows().iter().filter_map(|r| shown.get(r.index() as usize).copied()).collect()
    }

    fn item_editing(&self, item: Item) -> Option<Editing> {
        match item {
            Item::Card(i) => self.entries.borrow().get(i).cloned().map(Editing::Old),
            Item::Collected(i) => self.collected.borrow().get(i).cloned().map(Editing::Collected),
        }
    }

    fn fill_people(self: &Rc<Self>) {
        let q = self.search.text().to_lowercase();
        let pick = self.pick();
        let book = self.book();
        let target = book.clone().or_else(|| self.books.borrow().first().cloned());
        self.new_list.set_visible(target.is_some_and(|b| self.supports_lists(&b)));
        let entries = self.entries.borrow();
        let keep = match &*self.editing.borrow() {
            Editing::Old(e) => Some(e.id),
            _ => None,
        };
        self.rebuilding_lists.set(true);
        while let Some(c) = self.people.first_child() {
            self.people.remove(&c);
        }
        let mut shown = vec![];
        let cards = !matches!(pick, Pick::Collected);
        for (i, e) in entries.iter().enumerate() {
            if !cards || book.as_ref().is_some_and(|b| b.id != e.book) {
                continue;
            }
            let name = e.card.name();
            let emails = e.card.emails();
            if !q.is_empty() && !name.to_lowercase().contains(&q) && !emails.iter().any(|x| x.1.to_lowercase().contains(&q)) && !e.card.org().to_lowercase().contains(&q) {
                continue;
            }
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            b.set_margin_top(3);
            b.set_margin_bottom(3);
            b.set_margin_start(4);
            let icon = if e.card.is_group() { "system-users-symbolic" } else { "avatar-default-symbolic" };
            b.append(&gtk::Image::from_icon_name(icon));
            let t = gtk::Box::new(gtk::Orientation::Vertical, 0);
            t.append(&gtk::Label::builder().label(&name).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build());
            let sub = if e.card.is_group() { format!("{} members", e.card.members().len()) } else { emails.first().map(|x| x.1.clone()).unwrap_or_default() };
            if !sub.is_empty() {
                t.append(&gtk::Label::builder().label(&sub).xalign(0.0).css_classes(["dim", "caption"]).ellipsize(gtk::pango::EllipsizeMode::End).build());
            }
            b.append(&t);
            self.people.append(&b);
            if keep == Some(e.id)
                && let Some(r) = self.people.last_child().and_downcast::<gtk::ListBoxRow>() {
                    self.people.select_row(Some(&r));
                }
            shown.push(Item::Card(i));
        }
        let n_cards = shown.len();
        let mut more = 0;
        if matches!(pick, Pick::All | Pick::Collected) {
            let keep_email = match &*self.editing.borrow() {
                Editing::Collected(c) => Some(c.email.clone()),
                _ => None,
            };
            let mut n = 0;
            for (i, c) in self.collected.borrow().iter().enumerate() {
                let name = c.name.clone().unwrap_or_default();
                if !q.is_empty() && !name.to_lowercase().contains(&q) && !c.email.to_lowercase().contains(&q) {
                    continue;
                }
                n += 1;
                if n > MAX_COLLECTED {
                    more += 1;
                    continue;
                }
                let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                b.set_margin_top(3);
                b.set_margin_bottom(3);
                b.set_margin_start(4);
                b.append(&gtk::Image::from_icon_name("mail-unread-symbolic"));
                let t = gtk::Box::new(gtk::Orientation::Vertical, 0);
                t.append(&gtk::Label::builder().label(if name.is_empty() { &c.email } else { &name }).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build());
                if !name.is_empty() {
                    t.append(&gtk::Label::builder().label(&c.email).xalign(0.0).css_classes(["dim", "caption"]).ellipsize(gtk::pango::EllipsizeMode::End).build());
                }
                b.append(&t);
                self.people.append(&b);
                if keep_email.as_deref() == Some(c.email.as_str())
                    && let Some(r) = self.people.last_child().and_downcast::<gtk::ListBoxRow>()
                {
                    self.people.select_row(Some(&r));
                }
                shown.push(Item::Collected(i));
            }
        }
        let n_collected = shown.len() - n_cards;
        *self.shown.borrow_mut() = shown;
        drop(entries);
        self.rebuilding_lists.set(false);
        self.selection_changed();
        if !self.busy.get() {
            let mut parts = vec![];
            if cards {
                parts.push(format!("{n_cards} contacts"));
            }
            if matches!(pick, Pick::All | Pick::Collected) {
                parts.push(format!("{} collected addresses", n_collected + more));
            }
            let mut text = parts.join(", ");
            if more > 0 {
                text.push_str(&format!(" (the {MAX_COLLECTED} you use most are shown; search for the rest)"));
            }
            self.status.set_text(&text);
        }
    }

    fn selection_changed(self: &Rc<Self>) {
        match self.selected_items().as_slice() {
            [] if !matches!(*self.editing.borrow(), Editing::New(..)) => self.show(Editing::Nothing),
            [] => {}
            [one] => {
                let Some(selected) = self.item_editing(*one) else { return };
                let keep = match (&selected, &*self.editing.borrow()) {
                    (Editing::Old(a), Editing::Old(b)) if a.id == b.id => {
                        a.etag == b.etag || self.card_from_form().ok().map(|(_, _, card)| card.to_string()) != *self.pristine_card.borrow()
                    }
                    (Editing::Collected(a), Editing::Collected(b)) => a.email == b.email,
                    _ => false,
                };
                if !keep {
                    self.show(selected);
                }
            }
            many => {
                self.show(Editing::Nothing);
                self.title.set_markup(&format!("<b>{} selected</b>", many.len()));
            }
        }
    }

    fn show(self: &Rc<Self>, what: Editing) {
        let card = match &what {
            Editing::Nothing => None,
            Editing::Old(e) => Some(e.card.clone()),
            Editing::New(_, c) => Some(c.clone()),
            Editing::Collected(c) => {
                let mut card = Card::new("", c.name.as_deref().unwrap_or(&c.email));
                card.set_list("EMAIL", &[(vec![], c.email.clone())]);
                Some(card)
            }
        };
        self.form.set_sensitive(card.is_some());
        let collected = matches!(what, Editing::Collected(_));
        self.save.set_visible(!collected);
        self.revert.set_visible(!collected);
        self.add.set_visible(collected && !self.books.borrow().is_empty());
        let card = card.unwrap_or_default();
        let group = card.is_group();
        self.title.set_markup(&match &what {
            Editing::Nothing => String::new(),
            Editing::Old(_) => format!("<b>{}</b>", glib::markup_escape_text(&card.name())),
            Editing::New(b, _) => format!("<b>New {} in {}</b>", if group { "list" } else { "contact" }, glib::markup_escape_text(&b.name)),
            Editing::Collected(c) => {
                let when = chrono::DateTime::from_timestamp(c.last, 0).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()).unwrap_or_default();
                let mut how = vec![];
                if c.sent > 0 {
                    how.push(format!("you wrote to them {}", if c.sent == 1 { "once".to_string() } else { format!("{} times", c.sent) }));
                }
                if c.received > 0 {
                    how.push(format!("{} message{} from them", c.received, if c.received == 1 { "" } else { "s" }));
                }
                format!(
                    "<b>{}</b>\n<small>Collected from your mail: {}, last on {when}.</small>",
                    glib::markup_escape_text(&card.name()),
                    how.join(", ")
                )
            }
        });
        self.name.set_text(&card.name());
        self.contact.load(&card, !collected);
        let entries = self.entries.borrow();
        let book = match &what {
            Editing::Old(e) => Some(e.book),
            Editing::New(b, _) => Some(b.id),
            _ => None,
        };
        let members: Vec<String> = card
            .members()
            .iter()
            .map(|uid| match entries.iter().find(|e| Some(e.book) == book && e.card.uid() == *uid) {
                Some(m) => Addr { name: Some(m.card.name()), email: m.card.emails().first().map(|x| x.1.clone()).unwrap_or_default() }.to_string(),
                None => uid.to_string(),
            })
            .collect();
        drop(entries);
        self.members.buffer().set_text(&members.join("\n"));
        self.person_box.set_visible(!group);
        self.group_box.set_visible(group);
        self.name_row.set_visible(group);
        *self.editing.borrow_mut() = what;
        *self.pristine_card.borrow_mut() = if matches!(*self.editing.borrow(), Editing::Old(_)) {
            self.card_from_form().ok().map(|(_, _, card)| card.to_string())
        } else {
            None
        };
    }

    /// Apply form edits to the loaded card so undisplayed properties survive.
    fn card_from_form(&self) -> Result<(Book, Option<Entry>, Card), String> {
        let (book, entry, mut card) = match &*self.editing.borrow() {
            Editing::Nothing | Editing::Collected(_) => return Err("nothing to save".into()),
            Editing::Old(e) => {
                let b = self.books.borrow().iter().find(|b| b.id == e.book).cloned().ok_or("its address book is gone")?;
                (b, Some(e.clone()), e.card.clone())
            }
            Editing::New(b, c) => (b.clone(), None, c.clone()),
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
            let uids = group_member_ids(&text_of(&self.members), &card.members(), &book, &self.entries.borrow())?;
            card.set_members(&uids);
        } else {
            self.contact.store(&mut card)?;
        }
        Ok((book, entry, card))
    }

    /// Run server I/O off the GTK thread and refresh from the local cache after completion.
    fn run(self: &Rc<Self>, what: &str, job: impl FnOnce() -> Result<String, String> + Send + 'static, after: impl FnOnce(&Rc<Self>, &str) + 'static) {
        if self.busy.replace(true) {
            let what = what.to_owned();
            self.jobs.borrow_mut().push_back(Box::new(move |me| me.run(&what, job, after)));
            return;
        }
        self.status.set_text(&format!("{what}…"));
        self.window.set_cursor_from_name(Some("progress"));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(job());
        });
        let me = Rc::clone(self);
        let mut after = Some(after);
        glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                r => {
                    me.window.set_cursor_from_name(None);
                    me.reload();
                    match r {
                        Ok(Ok(msg)) => {
                            me.status.set_text(&msg);
                            if let Some(f) = after.take() {
                                f(&me, &msg);
                            }
                        }
                        Ok(Err(e)) => {
                            me.status.set_text("");
                            if let Some(g) = me.gui() {
                                g.set_status(&e, true);
                            }
                            let d = gtk::AlertDialog::builder().message("Address book operation failed").detail(&e).build();
                            d.show(Some(&me.window));
                        }
                        Err(_) => me.status.set_text("The address book operation was interrupted."),
                    }
                    if let Some(g) = me.gui() {
                        g.reload_contacts();
                    }
                    me.busy.set(false);
                    let next = me.jobs.borrow_mut().pop_front();
                    if let Some(next) = next {
                        next(&me);
                    }
                    glib::ControlFlow::Break
                }
            }
        });
    }

    fn export_book(self: &Rc<Self>) {
        let Some(book) = self.book() else {
            self.status.set_text("Select an address book on the left to export its contacts.");
            return;
        };
        let weak = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Export Address Book").initial_name("contacts.vcf").modal(true).build()
            .save(Some(&self.window), gio::Cancellable::NONE, move |res| {
                let (Some(me), Ok(file)) = (weak.upgrade(), res) else { return };
                let Some(gui) = me.gui() else { return };
                match ab::export_vcards(&gui.store, &book) {
                    Err(e) => me.status.set_text(&format!("Export failed: {e}")),
                    Ok((data, count)) => {
                        file.replace_contents_async(data.into_bytes(), None, false, gio::FileCreateFlags::PRIVATE,
                            gio::Cancellable::NONE, move |result| {
                                if let Some(me) = weak.upgrade() {
                                    match result {
                                        Ok(_) => me.status.set_text(&format!("Exported {count} vCards from {}", book.name)),
                                        Err((_, e)) => me.status.set_text(&format!("Export failed: {e}")),
                                    }
                                }
                            });
                    }
                }
            });
    }

    fn choose_contact_file(self: &Rc<Self>) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("vCard contact files"));
        filter.add_mime_type("text/vcard");
        for suffix in ["vcf", "vcard", "icard"] { filter.add_suffix(suffix); }
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let weak = Rc::downgrade(self);
        gtk::FileDialog::builder().title("Open Contacts").filters(&filters).build()
            .open(Some(&self.window), gio::Cancellable::NONE, move |result| {
                if let (Some(me), Ok(file)) = (weak.upgrade(), result) { me.open_contact_file(&file); }
            });
    }

    pub(crate) fn open_contact_file(self: &Rc<Self>, file: &gio::File) {
        let weak = Rc::downgrade(self);
        let name = file.basename().unwrap_or_default().to_string_lossy().into_owned();
        file.load_contents_async(gio::Cancellable::NONE, move |result| {
            let Some(me) = weak.upgrade() else { return };
            let error = |reason: &str| {
                gtk::AlertDialog::builder().message(format!("Cannot open {name}")).detail(reason)
                    .build().show(Some(&me.window));
            };
            let bytes = match result { Ok((bytes, _)) => bytes, Err(e) => return error(e.message()) };
            let Ok(text) = std::str::from_utf8(&bytes) else { return error("The contact file is not valid UTF-8.") };
            let cards = thurn_dav::vcard::parse_all(text.trim_start_matches('\u{feff}'));
            if cards.is_empty() { return error("This file contains no vCard contacts.") }
            let descriptions = cards.iter().map(|card| {
                let mut lines = vec![card.name()];
                if !card.org().is_empty() { lines.push(card.org()); }
                lines.extend(card.emails().into_iter().chain(card.phones()).map(|(_, value)| value));
                lines.join("\n")
            }).collect::<Vec<_>>();
            let dialog = gtk::Window::builder().title("Import Contacts").transient_for(&me.window)
                .modal(true).default_width(440).destroy_with_parent(true).build();
            let area = gtk::Box::new(gtk::Orientation::Vertical, 8);
            dialog.set_child(Some(&area));
            area.set_margin_top(12);
            area.set_margin_bottom(12);
            area.set_margin_start(12);
            area.set_margin_end(12);
            area.append(&gtk::Label::builder().label(&name).xalign(0.0).wrap(true).build());
            let preview = gtk::Label::builder().label(descriptions.join("\n\n")).xalign(0.0).wrap(true)
                .selectable(true).max_width_chars(60).build();
            area.append(&gtk::ScrolledWindow::builder().child(&preview).max_content_height(260)
                .propagate_natural_height(true).build());
            let books = me.books.borrow().clone();
            let Some(g) = me.gui() else { return };
            let names: Vec<_> = books.iter().map(|b| format!("{} ({})", b.name, g.account_label(&b.account))).collect();
            let picker = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
            if books.is_empty() {
                area.append(&gtk::Label::new(Some("Create a local address book in the sidebar first.")));
            } else {
                area.append(&gtk::Label::builder().label("Import into address book").xalign(0.0).build());
                area.append(&picker);
            }
            let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            buttons.set_halign(gtk::Align::End);
            let close = gtk::Button::with_label("Close");
            let import = gtk::Button::with_label("Import");
            import.set_sensitive(!books.is_empty());
            buttons.append(&close);
            buttons.append(&import);
            area.append(&buttons);
            let window = dialog.downgrade();
            close.connect_clicked(move |_| { if let Some(window) = window.upgrade() { window.close(); } });
            let window = dialog.downgrade();
            let weak = Rc::downgrade(&me);
            import.connect_clicked(move |_| {
                if let Some(window) = window.upgrade() { window.close(); }
                let (Some(me), Some(book)) = (weak.upgrade(), books.get(picker.selected() as usize).cloned()) else { return };
                let Some(g) = me.gui() else { return };
                let (cfg, paths, cards) = (g.cfg().as_ref().clone(), g.paths.clone(), cards.clone());
                me.run("Importing contacts", move || thurn_core::send::block_on(async {
                    let acct = cfg.pim_account(&book.account).map_err(|e| e.to_string())?;
                    let total = cards.len();
                    if book.account == LOCAL_PIM {
                        local_pim::import_cards(&paths, &book, cards).map_err(|e| format!("{e:#}"))?;
                        return Ok(format!("Imported {total} into {}", book.name));
                    }
                    for (i, card) in cards.into_iter().enumerate() {
                        let name = card.name();
                        ab::import_card(&acct, &paths, &book, card).await
                            .map_err(|e| format!("Imported {i} of {total} into {}. {name}: {e:#}", book.name))?;
                    }
                    Ok(format!("Imported {total} into {}", book.name))
                }), |_, _| {});
            });
            dialog.present();
        });
    }

    fn save(self: &Rc<Self>) {
        let (book, entry, card) = match self.card_from_form() {
            Ok(x) => x,
            Err(e) => {
                gtk::AlertDialog::builder().message("Not saved").detail(&e).build().show(Some(&self.window));
                return;
            }
        };
        if entry.as_ref().is_some_and(|e| e.card == card) {
            self.status.set_text("No changes");
            return;
        }
        let Some(g) = self.gui() else { return };
        let Ok(acct) = g.cfg().pim_account(&book.account) else { return };
        let paths = g.paths.clone();
        let name = card.name();
        let book_id = book.id;
        self.run(
            "Saving",
            move || {
                thurn_core::send::block_on(ab::save(&acct, &paths, &book, entry.as_ref(), &card)).map(|url| format!("Saved {name}\n{url}")).map_err(|e| format!("{e:#}"))
            },
            move |me, msg| {
                // Select the persisted card so subsequent edits update it.
                let url = msg.lines().nth(1).unwrap_or("").to_string();
                me.status.set_text(msg.lines().next().unwrap_or(""));
                let found = me.entries.borrow().iter().find(|e| e.book == book_id && e.url == url).cloned();
                if let Some(e) = found {
                    me.show(Editing::Old(e));
                    me.fill_people();
                }
            },
        );
    }

    fn delete(self: &Rc<Self>) {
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
        let (cfg, paths) = (g.pim_config(), g.paths.clone());
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(me), Ok(1)) = (me.upgrade(), r) else { return };
            let Ok(acct) = cfg.pim_account(&book.account) else { return };
            let name = e.card.name();
            me.run(
                "Deleting",
                move || thurn_core::send::block_on(ab::delete(&acct, &paths, &e)).map(|_| format!("Deleted {name}")).map_err(|e| format!("{e:#}")),
                |me, _| me.show(Editing::Nothing),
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
            .detail("Address suggestions will omit these recipients until you email them again.")
            .buttons(["Cancel", "Remove"])
            .cancel_button(0)
            .default_button(1)
            .build();
        let me = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(me), Ok(1)) = (me.upgrade(), r) else { return };
            let Some(g) = me.gui() else { return };
            let emails: Vec<String> = list.iter().map(|c| c.email.clone()).collect();
            if let Err(e) = g.store.forget_addresses(&emails) {
                return g.set_status(&format!("{e:#}"), true);
            }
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
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 12);
        panel.set_margin_top(16);
        panel.set_margin_bottom(16);
        panel.set_margin_start(16);
        panel.set_margin_end(16);
        dialog.set_child(Some(&panel));
        let name = gtk::Entry::builder().placeholder_text("Address book name").activates_default(true).build();
        if let Some(b) = &book { name.set_text(&b.name); }
        panel.append(&name);
        panel.append(&gtk::Label::builder().label("Contacts stay on this computer.").xalign(0.0).css_classes(["dim"]).build());
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let ok = gtk::Button::with_label(if rename { "Rename" } else { "Create" });
        ok.add_css_class("suggested-action");
        ok.set_sensitive(rename);
        let button = ok.clone();
        name.connect_changed(move |e| button.set_sensitive(!e.text().trim().is_empty()));
        actions.append(&cancel);
        actions.append(&ok);
        panel.append(&actions);
        dialog.set_default_widget(Some(&ok));
        let win = dialog.downgrade();
        cancel.connect_clicked(move |_| { if let Some(w) = win.upgrade() { w.close(); } });
        let (weak, win) = (Rc::downgrade(self), dialog.downgrade());
        ok.connect_clicked(move |_| {
            let Some(me) = weak.upgrade() else { return };
            let Some(g) = me.gui() else { return };
            let title = name.text().trim().to_owned();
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
    }

    fn delete_local_book(self: &Rc<Self>) {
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
        if ab::accounts(&g.pim_config()).is_empty() {
            self.reload();
            self.status.set_text("Local address books are saved on this computer.");
            return;
        }
        g.contact_sync.request();
        self.status.set_text(if g.connectivity.network.online() { "Syncing…" } else { "Offline · Sync will resume on reconnect" });
    }

    /// Use the selected book for a new contact or group, falling back to the first book.
    fn supports_lists(&self, book: &Book) -> bool {
        self.gui().and_then(|g| g.cfg().pim_account(&book.account).ok()).is_some_and(|a| !ab::uses_graph(&a))
    }

    fn new_card(self: &Rc<Self>, group: bool, name: &str, email: &str, account: Option<&str>) {
        let book = self.book().or_else(|| {
            let books = self.books.borrow();
            books.iter().find(|b| Some(b.account.as_str()) == account).or(books.first()).cloned()
        });
        let Some(book) = book else {
            gtk::AlertDialog::builder()
                .message("No address book")
                .detail("Choose + Local Address Book in the sidebar, or enable an address book in Account Settings.")
                .build()
                .show(Some(&self.window));
            return;
        };
        if group && !self.supports_lists(&book) { return; }
        let uid = ab::new_uid();
        let mut card = if group { Card::new_group(&uid, name) } else { Card::new(&uid, name) };
        if !email.is_empty() {
            card.set_list("EMAIL", &[(vec![], email.to_string())]);
        }
        self.people.unselect_all();
        self.show(Editing::New(book, card));
        self.name.grab_focus();
    }

    /// Wait for sync before selecting the first contact for a screenshot.
    pub fn select_first_later(self: &Rc<Self>) {
        if let Ok(t) = std::env::var("THURN_SHOT_CONTACT") {
            self.search.set_text(&t);
        }
        let w = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
            if let Some(me) = w.upgrade()
                && let Some(r) = me.people.row_at_index(0)
            {
                me.people.select_row(Some(&r));
            }
        });
    }

    fn write_to(&self) {
        let Some(g) = self.gui() else { return };
        let items = self.selected_items();
        if items.len() > 1 {
            let mut addrs = vec![];
            for i in items {
                match i {
                    Item::Collected(i) => addrs.extend(self.collected.borrow().get(i).map(Contact::addr)),
                    Item::Card(i) => {
                        let entries = self.entries.borrow();
                        if let Some(e) = entries.get(i).filter(|e| !e.card.is_group())
                            && let Some(x) = e.card.emails().first()
                        {
                            addrs.push(Addr { name: Some(e.card.name()), email: x.1.clone() });
                        }
                    }
                }
            }
            return g.compose_to(addrs);
        }
        let addrs: Vec<Addr> = match &*self.editing.borrow() {
            Editing::Collected(c) => vec![c.addr()],
            Editing::Old(e) if e.card.is_group() => {
                let entries = self.entries.borrow();
                e.card
                    .members()
                    .iter()
                    .filter_map(|u| entries.iter().find(|x| x.card.uid() == *u))
                    .filter_map(|m| Some(Addr { name: Some(m.card.name()), email: m.card.emails().first()?.1.clone() }))
                    .collect()
            }
            Editing::Old(e) => e.card.emails().first().map(|x| vec![Addr { name: Some(e.card.name()), email: x.1.clone() }]).unwrap_or_default(),
            _ => vec![],
        };
        if addrs.is_empty() {
            return;
        }
        g.compose_to(addrs);
    }
}

impl Gui {
    pub(crate) fn address_book(self: &Rc<Self>) -> Rc<AddressBook> {
        if let Some(w) = self.abook.borrow().as_ref() {
            w.window.present();
            return w.clone();
        }
        let window = gtk::Window::builder().title("Address Book — thurn").default_width(1100).default_height(720).transient_for(&self.window).build();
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
        for b in [&new_contact, &new_list, &import, &export, &write, &delete] {
            bar.append(b);
        }
        bar.append(&search);
        bar.append(&sync);
        let books_list = gtk::ListBox::new();
        books_list.add_css_class("navigation-sidebar");
        let people = gtk::ListBox::new();
        people.set_selection_mode(gtk::SelectionMode::Multiple);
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
        group_box.append(&gtk::Label::builder().label("Enter one contact name or address per line. Missing contacts appear by ID.").xalign(0.0).wrap(true).css_classes(["dim"]).build());
        group_box.append(&members_s);
        members_s.set_vexpand(true);
        let save = gtk::Button::with_label("Save");
        save.add_css_class("suggested-action");
        let revert = gtk::Button::with_label("Revert");
        let add = gtk::Button::with_label("Add to Address Book");
        add.set_visible(false);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.set_halign(gtk::Align::End);
        buttons.append(&add);
        buttons.append(&revert);
        buttons.append(&save);
        let title = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).build();
        let form = gtk::Box::new(gtk::Orientation::Vertical, 8);
        form.append(&grid);
        form.append(&person_box);
        form.append(&group_box);
        form.append(&buttons);
        form.set_sensitive(false);
        let right = gtk::Box::new(gtk::Orientation::Vertical, 8);
        right.set_margin_start(12);
        right.set_margin_end(12);
        right.set_margin_top(8);
        right.append(&title);
        right.append(&gtk::ScrolledWindow::builder().child(&form).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build());
        let mid = gtk::Paned::new(gtk::Orientation::Horizontal);
        mid.set_start_child(Some(&gtk::ScrolledWindow::builder().child(&people).width_request(260).build()));
        mid.set_end_child(Some(&right));
        mid.set_position(300);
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
        outer.set_position(190);
        outer.set_vexpand(true);
        let status = gtk::Label::builder().xalign(0.0).css_classes(["dim"]).ellipsize(gtk::pango::EllipsizeMode::End).build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.set_margin_start(8);
        root.set_margin_end(8);
        root.set_margin_top(8);
        root.set_margin_bottom(6);
        root.append(&bar);
        root.append(&outer);
        root.append(&status);
        window.set_child(Some(&root));

        let me = Rc::new(AddressBook {
            window: window.clone(),
            gui: Rc::downgrade(self),
            new_list: new_list.clone(),
            books_list: books_list.clone(),
            people: people.clone(),
            search: search.clone(),
            books: Default::default(),
            picks: Default::default(),
            entries: Default::default(),
            collected: Default::default(),
            shown: Default::default(),
            editing: RefCell::new(Editing::Nothing),
            pristine_card: RefCell::default(),
            rebuilding_lists: Cell::new(false),
            busy: Cell::new(false),
            jobs: RefCell::default(),
            title,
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
        let w = Rc::downgrade(&me);
        let actions = book_actions.clone();
        actions.set_visible(false);
        books_list.connect_row_selected(move |_, _| {
            actions.set_visible(w.upgrade().and_then(|me| me.book()).is_some_and(|b| b.account == LOCAL_PIM));
            if let Some(me) = w.upgrade() && !me.rebuilding_lists.get() {
                me.fill_people();
            }
        });
        let w = Rc::downgrade(&me);
        people.connect_selected_rows_changed(move |_| {
            if let Some(me) = w.upgrade() && !me.rebuilding_lists.get() {
                me.selection_changed();
            }
        });
        // Write has its own button. Clicking the selected row or the space below it clears the
        // selection.
        people.set_activate_on_single_click(false);
        let unselect = gtk::GestureClick::new();
        unselect.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(&me);
        unselect.connect_pressed(move |gesture, n, _, y| {
            let Some(me) = w.upgrade() else { return };
            let mods = gesture.current_event_state();
            if n != 1 || mods.intersects(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::SHIFT_MASK) {
                return;
            }
            let rows = me.people.selected_rows();
            match me.people.row_at_y(y as i32) {
                None => me.people.unselect_all(),
                Some(r) if rows.len() == 1 && r.is_selected() => {
                    me.people.unselect_all();
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
                _ => {}
            }
        });
        people.add_controller(unselect);
        let w = Rc::downgrade(&me);
        search.connect_search_changed(move |_| {
            if let Some(me) = w.upgrade() {
                me.fill_people();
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
        on(&new_contact, |me| me.new_card(false, "", "", None));
        on(&new_list, |me| me.new_card(true, "New List", "", None));
        on(&write, |me| me.write_to());
        on(&delete, |me| me.delete());
        on(&sync, |me| me.sync());
        on(&save, |me| me.save());
        on(&add, |me| {
            if let Editing::Collected(c) = me.editing.borrow().clone() {
                me.new_card(false, c.name.as_deref().unwrap_or(""), &c.email, None);
            }
        });
        on(&revert, |me| {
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
            let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            match key {
                gtk::gdk::Key::s if ctrl => me.save(),
                gtk::gdk::Key::n if ctrl => me.new_card(false, "", "", None),
                gtk::gdk::Key::f if ctrl => {
                    me.search.grab_focus();
                }
                gtk::gdk::Key::Escape => me.window.close(),
                gtk::gdk::Key::Delete | gtk::gdk::Key::KP_Delete
                    if GtkWindowExt::focus(&me.window).is_some_and(|f| f == *me.people.upcast_ref::<gtk::Widget>() || f.is_ancestor(&me.people)) =>
                {
                    me.delete()
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        window.add_controller(keys);
        let g = Rc::downgrade(self);
        window.connect_close_request(move |_| {
            if let Some(g) = g.upgrade() {
                *g.abook.borrow_mut() = None;
            }
            glib::Propagation::Proceed
        });
        *self.abook.borrow_mut() = Some(me.clone());
        if self.contacts.get().is_none() {
            self.reload_contacts();
        }
        me.reload();
        me.show(Editing::Nothing);
        window.present();
        if !ab::accounts(&self.pim_config()).is_empty() {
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
        let w = self.address_book();
        let found = w.entries.borrow().iter().find(|e| e.card.emails().iter().any(|x| x.1.eq_ignore_ascii_case(&email))).cloned();
        match found {
            Some(e) => {
                w.search.set_text(&email);
                w.show(Editing::Old(e));
                w.fill_people();
                w.status.set_text(&format!("{email} is already in the address book"));
            }
            None => {
                let n = if name.is_empty() { email.split('@').next().unwrap_or("").to_string() } else { name };
                w.new_card(false, &n, &email, account.as_deref());
                w.save.grab_focus();
            }
        }
    }

    pub(crate) fn compose_to(self: &Rc<Self>, to: Vec<Addr>) {
        let Some(account) = self.mail_account(self.list.selected()) else { return };
        let Ok(mut d) = thurn_core::compose::Draft::new(&self.cfg(), &account) else { return };
        d.to = to;
        crate::compose::Compose::open(self, d, None, None);
    }

    /// Rebuilds the completion list (and the checks' history) from the index.
    pub(crate) fn reload_contacts(self: &Rc<Self>) {
        let generation = self.contacts_generation.get() + 1;
        self.contacts_generation.set(generation);
        let (paths, cfg) = (self.paths.clone(), self.pim_config());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = thurn_core::store::Store::open(&paths).and_then(|s| thurn_core::contacts::load(&s, &cfg));
            let _ = tx.send(result);
        });
        let g = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_millis(200), move || {
            let Some(g) = g.upgrade() else { return glib::ControlFlow::Break };
            if g.contacts_generation.get() != generation { return glib::ControlFlow::Break; }
            match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Ok(Ok(list)) => {
                    g.contacts.set(list);
                    *g.history.borrow_mut() = None;
                    if let Some(w) = g.abook.borrow().as_ref() { w.reload(); }
                }
                Ok(Err(e)) => log::warn!("address completion: {e:#}"),
                Err(_) => {}
            }
            glib::ControlFlow::Break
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
        if self.abook.borrow().as_ref().is_some_and(|w| w.busy.get()) || !self.contact_sync.start() { return; }
        let accounts = ab::accounts(&self.pim_config());
        if accounts.is_empty() { self.contact_sync.finish(false); return; }
        let network = self.connectivity.network.clone();
        let paths = self.paths.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut lines = Vec::new();
            let mut retry = false;
            for a in accounts {
                if !network.online() { retry = true; break; }
                match thurn_core::send::block_on(network.read(ab::sync(&a, &paths))) {
                    Ok(n) if n > 0 => lines.push((format!("{}: address book: {n} changes", a.label()), false)),
                    Ok(_) => {}
                    Err(e) if thurn_core::sync::network::interrupted(&e) => retry = true,
                    Err(e) => lines.push((format!("{}: address book: {e:#}", a.label()), true)),
                }
            }
            let _ = tx.send((lines, retry));
        });
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_millis(250), move || {
            let Some(g) = weak.upgrade() else { return glib::ControlFlow::Break };
            match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Ok((lines, retry)) => {
                    g.contact_sync.finish(retry);
                    for (line, error) in &lines { g.record_activity(line, *error); }
                    if let Some(book) = g.abook.borrow().as_ref() {
                        book.reload();
                        book.status.set_text(crate::connectivity::refresh_status(&lines, retry, g.connectivity.network.online()));
                    }
                    if !lines.is_empty() { g.reload_contacts(); }
                }
                Err(_) => g.contact_sync.finish(false),
            }
            glib::ControlFlow::Break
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
        let kept = group_member_ids("missing-b", &original, &book, &[]).unwrap();
        assert_eq!(kept, ["missing-b"]);
        assert!(group_member_ids("unknown", &original, &book, &[]).is_err());
    }
}
