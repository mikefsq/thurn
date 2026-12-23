use super::*;

impl CalendarWin {
    pub(super) fn exchange_file_rows(self: &Rc<Self>, list: &gtk::Box, account: &str, event: &str, files: &[EventAttachment]) {
        crate::dialogs::clear_box(list);
        if files.is_empty() { list.append(&gtk::Label::new(Some("No attachments"))); }
        for file in files {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let name = file.filename();
            let label = gtk::Label::builder().label(&name).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).xalign(0.0).hexpand(true).build();
            if let Some(size) = file.size { label.set_tooltip_text(Some(&format!("{size} bytes"))); }
            row.append(&label);
            list.append(&row);
            if !file.is_file() { continue; }
            for (caption, save) in [("Open", false), ("Save As…", true)] {
                if !save && thurn_store::attachments::save_only(&name, file.content_type.as_deref().unwrap_or("")) {
                    row.append(&gtk::Label::builder().label("Save only").tooltip_text("This file type cannot be opened directly from Thurn.").build());
                    continue;
                }
                let button = gtk::Button::with_label(caption);
                let (win, weak_row) = (Rc::downgrade(self), row.downgrade());
                let (account, event, file) = (account.to_owned(), event.to_owned(), file.clone());
                button.connect_clicked(move |_| {
                    let (Some(win), Some(row)) = (win.upgrade(), weak_row.upgrade()) else { return };
                    let (account, event, file) = (account.clone(), event.clone(), file.clone());
                    row.set_sensitive(false);
                    glib::spawn_future_local(async move {
                        win.access_exchange_file(&account, event, file, save).await;
                        row.set_sensitive(true);
                    });
                });
                row.append(&button);
            }
        }
    }

    pub(super) async fn access_exchange_file(&self, account: &str, event: String, file: EventAttachment, save: bool) {
        let Some(g) = self.gui() else { return };
        let name = file.filename();
        let destination = if save {
            let dialog = gtk::FileDialog::builder().title("Save Attachment").initial_name(&name).modal(true).build();
            dialog.set_initial_folder(Some(&gio::File::for_path(thurn_store::attachments::download_dir())));
            let Ok(dest) = dialog.save_future(Some(&self.window)).await else { return };
            let Some(path) = dest.path() else {
                self.status.set_text("Choose a local destination for this file.");
                return;
            };
            Some(path)
        } else { None };
        let (cfg, paths) = (g.cfg(), g.paths.clone());
        let (probe, home) = (cfg.clone(), paths.clone());
        let check = gio::spawn_blocking(move ||
            probe.filters.virus != thurn_app::config::ClamMode::Off &&
            !thurn_mail::filters::Filters::detect(&probe, &home).has_scanner()).await;
        if !self.current() {
            return match check {
                Ok(true) => g.set_status("Attachment cancelled. ClamAV is unavailable.", true),
                Ok(false) => g.set_status("Attachment cancelled. Calendar closed.", false),
                Err(_) => g.set_status("Scanner check interrupted", true),
            };
        }
        let Ok(confirmed_unscanned) = check else { return self.status.set_text("Scanner check interrupted") };
        if g.cfg().filters.virus != cfg.filters.virus { return; }
        if confirmed_unscanned && !crate::dialogs::confirm_unscanned(self.window.upcast_ref(), &name, if save { "Save" } else { "Open" }).await {
            return;
        }
        if !self.current() || g.cfg().filters.virus != cfg.filters.virus { return; }
        let account = account.to_owned();
        self.status.set_text(&format!("Downloading {name}…"));
        let result = gio::spawn_blocking(move || {
            let acct = cfg.pim_account(&account)?;
            thurn_mail::send::block_on(graph_calendar::fetch_file(&acct, &cfg, &paths, &event, &file, destination.as_deref(), confirmed_unscanned))
        }).await;
        let (text, error) = match result {
            Ok(Ok(Some(warning))) => (warning.to_string(), true),
            Ok(Ok(None)) => (format!("{} {name}", if save { "Saved" } else { "Opened" }), false),
            Ok(Err(e)) => {
                if self.current() {
                    gtk::AlertDialog::builder().message("Could not access the attachment").detail(format!("{e:#}")).build().show(Some(&self.window));
                }
                (format!("{name}: {e:#}"), true)
            }
            Err(_) => ("Attachment download interrupted".to_owned(), true),
        };
        if self.current() { self.status.set_text(&text); }
        else { g.set_status(&text, error); }
    }

    pub(super) fn exchange_attachment_list(self: &Rc<Self>, list: &gtk::Box, account: String, occ: &Occurrence) {
        let event = occ.exchange_event_id.clone();
        if let Some(files) = &occ.exchange_attachments {
            self.exchange_file_rows(list, &account, &event, files);
            return;
        }
        // Older caches contain names only. Resolve their IDs on demand without a calendar resync.
        list.append(&gtk::Label::builder().label(&occ.exchange_files).wrap(true).xalign(0.0).build());
        let load = gtk::Button::with_label("Load attachments");
        let (win, weak_list) = (Rc::downgrade(self), list.downgrade());
        load.connect_clicked(move |button| {
            let (Some(win), Some(list)) = (win.upgrade(), weak_list.upgrade()) else { return };
            let Some(g) = win.gui() else { return };
            let (cfg, paths) = (g.cfg(), g.paths.clone());
            let (account, event, button) = (account.clone(), event.clone(), button.clone());
            button.set_sensitive(false);
            glib::spawn_future_local(async move {
                let (owner, id) = (account.clone(), event.clone());
                let result = gio::spawn_blocking(move || {
                    let acct = cfg.pim_account(&owner)?;
                    thurn_mail::send::block_on(graph_calendar::event_attachments(&acct, &paths, &id))
                }).await;
                match result {
                    Ok(Ok(files)) => win.exchange_file_rows(&list, &account, &event, &files),
                    Ok(Err(e)) => win.status.set_text(&format!("Loading attachments: {e:#}")),
                    Err(_) => win.status.set_text("Attachment listing interrupted"),
                }
                button.set_sensitive(true);
            });
        });
        list.append(&load);
    }

    pub(super) fn duplicate_notice(self: &Rc<Self>, g: &Gui, panel: &gtk::Box, native: &Object) {
        let Some(cal) = self.calendar(native.calendar).filter(graph_calendar::is_graph) else { return };
        let copies = match graph_calendar::imported_copies(&g.store, native) {
            Ok(copies) => copies,
            Err(e) => {
                self.status.set_text(&format!("Could not check for duplicate invitations: {e}"));
                return;
            }
        };
        for copy in copies {
            let Some(master) = copy.ical.children_named("VEVENT").find(|v| v.get("RECURRENCE-ID").is_none()) else { continue };
            let title = master.text("SUMMARY");
            let series = master.get("RRULE").is_some();
            let note = gtk::Label::builder()
                .label(format!("Showing the Microsoft 365 meeting. Hidden imported copy: {title}"))
                .wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(55).xalign(0.0).build();
            panel.append(&note);
            if !cal.can_edit() || cal.delegated { continue; }
            let remove = gtk::Button::with_label("Remove Imported Copy…");
            remove.set_halign(gtk::Align::Start);
            let (weak, native, cal) = (Rc::downgrade(self), native.clone(), cal.clone());
            remove.connect_clicked(move |_| {
                let Some(me) = weak.upgrade() else { return };
                let Some(g) = me.gui() else { return };
                let Ok(acct) = g.cfg().pim_account(&cal.account) else { return };
                let detail = if series {
                    "This deletes the entire imported series from Microsoft 365 on all devices. The original meeting and your response stay unchanged."
                } else {
                    "This deletes the imported appointment from Microsoft 365 on all devices. The original meeting and your response stay unchanged."
                };
                let detail = format!("{detail} Exchange may delete newer changes to the copy.");
                let ask = gtk::AlertDialog::builder().message(format!("Remove the imported copy of “{title}”?"))
                    .detail(detail).buttons(["Cancel", "Remove Imported Copy"]).cancel_button(0).default_button(0).build();
                let (weak, paths, cal, native, copy) = (weak.clone(), g.paths.clone(), cal.clone(), native.clone(), copy.clone());
                ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| {
                    let (Ok(1), Some(me)) = (r, weak.upgrade()) else { return };
                    me.run_edit("Removing imported copy", move || {
                        thurn_mail::send::block_on(graph_calendar::remove_imported_copy(&acct, &paths, &cal, &native, &copy))
                            .map(|_| "Removed imported copy".to_owned()).map_err(|e| format!("{e:#}"))
                    });
                });
            });
            panel.append(&remove);
        }
    }
}
