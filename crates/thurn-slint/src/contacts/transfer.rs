//! Export one book, or review a contact file and import it.
use super::AddressBook;
use crate::{addresses::strings, ui::contacts::ImportWindow};
use slint::ComponentHandle;
use std::{cell::{Cell, RefCell}, path::{Path, PathBuf}, rc::{Rc, Weak}, sync::Arc};
use thurn_app::{jobs, runtime::spawn};
use thurn_ical::vcard::Card;
use thurn_pim::addressbook::{self as ab, Book, CardImport, ImportOptions};

struct Import {
    owner: Weak<AddressBook>,
    screen: slint::Weak<ImportWindow>,
    books: Vec<Book>,
    cards: Arc<Vec<Card>>,
    plan: RefCell<Option<CardImport>>,
    ticket: Cell<u64>,
}

impl AddressBook {
    pub(super) fn export_book(self: &Rc<Self>) {
        let Some(book) = self.book() else { return self.status("Select an address book on the left to export its contacts.") };
        let Some(g) = self.gui.upgrade() else { return };
        let (me, paths, title) = (self.clone(), g.paths.clone(), self.book_label(&book));
        spawn(async move {
            let result = jobs::work("contact-export", move || {
                ab::export_vcards(&thurn_store::store::Store::open_reader(&paths)?, &book)
            }).await;
            let (data, count) = match result {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => return me.status(&format!("Export failed. {e:#}")),
                Err(_) => return me.status("Export interrupted."),
            };
            if !me.current() { return; }
            let detail = format!("{title}\nIncludes every card cached on this computer, even when search is active. Sync first for the latest changes.");
            if g.choose(Some(&me.frame), &format!("Export {count} vCards?"), &detail, &["Cancel", "Choose File…"], Some(1)).await != 1 { return; }
            let Some(path) = g.save_file(Some(&me.frame), "Export Address Book", "contacts.vcf", &[]).await else { return };
            let result = jobs::work("contact-export", move || {
                thurn_base::platform::filesystem::replace_private(&path, data.as_bytes()).map_err(|e| e.to_string())
            }).await.and_then(|r| r);
            me.status(&match result {
                Ok(()) => format!("Exported {count} vCards from {title}"),
                Err(e) => format!("Export failed. {e}"),
            });
        });
    }

    pub(super) fn choose_contact_file(self: &Rc<Self>) {
        let me = self.clone();
        spawn(async move {
            let Some(g) = me.gui.upgrade() else { return };
            let file = g.pick_file(Some(&me.frame), "Open Contacts", &[("vCard contact files", &["vcf", "vcard", "icard"])]).await;
            if let Some(path) = file { me.open_contact_file(&path); }
        });
    }

    pub fn open_contact_file(self: &Rc<Self>, path: &Path) {
        let (me, path): (_, PathBuf) = (self.clone(), path.into());
        spawn(async move {
            if !me.leave().await { return; }
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let cards = jobs::work("contact-file", move || {
                let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
                let text = std::str::from_utf8(&bytes).map_err(|_| "The contact file is not valid UTF-8.")?;
                let cards = thurn_ical::vcard::parse_all(text.trim_start_matches('\u{feff}'));
                if cards.is_empty() { Err("This file contains no vCard contacts.".to_owned()) } else { Ok(cards) }
            }).await.unwrap_or_else(|_| Err("Reading the contact file was interrupted.".into()));
            // Several files can arrive before the books are loaded.
            me.ready().await;
            if !me.current() { return; }
            match cards {
                Ok(cards) => me.review_import(&name, cards),
                Err(e) => me.alert(&format!("Cannot open {name}"), &e),
            }
        });
    }

    fn review_import(self: &Rc<Self>, file: &str, cards: Vec<Card>) {
        let (Some(g), Ok(screen)) = (self.gui.upgrade(), ImportWindow::new()) else { return };
        let books = self.books.borrow().clone();
        screen.set_file(file.into());
        screen.set_books(strings(books.iter().map(|b| self.book_label(b))));
        let current = self.book().and_then(|book| books.iter().position(|b| b.id == book.id));
        screen.set_book(current.unwrap_or(0) as i32);
        let import = Rc::new(Import {
            owner: Rc::downgrade(self), screen: screen.as_weak(), books, cards: Arc::new(cards),
            plan: RefCell::default(), ticket: Cell::default(),
        });
        let frame = Rc::downgrade(&g.open_modal(&screen, Some(&self.frame)));
        let i = import.clone();
        screen.on_book_picked(move || i.review(true));
        let i = import.clone();
        screen.on_options_changed(move || i.review(false));
        let i = import.clone();
        screen.on_import_now(move || {
            let (Some(me), Some(plan)) = (i.owner.upgrade(), i.plan.take()) else { return };
            let target = i.book().map(|b| me.book_label(b)).unwrap_or_default();
            if let Some(f) = frame.upgrade() { f.close(); }
            me.import(plan, target);
        });
        import.review(false);
    }

    fn import(self: &Rc<Self>, plan: CardImport, target: String) {
        let Some(g) = self.gui.upgrade() else { return };
        let (me, cfg, paths) = (self.clone(), g.cfg(), g.paths.clone());
        spawn(async move {
            me.job("Importing contacts", move || {
                thurn_mail::send::block_on(plan.apply(&paths, &cfg)).map(|n| format!("Imported {n} into {target}")).map_err(|e| format!("{e:#}"))
            }, |_, _| {}).await;
        });
    }
}

impl Import {
    fn book(&self) -> Option<&Book> { self.books.get(self.screen.upgrade()?.get_book() as usize) }

    /// `reset` drops the answers given for another book.
    fn review(self: &Rc<Self>, reset: bool) {
        let (Some(book), Some(screen)) = (self.book().cloned(), self.screen.upgrade()) else { return };
        let Some(g) = self.owner.upgrade().and_then(|me| me.gui.upgrade()) else { return };
        if reset { screen.set_replace(false); screen.set_separate(false); }
        let options = ImportOptions { replace: screen.get_replace(), separate: screen.get_separate() };
        screen.set_ready(false);
        self.plan.take();
        screen.set_summary("Checking the selected address book…".into());
        screen.set_preview("".into());
        let ticket = self.ticket.get() + 1;
        self.ticket.set(ticket);
        let (me, paths, cfg, cards) = (Rc::downgrade(self), g.paths.clone(), g.cfg(), self.cards.clone());
        spawn(async move {
            let result = jobs::work("contact-review", move || CardImport::review(&paths, &cfg, &book, &cards, options)).await;
            let Some(me) = me.upgrade().filter(|me| me.ticket.get() == ticket) else { return };
            let Some(screen) = me.screen.upgrade() else { return };
            match result {
                Ok(Ok(mut plan)) => {
                    let replacing = if options.replace { plan.matches } else { 0 };
                    screen.set_summary(format!("{} new · {replacing} to replace · {} skipped", plan.total() - replacing, plan.skipped).into());
                    screen.set_preview(std::mem::take(&mut plan.details).into());
                    screen.set_has_matches(plan.matches > 0);
                    screen.set_has_similar(plan.similar > 0);
                    screen.set_action(if replacing > 0 { "Import and Replace" } else { "Import" }.into());
                    screen.set_ready(plan.total() > 0);
                    me.plan.replace(Some(plan));
                }
                Ok(Err(e)) => screen.set_summary(format!("Cannot review contacts. {e:#}").into()),
                Err(_) => screen.set_summary("Import review interrupted.".into()),
            }
        });
    }
}
