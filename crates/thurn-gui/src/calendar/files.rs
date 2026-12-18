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
            let converted;
            let text = if root.text("VERSION").trim() == "1.0" {
                converted = match crate::vcalendar::convert(text) {
                    Ok(text) => text,
                    Err(e) => return error(&e.to_string()),
                };
                let Some(calendar) = cal::parse_ical(&converted) else { return error("Cannot read the converted events.") };
                root = calendar;
                converted.as_str()
            } else { text };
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
            let cals: Vec<Calendar> = me.cals.borrow().iter().filter(|c| !c.readonly && c.has_events() && (events_only > 0 || c.is_local())).cloned().collect();
            let names: Vec<String> = cals.iter().map(|c| format!("{} ({})", c.name, me.account_label(&c.account))).collect();
            let which = gtk::DropDown::from_strings(&names.iter().map(String::as_str).collect::<Vec<_>>());
            let target: gtk::Widget = if cals.is_empty() {
                gtk::Label::builder().label(if tasks > 0 { "Create a local calendar to import tasks." } else { "Create a calendar first." }).xalign(0.0).build().upcast()
            } else { which.clone().upcast() };
            let (dlg, ok) = me.dialog("Import Calendar", &[
                ("File", gtk::Label::builder().label(&name).xalign(0.0).wrap(true).build().upcast()),
                (if tasks > 0 { "Items (tasks import locally only)" } else { "Events" }, scroll.upcast()), ("Into", target),
            ], "Import");
            ok.set_sensitive(!cals.is_empty());
            let text = text.to_owned();
            let (w2, d2) = (Rc::downgrade(&me), dlg.clone());
            ok.connect_clicked(move |_| {
                let Some(me) = w2.upgrade() else { return };
                let Some(cal) = cals.get(which.selected() as usize).cloned() else { return };
                let Some(g) = me.gui() else { return };
                let cfg = g.cfg().as_ref().clone();
                let (paths, text) = (g.paths.clone(), text.clone());
                d2.close();
                me.run("Importing", move || {
                    thurn_core::send::block_on(cal::import_ics(&cfg, &paths, &cal, &text)).map(|n| format!("Imported {n} items into {}", cal.name)).map_err(|e| format!("{e:#}"))
                });
            });
            dlg.present();
        });
    }

    pub(crate) fn export(self: &Rc<Self>) {
        let cals = self.cals.borrow().clone();
        if cals.is_empty() {
            return;
        }
        let names: Vec<String> = cals.iter().map(|c| if c.is_subscription() { c.name.clone() } else { format!("{} ({})", c.name, self.account_label(&c.account)) }).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let which = gtk::DropDown::from_strings(&refs);
        let (dlg, ok) = self.dialog("Export a Calendar", &[("Calendar", which.clone().upcast())], "Export…");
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
            View::Month | View::Year => {
                let s = a.first_of_month();
                let e = s.last_of_month();
                (s, e, a.strftime("%B %Y").to_string())
            }
        };
        let occ = self.between(first, last + 1.day());
        let esc = |t: &str| glib::markup_escape_text(t).to_string();
        let mut html = format!(
            "<html><head><meta charset=utf-8><style>body{{font-family:sans-serif;font-size:11pt}} h1{{font-size:16pt}} h2{{font-size:12pt;margin:14px 0 4px;border-bottom:1px solid #999}} td{{padding:2px 10px 2px 0;vertical-align:top}} .t{{color:#555;white-space:nowrap}} .c{{color:#777}}</style></head><body><h1>{}</h1>",
            esc(&title)
        );
        let mut d = first;
        while d <= last {
            let day: Vec<&Occurrence> = occ.iter().filter(|o| o.start.date() <= d && (o.end > self.midnight(d) || o.start.date() == d)).collect();
            if !day.is_empty() {
                html += &format!("<h2>{}</h2><table>", d.strftime("%A %-d %B"));
                for o in day {
                    let when = if o.all_day { "all day".to_string() } else { format!("{}–{}", o.start.strftime(hm()), o.end.strftime(hm())) };
                    let cal = self.calendar(o.calendar).map(|c| c.name).unwrap_or_default();
                    let place = if o.location.is_empty() { String::new() } else { format!("<br><span class=c>{}</span>", esc(&o.location)) };
                    html += &format!("<tr><td class=t>{when}</td><td><b>{}</b>{place}</td><td class=c>{}</td></tr>", esc(&o.summary), esc(&cal));
                }
                html += "</table>";
            }
            d += 1.day();
        }
        html += "</body></html>";
        #[cfg(has_webkit)]
        if crate::html_enabled() {
            let output = None;
            #[cfg(feature = "dev-shots")]
            let output = std::env::var("THURN_SHOT_PRINT").ok().map(std::path::PathBuf::from).or(output);
            return crate::htmlview::HtmlView::print(&html, &self.window, output);
        }
        self.status.set_text("Calendar printing requires sandboxed WebKit");
    }
}
