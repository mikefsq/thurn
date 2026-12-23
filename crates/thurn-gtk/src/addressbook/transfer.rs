use super::*;

impl AddressBook {
    pub(super) fn export_book(self: &Rc<Self>) {
        let Some(book) = self.book() else {
            self.status.set_text("Select an address book on the left to export its contacts.");
            return;
        };
        let Some(gui) = self.gui() else { return };
        let (paths, weak) = (gui.paths.clone(), Rc::downgrade(self));
        let title = self.book_label(&book);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let store = thurn_store::store::Store::open_reader(&paths)?;
                ab::export_vcards(&store, &book)
            }).await;
            let Some(me) = weak.upgrade() else { return };
            let (data, count) = match result {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => return me.status.set_text(&format!("Export failed. {e:#}")),
                Err(_) => return me.status.set_text("Export interrupted."),
            };
            let dialog = gtk::AlertDialog::builder().message(format!("Export {count} vCards?"))
                .detail(format!("{title}\nIncludes every card cached on this computer, even when search is active. Sync first for the latest changes."))
                .buttons(["Cancel", "Choose File…"]).cancel_button(0).default_button(1).build();
            dialog.choose(Some(&me.window), gio::Cancellable::NONE, move |answer| {
                let (Ok(1), Some(me)) = (answer, weak.upgrade()) else { return };
                gtk::FileDialog::builder().title("Export Address Book").initial_name("contacts.vcf").modal(true).build()
                    .save(Some(&me.window), gio::Cancellable::NONE, move |res| {
                        let Ok(file) = res else { return };
                        file.replace_contents_async(data.into_bytes(), None, false, gio::FileCreateFlags::PRIVATE,
                            gio::Cancellable::NONE, move |result| {
                                if let Some(me) = weak.upgrade() {
                                    match result {
                                        Ok(_) => me.status.set_text(&format!("Exported {count} vCards from {title}")),
                                        Err((_, e)) => me.status.set_text(&format!("Export failed. {e}")),
                                    }
                                }
                            });
                    });
            });
        });
    }

    pub(super) fn choose_contact_file(self: &Rc<Self>) {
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
        if self.dirty() {
            let file = file.clone();
            return self.leave_form(move |me| me.open_contact_file(&file));
        }
        let weak = Rc::downgrade(self);
        let name = file.basename().unwrap_or_default().to_string_lossy().into_owned();
        let read = file.load_contents_future();
        glib::spawn_future_local(async move {
            let result = read.await;
            let Some(me) = weak.upgrade() else { return };
            let error = |reason: &str| {
                gtk::AlertDialog::builder().message(format!("Cannot open {name}")).detail(reason)
                    .build().show(Some(&me.window));
            };
            let bytes = match result { Ok((bytes, _)) => bytes, Err(e) => return error(e.message()) };
            let cards = gio::spawn_blocking(move || {
                std::str::from_utf8(&bytes).ok().map(|s| thurn_ical::vcard::parse_all(s.trim_start_matches('\u{feff}')))
            }).await;
            // A desktop open request can supply several files before the books have loaded.
            while me.loading.get() && me.current() { glib::timeout_future(std::time::Duration::from_millis(10)).await; }
            if !me.current() { return; }
            let cards = match cards {
                Ok(Some(cards)) if !cards.is_empty() => cards,
                Ok(Some(_)) => return error("This file contains no vCard contacts."),
                Ok(None) => return error("The contact file is not valid UTF-8."),
                Err(_) => return error("Reading the contact file was interrupted."),
            };
            let cards = std::sync::Arc::new(cards);
            let dialog = gtk::Window::builder().title("Import Contacts").transient_for(&me.window)
                .modal(true).default_width(440).destroy_with_parent(true).build();
            let area = gtk::Box::new(gtk::Orientation::Vertical, 8);
            dialog.set_child(Some(&area));
            area.set_margin_top(12);
            area.set_margin_bottom(12);
            area.set_margin_start(12);
            area.set_margin_end(12);
            area.append(&gtk::Label::builder().label(&name).xalign(0.0).wrap(true).build());
            let books = me.books.borrow().clone();
            let names: Vec<_> = books.iter().map(|b| me.book_label(b)).collect();
            let picker = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
            if let Some(book) = me.book() && let Some(i) = books.iter().position(|b| b.id == book.id) {
                picker.set_selected(i as u32);
            }
            if books.is_empty() {
                area.append(&gtk::Label::new(Some("Create a local address book in the sidebar first.")));
            } else {
                area.append(&gtk::Label::builder().label("Import into address book").xalign(0.0).build());
                area.append(&picker);
            }
            let summary = gtk::Label::builder().xalign(0.).wrap(true).build();
            let preview = gtk::Label::builder().xalign(0.).yalign(0.).selectable(true).wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(60).build();
            area.append(&summary);
            area.append(&gtk::ScrolledWindow::builder().child(&preview).min_content_height(110).max_content_height(260)
                .hscrollbar_policy(gtk::PolicyType::Never).propagate_natural_height(true).build());
            let replace = gtk::CheckButton::builder().label("Replace cards with matching IDs").visible(false).build();
            let separate = gtk::CheckButton::builder().label("Add separate cards for shared email addresses").visible(false).build();
            area.append(&replace);
            area.append(&separate);
            let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            buttons.set_halign(gtk::Align::End);
            let close = gtk::Button::with_label("Close");
            let import = gtk::Button::with_label("Import");
            import.set_sensitive(false);
            buttons.append(&close);
            buttons.append(&import);
            area.append(&buttons);
            let window = dialog.downgrade();
            close.connect_clicked(move |_| { if let Some(window) = window.upgrade() { window.close(); } });
            let plan = Rc::new(RefCell::new(None));
            let generation = Rc::new(Cell::new(0));
            let review = {
                let (weak, button, plan) = (Rc::downgrade(&me), import.downgrade(), plan.clone());
                let (picker, replace, separate) = (picker.downgrade(), replace.downgrade(), separate.downgrade());
                move |reset: bool| {
                    let (Some(picker), Some(replace), Some(separate), Some(button)) =
                        (picker.upgrade(), replace.upgrade(), separate.upgrade(), button.upgrade()) else { return };
                    let Some(book) = books.get(picker.selected() as usize).cloned() else { return };
                    let Some(gui) = weak.upgrade().and_then(|me| me.gui()) else { return };
                    if reset { replace.set_active(false); separate.set_active(false); }
                    let options = ab::ImportOptions { replace: replace.is_active(), separate: separate.is_active() };
                    button.set_sensitive(false);
                    plan.take();
                    summary.set_text("Checking the selected address book…");
                    preview.set_text("");
                    let ticket = generation.get() + 1;
                    generation.set(ticket);
                    let (paths, cfg, cards) = (gui.paths.clone(), gui.cfg(), cards.clone());
                    let (summary, preview) = (summary.clone(), preview.clone());
                    let (plan, generation) = (plan.clone(), generation.clone());
                    glib::spawn_future_local(async move {
                        let result = gio::spawn_blocking(move || ab::CardImport::review(&paths, &cfg, &book, &cards, options)).await;
                        if generation.get() != ticket { return; }
                        match result {
                            Ok(Ok(mut reviewed)) => {
                                let replacing = if options.replace { reviewed.matches } else { 0 };
                                summary.set_text(&format!("{} new · {replacing} to replace · {} skipped", reviewed.total() - replacing, reviewed.skipped));
                                preview.set_text(&std::mem::take(&mut reviewed.details));
                                replace.set_visible(reviewed.matches > 0);
                                separate.set_visible(reviewed.similar > 0);
                                button.set_label(if replacing > 0 { "Import and Replace" } else { "Import" });
                                button.set_sensitive(reviewed.total() > 0);
                                *plan.borrow_mut() = Some(reviewed);
                            }
                            Ok(Err(e)) => summary.set_text(&format!("Cannot review contacts. {e:#}")),
                            Err(_) => summary.set_text("Import review interrupted."),
                        }
                    });
                }
            };
            review(false);
            for option in [&replace, &separate] {
                let update = review.clone();
                option.connect_toggled(move |_| update(false));
            }
            picker.connect_selected_notify(move |_| review(true));
            let (window, weak) = (dialog.downgrade(), Rc::downgrade(&me));
            import.connect_clicked(move |_| {
                let (Some(me), Some(plan)) = (weak.upgrade(), plan.take()) else { return };
                if let Some(window) = window.upgrade() { window.close(); }
                let Some(g) = me.gui() else { return };
                let (cfg, paths) = (g.cfg(), g.paths.clone());
                let target = picker.selected_item().and_downcast::<gtk::StringObject>().map(|s| s.string()).unwrap_or_default();
                me.run("Importing contacts", move || {
                    thurn_mail::send::block_on(plan.apply(&paths, &cfg))
                        .map(|n| format!("Imported {n} into {target}")).map_err(|e| format!("{e:#}"))
                }, |_, _| {});
            });
            dialog.present();
        });
    }

}
