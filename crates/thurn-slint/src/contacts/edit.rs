//! Changes to cards and local address books, each asked and run one at a time.
use super::{AddressBook, Editing, Key, Pick};
use crate::ui::contacts::BookDialog;
use slint::ComponentHandle;
use std::rc::Rc;
use thurn_app::{config::LOCAL_PIM, jobs, people::Item, runtime::spawn};
use thurn_ical::vcard::{Card, Prop, escape};
use thurn_mail::send::block_on;
use thurn_pim::addressbook::{self as ab, Book, Entry};
use thurn_store::{contacts::Contact, store::local_pim};

impl AddressBook {
    /// Ask about unsaved edits. False: stay on the card.
    pub async fn leave(self: &Rc<Self>) -> bool {
        if self.saving.get() || self.asking.get() { return false; }
        if !self.dirty() { return true; }
        let Some(g) = self.gui.upgrade() else { return false };
        self.asking.set(true);
        let name = match &*self.editing.borrow() {
            Editing::Old(Entry { card, .. }) | Editing::New(_, card) if card.is_group() => self.global().get_list().name.into(),
            _ => self.form.display_name(&self.fields()),
        };
        let answer = g.choose(Some(&self.frame), &format!("Save changes to {name}?"), "", &["Cancel", "Discard", "Save"], Some(2)).await;
        self.asking.set(false);
        match answer {
            2 => self.save().await,
            1 => { self.show(Editing::Nothing); true }
            _ => false,
        }
    }

    /// Start from the loaded card, so properties without a field survive.
    pub fn card_from_form(&self) -> Result<(Book, Option<Entry>, Card), String> {
        let book = |id| self.books.borrow().iter().find(|b| Some(b.id) == id).cloned();
        let (book, entry, mut card) = match &*self.editing.borrow() {
            Editing::Nothing | Editing::Collected(_) => return Err("nothing to save".into()),
            Editing::Old(e) => (book(Some(e.book)).ok_or("its address book is gone")?, Some(e.clone()), e.card.clone()),
            Editing::New(_, card) => (book(self.destination.get()).ok_or("Choose a destination address book.")?, None, card.clone()),
        };
        if card.is_group() {
            let name = self.global().get_list().name.trim().to_owned();
            if name.is_empty() { return Err("give it a name".into()); }
            if card.name() != name || card.get("FN").is_none() {
                card.set_text("FN", &name);
                card.props.retain(|p| p.name != "N");
                card.props.push(Prop::new("N", &format!("{};;;;", escape(&name))));
            }
            card.set_members(&self.review_members().validated()?);
        } else {
            self.form.store(&self.fields(), &mut card)?;
        }
        Ok((book, entry, card))
    }

    /// Run server work, reload, then `after` with the answer. Waits for its turn.
    pub async fn job(self: &Rc<Self>, what: &str, work: impl FnOnce() -> Result<String, String> + Send + 'static, after: impl FnOnce(&Rc<Self>, &str)) -> bool {
        if self.jobs.begin_or_queue() {
            let (tx, rx) = async_channel::bounded(1);
            self.jobs.enqueue(Box::new(move |me| { me.jobs.begin_or_queue(); let _ = tx.try_send(()); }));
            let _ = rx.recv().await;
        }
        self.status(&format!("{what}…"));
        self.global().set_busy(true);
        let result = jobs::work("contacts", work).await.and_then(|r| r);
        if let Some(g) = self.gui.upgrade() {
            g.engine.pim_sync_finished();
            if let Err(e) = &result { g.status(e, true); }
            g.reload_contacts();
        }
        if self.current() && result.is_ok() {
            self.reload();
            self.ready().await;
        }
        self.global().set_busy(false);
        if self.current() {
            match &result {
                Ok(text) => {
                    self.status(text);
                    after(self, text);
                }
                Err(e) => {
                    self.status("");
                    self.alert("Address book operation failed", e);
                }
            }
        }
        self.jobs.complete(self);
        result.is_ok()
    }

    pub fn start_save(self: &Rc<Self>) {
        let me = self.clone();
        spawn(async move { me.save().await; });
    }

    /// True when the card is stored and shown again.
    pub async fn save(self: &Rc<Self>) -> bool {
        if self.asking.get() || self.saving.get() || !matches!(*self.editing.borrow(), Editing::Old(_) | Editing::New(..)) { return false; }
        let (book, entry, card) = match self.card_from_form() {
            Ok(x) => x,
            Err(e) => { self.alert("Not saved", &e); return false; }
        };
        if entry.as_ref().is_some_and(|e| e.card == card) {
            self.status("No changes");
            self.mark_clean();
            return true;
        }
        let Some(g) = self.gui.upgrade() else { return false };
        let Ok(account) = g.cfg().pim_account(&book.account) else { return false };
        let (paths, id) = (g.paths.clone(), book.id);
        self.saving.set(true);
        self.global().set_saving(true);
        let mut found = false;
        self.job("Saving", move || {
            block_on(ab::save(&account, &paths, &book, entry.as_ref(), &card)).map_err(|e| format!("{e:#}"))
        }, |me, url| {
            me.status("Saved");
            let entry = me.entries.borrow().iter().find(|e| e.book == id && e.url == url).cloned();
            let Some(entry) = entry else { return me.status("Saved, but the contact could not be reloaded.") };
            if matches!(me.pick(), Pick::Collected) || me.book().is_some_and(|b| b.id != id) { me.select_book(&Pick::All); }
            me.saved.set(Some(entry.id));
            let key: Key = (entry.id, String::new());
            me.show(Editing::Old(entry));
            me.refresh(&[key]);
            found = true;
        }).await;
        self.saving.set(false);
        self.global().set_saving(false);
        found
    }

    pub fn revert(&self) {
        let editing = self.editing.borrow().clone();
        self.show(match editing {
            Editing::Old(old) => self.entries.borrow().iter().find(|e| e.id == old.id).cloned().map_or(Editing::Nothing, Editing::Old),
            other => other,
        });
    }

    pub fn new_card(self: &Rc<Self>, group: bool, name: &str, email: &str, account: Option<String>) {
        let (me, name, email) = (self.clone(), name.to_owned(), email.to_owned());
        spawn(async move {
            me.ready().await;
            if !me.current() { return; }
            let eligible = |b: &Book| !group || me.supports_lists(b);
            let book = me.book().filter(eligible).or_else(|| {
                let books = me.books.borrow();
                books.iter().filter(|b| eligible(b)).find(|b| Some(&b.account) == account.as_ref())
                    .or_else(|| books.iter().find(|b| eligible(b))).cloned()
            });
            let Some(book) = book else {
                return me.alert("No address book", "Choose + Local Address Book in the sidebar, or enable an address book in Account Settings.");
            };
            let uid = ab::new_uid();
            let mut card = if group { Card::new_group(&uid, &name) } else { Card::new(&uid, &name) };
            if !email.is_empty() { card.set_list("EMAIL", &[(vec![], email)]); }
            if !me.leave().await { return; }
            me.select_people(&[]);
            me.show(Editing::New(book, card));
            me.focus(if group { "list" } else { "first" });
        });
    }

    /// Search for `query` and open the card, or the only match.
    pub fn find(self: &Rc<Self>, query: &str, card: Option<i64>) {
        let (me, query) = (self.clone(), query.to_owned());
        spawn(async move {
            me.ready().await;
            if !me.current() || !me.leave().await { return; }
            me.select_book(&Pick::All);
            me.global().set_query(query.as_str().into());
            me.refresh(&[]);
            me.reload_collected();
            if let Some(id) = card {
                me.select_people(&[(id, String::new())]);
                me.selection_changed();
            } else if !query.is_empty() {
                me.select_only();
            }
        });
    }

    /// Open the sender's card, or a new one with these values.
    pub fn open_sender(self: &Rc<Self>, name: &str, email: &str, account: Option<String>) {
        let (me, name, email) = (self.clone(), name.to_owned(), email.to_owned());
        spawn(async move {
            me.ready().await;
            if !me.current() { return; }
            let known = me.entries.borrow().iter().find(|e| e.card.emails().iter().any(|x| x.1.eq_ignore_ascii_case(&email))).map(|e| e.id);
            let Some(id) = known else {
                let name = if name.is_empty() { email.split('@').next().unwrap_or("").into() } else { name };
                return me.new_card(false, &name, &email, account);
            };
            if !me.leave().await { return; }
            let Some(entry) = me.entries.borrow().iter().find(|e| e.id == id).cloned() else { return };
            me.select_book(&Pick::All);
            me.global().set_query(email.as_str().into());
            me.show(Editing::Old(entry));
            me.refresh(&[]);
            me.status(&format!("{email} is already in the address book"));
        });
    }

    pub fn delete(self: &Rc<Self>) {
        if self.dirty() { return self.status("Save or revert the contact before deleting it."); }
        let items = self.selected_items();
        let collected: Vec<Contact> = items.iter().filter_map(|i| match i {
            Item::Collected(i) => self.collected.borrow().get(*i).cloned(),
            Item::Card(_) => None,
        }).collect();
        if !collected.is_empty() {
            if collected.len() != items.len() {
                return self.alert("Select either contacts or collected addresses",
                    "Collected addresses are removed from the list; contacts are deleted from their address book.");
            }
            return self.forget(collected);
        }
        let entry = match items.as_slice() {
            [Item::Card(i)] => self.entries.borrow()[*i].clone(),
            [] => return,
            _ => return self.alert("Delete contacts one at a time", ""),
        };
        let Some(g) = self.gui.upgrade() else { return };
        let Some(book) = self.books.borrow().iter().find(|b| b.id == entry.book).cloned() else { return };
        let detail = if book.account == LOCAL_PIM { format!("This permanently deletes the contact from {} on this computer.", book.name) }
            else { format!("It is deleted from {} on the server, and so from every device using it.", book.name) };
        let (me, name) = (self.clone(), entry.card.name());
        spawn(async move {
            if g.choose(Some(&me.frame), &format!("Delete {name}?"), &detail, &["Cancel", "Delete"], None).await != 1 { return; }
            let Ok(account) = g.cfg().pim_account(&book.account) else { return };
            let paths = g.paths.clone();
            me.job("Deleting", move || {
                block_on(ab::delete(&account, &paths, &entry)).map(|()| format!("Deleted {name}")).map_err(|e| format!("{e:#}"))
            }, |_, _| {}).await;
        });
    }

    /// Suggestions skip these addresses until the user writes to them again.
    fn forget(self: &Rc<Self>, list: Vec<Contact>) {
        let Some(g) = self.gui.upgrade() else { return };
        let what = match list.as_slice() { [one] => one.email.clone(), many => format!("these {} addresses", many.len()) };
        let me = self.clone();
        g.confirm_in(Some(&self.frame), &format!("Remove {what} from Collected Addresses?"),
            "This hides the address from suggestions until you write again. Your messages and saved contacts stay intact.", "Remove", move || {
            let Some(g) = me.gui.upgrade() else { return };
            let emails: Vec<String> = list.into_iter().map(|c| c.email).collect();
            if let Err(e) = g.store.forget_addresses(&emails) { return g.status(&format!("{e:#}"), true); }
            me.drop_collected(&emails);
            me.status(&format!("Removed {}", if let [one] = emails.as_slice() { one.clone() } else { format!("{} addresses", emails.len()) }));
            g.reload_contacts();
        });
    }

    pub fn book_dialog(self: &Rc<Self>, book: Option<Book>) {
        let (Some(g), Ok(dialog)) = (self.gui.upgrade(), BookDialog::new()) else { return };
        dialog.set_rename(book.is_some());
        dialog.set_name(book.as_ref().map(|b| b.name.as_str()).unwrap_or_default().into());
        dialog.on_usable(|name| !name.trim().is_empty());
        let frame = Rc::downgrade(&g.open_modal(&dialog, Some(&self.frame)));
        dialog.invoke_select_all();
        let (me, screen) = (Rc::downgrade(self), dialog.as_weak());
        dialog.on_accepted(move || {
            let (Some(me), Some(screen), Some(frame)) = (me.upgrade(), screen.upgrade(), frame.upgrade()) else { return };
            let name = screen.get_name().trim().to_owned();
            frame.close();
            me.save_book(book.clone(), name);
        });
    }

    fn save_book(self: &Rc<Self>, book: Option<Book>, name: String) {
        let Some(g) = self.gui.upgrade() else { return };
        let (me, paths, saved) = (self.clone(), g.paths.clone(), name.clone());
        spawn(async move {
            me.job("Saving address book", move || {
                match book {
                    Some(b) => local_pim::rename_book(&paths, &b, &name),
                    None => local_pim::create_book(&paths, &name).map(drop),
                }.map_err(|e| format!("{e:#}"))?;
                Ok(format!("Saved {name} on this computer"))
            }, move |me, _| {
                let at = me.books.borrow().iter().position(|b| b.account == LOCAL_PIM && b.name == saved);
                // "All Address Books" comes first.
                if let Some(i) = at { me.change_book(i + 1); }
            }).await;
        });
    }

    pub fn delete_book(self: &Rc<Self>) {
        if self.dirty() { return self.status("Save or revert the contact before deleting the address book."); }
        let (Some(g), Some(book)) = (self.gui.upgrade(), self.book().filter(|b| b.account == LOCAL_PIM)) else { return };
        let me = self.clone();
        g.clone().confirm_in(Some(&self.frame), &format!("Delete the local address book {}?", book.name),
            "This permanently deletes all its contacts and lists from this computer. Export the address book first to keep a copy.", "Delete", move || {
            let paths = g.paths.clone();
            spawn(async move {
                me.job("Deleting address book", move || {
                    local_pim::delete_book(&paths, &book).map_err(|e| format!("{e:#}"))?;
                    Ok(format!("Deleted {}", book.name))
                }, |_, _| {}).await;
            });
        });
    }

    pub fn sync(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        if ab::accounts(&g.cfg()).is_empty() {
            self.reload();
            return self.status("Local address books are saved on this computer.");
        }
        g.contact_sync.request();
        self.status(if g.network.online() { "Syncing…" } else { "Offline · Sync will resume on reconnect" });
    }
}
