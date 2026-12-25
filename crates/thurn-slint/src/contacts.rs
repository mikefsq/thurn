//! Address book and contact form.
use crate::{Gui, screen, ui::contacts::{AddressBookWindow, Contacts, Form}};
use slint::ComponentHandle;
use std::{cell::RefCell, path::Path, rc::Rc};

mod book;
mod edit;
mod form;
#[cfg(test)]
mod tests;
mod transfer;

use book::{AddressBook, Editing, Key, Pick};

screen!(crate::ui::contacts => AddressBookWindow, BookDialog, ImportWindow);

#[derive(Default)]
pub struct State { open: RefCell<Option<Rc<AddressBook>>> }

pub fn install(gui: &Rc<Gui>) {
    gui.commands.add("address-book", |g, _| show(g));
    gui.commands.add("add-sender", |g, _| {
        let Some(row) = g.selected_row() else { return };
        let email = g.store.sender_addr(row.id).ok().flatten().unwrap_or_default();
        if email.is_empty() { return; }
        let name = if row.sender.contains('@') { "" } else { &row.sender };
        add(g, name, &email);
    });
}

pub fn show(gui: &Gui) {
    if let Some(book) = open(gui) && !book.dirty() && !book.jobs.busy() { book.reload(); }
    window(gui);
}

pub fn open_file(gui: &Gui, path: &Path) {
    if let Some(book) = window(gui) { book.open_contact_file(path); }
}

/// Card with this address, else a new one with these values. Both "" start an empty card.
pub fn add(gui: &Gui, name: &str, email: &str) {
    let Some(book) = window(gui) else { return };
    let account = gui.selected_row().and_then(|r| gui.account_of(r.folder_id));
    if email.is_empty() { book.new_card(false, name, "", None); } else { book.open_sender(name, email, account); }
}

pub fn find(gui: &Gui, query: &str) {
    if let Some(book) = window(gui) { book.find(query, None); }
}

/// `card` is a stored contact, None a message sender in `account`.
pub fn open_card(gui: &Gui, card: Option<i64>, name: &str, email: &str, account: Option<String>) {
    let Some(book) = window(gui) else { return };
    if card.is_some() { book.find(if email.is_empty() { name } else { email }, card); } else { book.open_sender(name, email, account); }
}

fn open(gui: &Gui) -> Option<Rc<AddressBook>> { gui.address_book.open.borrow().clone() }

/// True when the user must first answer about an unsaved contact. The window closes after that.
pub fn prevents_quit(gui: &Gui, again: impl FnOnce(&Rc<Gui>) + 'static) -> bool {
    let Some(book) = open(gui).filter(|b| b.dirty()) else { return false };
    book.frame.present();
    let g = gui.rc();
    thurn_app::runtime::spawn(async move {
        if book.leave().await {
            book.frame.close();
            again(&g);
        }
    });
    true
}

/// True while an edit is being saved. Sync waits.
pub fn busy(gui: &Gui) -> bool { open(gui).is_some_and(|b| b.jobs.busy()) }

pub fn synced(gui: &Gui, status: &str) {
    if let Some(book) = open(gui) {
        book.reload();
        book.status(status);
    }
}

pub fn loaded(gui: &Gui, address_books: bool) {
    if let Some(book) = open(gui) {
        if address_books { book.reload(); } else { book.reload_collected(); }
    }
}

fn window(gui: &Gui) -> Option<Rc<AddressBook>> {
    if let Some(book) = open(gui) {
        book.frame.present();
        return Some(book);
    }
    let screen = AddressBookWindow::new().inspect_err(|e| log::error!("cannot open the address book: {e}")).ok()?;
    let frame = gui.adopt(&screen, None, false);
    frame.workspace();
    let book = AddressBook::new(gui, screen, frame.clone());
    gui.address_book.open.replace(Some(book.clone()));
    connect(gui, &book);
    if !gui.app.contacts.ready() { gui.reload_contacts(); }
    book.reload();
    book.show(Editing::Nothing);
    frame.present();
    if !thurn_pim::addressbook::accounts(&gui.cfg()).is_empty() { book.sync(); }
    Some(book)
}

fn connect(gui: &Gui, book: &Rc<AddressBook>) {
    let c = book.screen.global::<Contacts>();
    let f = book.screen.global::<Form>();
    macro_rules! on {
        ($global:ident . $name:ident, $me:ident $(, $arg:ident)* => $do:expr) => {{
            let weak = Rc::downgrade(book);
            $global.$name(move |$($arg),*| if let Some($me) = weak.upgrade() { $do; });
        }};
    }
    on!(c.on_pick_book, me, i => me.change_book(i as usize));
    on!(c.on_search, me => {
        me.saved.set(None);
        me.refresh(&me.selected_keys());
        me.reload_collected();
    });
    on!(c.on_pick, me, row, toggle, extend => me.click(row as usize, toggle, extend));
    on!(c.on_step, me, row, select, extend => me.step(row as usize, select, extend));
    on!(c.on_select_all, me, on => me.select_all(on));
    on!(c.on_unselect, me => me.select_all(false));
    on!(c.on_pick_destination, me, i => me.set_destination(i as usize));
    on!(c.on_members_changed, me => me.members_changed());
    on!(c.on_insert_member, me => me.insert_member());
    on!(c.on_new_contact, me => me.new_card(false, "", "", None));
    on!(c.on_new_list, me => me.new_card(true, "New List", "", None));
    on!(c.on_import_file, me => me.choose_contact_file());
    on!(c.on_export_book, me => me.export_book());
    on!(c.on_delete, me => me.delete());
    on!(c.on_write, me => me.write());
    on!(c.on_sync, me => me.sync());
    on!(c.on_save, me => me.start_save());
    on!(c.on_revert, me => me.revert());
    on!(c.on_save_collected, me => {
        let editing = me.editing.borrow().clone();
        if let Editing::Collected(c) = editing { me.new_card(false, c.name.as_deref().unwrap_or(""), &c.email, None); }
    });
    on!(c.on_new_book, me => me.book_dialog(None));
    on!(c.on_rename_book, me => if let Some(b) = me.book() { me.book_dialog(Some(b)) });
    on!(c.on_delete_book, me => me.delete_book());
    on!(f.on_add, me, name => {
        me.form.add(&me.fields(), &name);
        if name == "photo" { choose_photo(&me); }
    });
    on!(f.on_remove, me, section, row => me.form.remove(&me.fields(), section as usize, row as usize));
    on!(f.on_choose_photo, me => choose_photo(&me));
    on!(f.on_remove_photo, me => me.form.set_photo(&me.fields(), None));
    let weak = Rc::downgrade(book);
    let members = Box::new(move |q: &str| weak.upgrade().map(|me| me.member_matches(q)).unwrap_or_default());
    crate::addresses!(crate::ui::contacts, gui, &book.screen, members);

    let weak = Rc::downgrade(book);
    book.frame.may_close.replace(Some(Rc::new(move || {
        let Some(me) = weak.upgrade() else { return true };
        if me.saving.get() || me.asking.get() { return false; }
        if !me.dirty() { return true; }
        thurn_app::runtime::spawn(async move { if me.leave().await { me.frame.close(); } });
        false
    })));
    let gui = gui.weak();
    book.frame.on_closed(move || if let Some(g) = gui.upgrade() { g.address_book.open.take(); });
}

fn choose_photo(book: &Rc<AddressBook>) {
    let me = book.clone();
    thurn_app::runtime::spawn(async move {
        let Some(g) = me.gui.upgrade() else { return };
        let Some(path) = g.pick_file(Some(&me.frame), "Choose a Photo", &[("Images", &["jpg", "jpeg", "png", "gif", "webp"])]).await else { return };
        match thurn_app::jobs::work("contact-photo", move || form::read_photo(&path)).await.and_then(|r| r) {
            Ok(bytes) => me.form.set_photo(&me.fields(), Some((bytes, "image/jpeg".into()))),
            Err(e) => me.alert("That picture can't be used", &e),
        }
    });
}
