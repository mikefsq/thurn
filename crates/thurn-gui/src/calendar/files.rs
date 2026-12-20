use super::*;

impl CalendarWin {
    /// Import…: an .ics file into a calendar you pick.
    pub(crate) fn import(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        let filter = gtk::FileFilter::new();
        filter.add_mime_type("text/calendar");
        for suffix in ["ics", "vcs", "ical", "icalendar"] { filter.add_suffix(suffix); }
        filter.set_name(Some("Calendar files"));
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        gtk::FileDialog::builder().title("Import Events").filters(&filters).modal(true).build().open(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(me), Ok(file)) = (w.upgrade(), r) else { return };
            me.open_calendar_file(&file);
        });
    }

    /// Preview a calendar file before the user chooses whether and where to import it.
    pub(crate) fn open_calendar_file(self: &Rc<Self>, file: &gio::File) {
        let name = file.basename().unwrap_or_default().to_string_lossy().into_owned();
        let weak = Rc::downgrade(self);
        file.load_contents_async(gio::Cancellable::NONE, move |result| {
            let Some(me) = weak.upgrade() else { return };
            let error = |reason: &str| {
                gtk::AlertDialog::builder().message(format!("Cannot open {name}")).detail(reason)
                    .build().show(Some(&me.window));
            };
            let bytes = match result {
                Ok((bytes, _)) => bytes,
                Err(e) => return error(e.message()),
            };
            let Ok(text) = std::str::from_utf8(&bytes) else { return error("The file is not valid UTF-8.") };
            let text = text.trim_start_matches('\u{feff}');
            let Some(mut root) = cal::parse_ical(text).filter(|root| root.name == "VCALENDAR") else {
                return error("The file does not contain an iCalendar calendar.");
            };
            if root.text("VERSION").trim() == "1.0" {
                let converted = match crate::vcalendar::convert(text) {
                    Ok(text) => text,
                    Err(e) => return error(&e.to_string()),
                };
                let Some(calendar) = cal::parse_ical(&converted) else { return error("Cannot read the converted events.") };
                root = calendar;
            }
            let mut events = Vec::new();
            for event in root.children_named("VEVENT") {
                let summary = event.text("SUMMARY");
                let title = if summary.is_empty() { "Untitled event" } else { &summary };
                let start = event.get("DTSTART").and_then(|p| {
                    if let Ok(date) = Date::strptime("%Y%m%d", &p.value) {
                        return Some(date.strftime("%a %-d %b %Y").to_string());
                    }
                    let at = Timestamp::from_second(cal::when_of(p)?).ok()?;
                    Some(me.tz.get().display(at).strftime(&format!("%a %-d %b %Y {} %Z", hm())).to_string())
                });
                events.push(match start { Some(start) => format!("{title} — {start}"), None => title.to_owned() });
            }
            let events_only = events.len();
            let tasks = root.children_named("VTODO").count();
            events.extend(root.children_named("VTODO").map(|t| format!("Task — {}", t.text("SUMMARY"))));
            if events.is_empty() { return error("The calendar file contains no events or tasks to import.") }
            let preview = gtk::Label::builder().label(events.join("\n")).selectable(true).xalign(0.0).wrap(true).max_width_chars(60).build();
            let scroll = gtk::ScrolledWindow::builder().child(&preview).max_content_height(240).propagate_natural_height(true).build();
            let cals: Vec<Calendar> = me.cals.borrow().iter().filter(|c| c.can_add()
                && ((events_only > 0 && c.has_events()) || (tasks > 0 && c.is_local() && c.has_tasks()))).cloned().collect();
            let names: Vec<String> = cals.iter().map(|c| format!("{} ({})", c.name, me.account_label(&c.account))).collect();
            let which = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
            let Some(g) = me.gui() else { return };
            let kind = if events_only == 0 { cal::CollectionKind::Tasks } else { cal::CollectionKind::Events };
            let selected = kind.destination(&g.cfg(), &cals).ok().and_then(|c| cals.iter().position(|x| x.id == c.id));
            which.set_selected(selected.map_or(gtk::INVALID_LIST_POSITION, |i| i as u32));
            let target: gtk::Widget = if cals.is_empty() {
                gtk::Label::builder().label(if tasks > 0 { "Create a local task list to import tasks." } else { "Create a calendar first." }).xalign(0.0).build().upcast()
            } else { which.clone().upcast() };
            let summary = gtk::Label::builder().xalign(0.).selectable(true).wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(52).build();
            let review_scroll = gtk::ScrolledWindow::builder().child(&summary).max_content_height(160)
                .propagate_natural_height(true).hscrollbar_policy(gtk::PolicyType::Never).build();
            let (dlg, ok) = me.dialog("Import Calendar", &[
                ("File", gtk::Label::builder().label(&name).xalign(0.0).wrap(true).build().upcast()),
                ("Items", scroll.upcast()), ("Into", target), ("Review", review_scroll.upcast()),
            ], "Import");
            ok.set_sensitive(false);
            let plan = Rc::new(RefCell::new(None));
            let review = {
                let (w, ok, plan) = (Rc::downgrade(&me), ok.downgrade(), plan.clone());
                let root = std::sync::Arc::new(root);
                let generation = Rc::new(Cell::new(0u64));
                move |dd: &gtk::DropDown| {
                    let (Some(button), Some(g)) = (ok.upgrade(), w.upgrade().and_then(|me| me.gui())) else { return };
                    button.set_sensitive(false);
                    plan.take();
                    let index = generation.get() + 1;
                    generation.set(index);
                    let Some(cal) = cals.get(dd.selected() as usize).cloned() else {
                        if !cals.is_empty() { summary.set_text("Default unavailable. Choose a destination."); }
                        return;
                    };
                    summary.set_text("Checking the selected calendar…");
                    let (root, paths, generation) = (root.clone(), g.paths.clone(), generation.clone());
                    let (summary, ok, plan) = (summary.clone(), ok.clone(), plan.clone());
                    glib::spawn_future_local(async move {
                        let result = gio::spawn_blocking(move || {
                            let store = thurn_core::store::Store::open_reader(&paths)?;
                            cal::review_import(&store, &cal, (*root).clone())
                        }).await;
                        let Some(button) = ok.upgrade().filter(|_| generation.get() == index) else { return };
                        match result {
                            Ok(Ok(review)) => {
                                let (new, existing, skip) = (review.new_count(), review.replacements.len(), review.skipped.len());
                                let mut info = format!("{new} new · {existing} to replace · {skip} skipped\nOne-time copy. Repeating events count once.");
                                for (label, items) in [("Replace", &review.replacements), ("Skip", &review.skipped)] {
                                    for name in items {
                                        info.push_str(&format!("\n{label} · {}", name.chars().take(70).collect::<String>()));
                                    }
                                }
                                summary.set_text(&info);
                                button.set_label(if existing > 0 { "Import and Replace" } else { "Import" });
                                button.set_sensitive(new + existing > 0);
                                *plan.borrow_mut() = Some(review);
                            }
                            Ok(Err(e)) => summary.set_text(&format!("Cannot review the import. {e:#}")),
                            Err(_) => summary.set_text("Import review interrupted."),
                        }
                    });
                }
            };
            review(&which);
            which.connect_selected_notify(review);
            let (w2, d2) = (Rc::downgrade(&me), dlg.downgrade());
            ok.connect_clicked(move |_| {
                let (Some(me), Some(dlg), Some(review)) = (w2.upgrade(), d2.upgrade(), plan.take()) else { return };
                let Some(g) = me.gui() else { return };
                let name = which.selected_item().and_downcast::<gtk::StringObject>().map(|s| s.string()).unwrap_or_default();
                let (paths, cfg, skipped) = (g.paths.clone(), g.cfg().as_ref().clone(), review.skipped.len());
                dlg.close();
                me.run("Importing", move || {
                    thurn_core::send::block_on(review.apply(&cfg, &paths)).map(|n| format!("Imported {n} items into {name} · {skipped} skipped")).map_err(|e| format!("{e:#}"))
                });
            });
            dlg.present();
        });
    }

    pub(crate) fn export(self: &Rc<Self>) {
        let cals = self.cals.borrow().clone();
        if cals.is_empty() {
            return self.status.set_text("Add a calendar before exporting.");
        }
        let names: Vec<String> = cals.iter().map(|c| if c.is_subscription() { c.name.clone() } else { format!("{} ({})", c.name, self.account_label(&c.account)) }).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let which = gtk::DropDown::from_strings(&refs);
        let (dlg, ok) = self.dialog("Export a Calendar", &[
            ("Calendar", which.clone().upcast()),
            ("", gtk::Label::builder().label("Save the events and tasks cached on this device as an .ics file. Sync first for the latest changes.")
                .xalign(0.).wrap(true).max_width_chars(44).build().upcast()),
        ], "Export…");
        let (w, d2) = (Rc::downgrade(self), dlg.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            let Some(cal) = cals.get(which.selected() as usize).cloned() else { return };
            d2.close();
            let w2 = Rc::downgrade(&me);
            gtk::FileDialog::builder().title("Export Calendar").initial_name(format!("{}.ics", cal.name)).modal(true).build().save(Some(&me.window), gio::Cancellable::NONE, move |r| {
                let (Some(me), Ok(file)) = (w2.upgrade(), r) else { return };
                let (Some(path), Some(g)) = (file.path(), me.gui()) else { return };
                match cal::export_ics(&g.store, &cal).and_then(|t| Ok(std::fs::write(&path, t)?)) {
                    Ok(()) => me.status.set_text(&format!("Exported {} to {}", cal.name, path.display())),
                    Err(e) => me.status.set_text(&format!("Not exported: {e:#}")),
                }
            });
        });
        dlg.present();
    }

    /// Print…: the period shown, as an agenda.
    pub(super) fn print(self: &Rc<Self>) {
        let a = self.anchor.get();
        let (first, last, title) = match self.view.get() {
            View::Day => (a, a, a.strftime("%A %-d %B %Y").to_string()),
            View::Week => {
                let s = self.week_start(a);
                (s, s + 6.days(), format!("{} – {}", s.strftime("%-d %b"), (s + 6.days()).strftime("%-d %b %Y")))
            }
            View::Year => (a.first_of_year(), a.last_of_year(), a.year().to_string()),
            View::Month => {
                let s = a.first_of_month();
                let e = s.last_of_month();
                (s, e, a.strftime("%B %Y").to_string())
            }
        };
        let calendars = self.cals.borrow().iter().filter(|c| c.has_events() && !self.hidden.borrow().contains(&c.id))
            .map(|c| self.calendar_label(c)).collect::<Vec<_>>();
        if calendars.is_empty() { return self.status.set_text("Show a calendar before printing."); }
        let occ = self.between(first, last + 1.day());
        let sources = calendars.join(", ");
        let mut agenda = format!("{title}\n{sources}\n");
        let mut d = first;
        while d <= last {
            let day: Vec<&Occurrence> = occ.iter().filter(|o| o.start.date() <= d && (o.end > self.midnight(d) || o.start.date() == d)).collect();
            if !day.is_empty() {
                agenda += &format!("\n{}\n", d.strftime("%A %-d %B"));
                for o in day {
                    let when = if o.all_day { "all day".to_string() } else { format!("{}–{}", o.start.strftime(hm()), o.end.strftime(hm())) };
                    let cal = self.calendar(o.calendar).map(|c| c.name).unwrap_or_default();
                    agenda += &format!("  {when}  {}  ({cal})\n", o.summary);
                    if !o.location.is_empty() {
                        agenda += &format!("    {}\n", o.location);
                    }
                }
            }
            d += 1.day();
        }
        let output = None;
        #[cfg(feature = "dev-shots")]
        let output = std::env::var("THURN_SHOT_PRINT").ok().map(std::path::PathBuf::from).or(output);
        if output.is_some() { return crate::message_ops::print_text(vec![agenda], &self.window, output); }
        let dialog = gtk::AlertDialog::builder().message(format!("Print agenda for {title}?"))
            .detail(format!("{} events · {}\n{sources}", occ.len(), self.tz.get().name()))
            .buttons(["Cancel", "Print…"]).cancel_button(0).default_button(1).build();
        let w = Rc::downgrade(self);
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |choice| {
            if let (Ok(1), Some(me)) = (choice, w.upgrade()) {
                crate::message_ops::print_text(vec![agenda], &me.window, None);
            }
        });
    }
}
