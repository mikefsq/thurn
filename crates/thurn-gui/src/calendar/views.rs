use super::*;

impl CalendarWin {
    pub(super) fn load_range(&self, from: CalendarTime, to: CalendarTime) {
        if self.object_range.get() == Some((from, to)) { return; }
        let Some(g) = self.gui() else { return };
        match cal::lookup(&g.store, &self.cals.borrow(), cal::Lookup::Range(from, to)) {
            Ok(objects) => {
                self.objects.replace(objects);
                self.object_range.set(Some((from, to)));
            }
            Err(e) => {
                self.objects.borrow_mut().clear();
                self.object_range.set(None);
                self.status.set_text("Could not load calendar events.");
                log::warn!("Loading calendar events: {e:#}");
            }
        }
    }

    /// The occurrences in [from, to) of the calendars shown, in the view's zone.
    pub(super) fn between(&self, from: Date, to: Date) -> Vec<Occurrence> {
        let (from, to) = (self.midnight(from), self.midnight(to));
        self.load_range(from, to);
        let hidden = self.hidden.borrow();
        cal::occurrences(&self.objects.borrow(), from, to).into_iter().filter(|o| !hidden.contains(&o.calendar)).collect()
    }

    pub(super) fn select_mini(&self, a: Date) {
        self.mini_quiet.set(true);
        if let Ok(dt) = glib::DateTime::from_local(a.year().into(), a.month() as i32, a.day() as i32, 0, 0, 0.0) {
            self.mini.select_day(&dt);
        }
        self.mini_quiet.set(false);
    }

    pub(super) fn redraw(self: &Rc<Self>) {
        // Keyboard navigation must update the view buttons too.
        let want = self.toggles.borrow().iter().find(|(v, b)| *v == self.view.get() && !b.is_active()).map(|(_, b)| b.clone());
        if let Some(b) = want {
            b.set_active(true);
            return;
        }
        crate::dialogs::clear_box(&self.body);
        *self.area.borrow_mut() = None;
        self.hits.borrow_mut().clear();
        self.chips.borrow_mut().clear();
        let a = self.anchor.get();
        self.select_mini(a);
        let q = self.search.text().trim().to_lowercase();
        self.views.set_visible(q.is_empty());
        self.nav.set_visible(q.is_empty());
        self.mini.set_sensitive(q.is_empty());
        self.back.set_visible(!q.is_empty());
        if !q.is_empty() {
            self.back.set_label(&format!("Back to {:?}", self.view.get()));
            self.title.set_markup("<big><b>Search</b></big>");
            return self.results(&q);
        }
        match self.view.get() {
            View::Year => {
                self.title.set_markup(&format!("<big><b>{}</b></big>", a.year()));
                self.year();
            }
            View::Month => {
                self.title.set_markup(&format!("<big><b>{}</b> {}</big>", a.strftime("%B"), a.year()));
                self.month();
            }
            View::Week => {
                let s = self.week_start(a);
                self.title.set_markup(&format!("<big><b>{}</b> {}</big>", s.strftime("%B"), s.year()));
                self.timeline((0..7).map(|i| s + i.days()).collect());
            }
            View::Day => {
                self.title.set_markup(&format!("<big><b>{}</b> {}</big>", a.strftime("%-d %B"), a.strftime("%Y   %A")));
                self.timeline(vec![a]);
            }
        }
    }


    pub(super) fn year(self: &Rc<Self>) {
        let y = self.anchor.get().year();
        let first = Date::new(y, 1, 1).unwrap();
        let occ = self.between(first, Date::new(y + 1, 1, 1).unwrap());
        let mut busy: HashSet<Date> = HashSet::new();
        for o in &occ {
            let mut d = o.start.date();
            let last = if o.all_day { last_day(o.end) } else { o.end.date() };
            while d <= last && d.year() <= y {
                busy.insert(d);
                d += 1.day();
            }
        }
        let today = self.today();
        let grid = gtk::Grid::builder().row_spacing(18).column_spacing(24).column_homogeneous(true).margin_top(8).margin_start(8).margin_end(8).build();
        for m in 0..12i8 {
            let mf = Date::new(y, m + 1, 1).unwrap();
            let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
            let head = gtk::Button::builder().label(mf.strftime("%B").to_string()).css_classes(["flat", "yearmonth"]).halign(gtk::Align::Start).build();
            let (w, d) = (Rc::downgrade(self), mf);
            head.connect_clicked(move |_| {
                if let Some(me) = w.upgrade() {
                    me.anchor.set(d);
                    me.view.set(View::Month);
                    me.redraw();
                }
            });
            b.append(&head);
            let g = gtk::Grid::builder().column_homogeneous(true).build();
            for (i, d) in self.weekday_names(true).iter().enumerate() {
                g.attach(&gtk::Label::builder().label(*d).css_classes(["dim", "caption"]).build(), i as i32, 0, 1, 1);
            }
            let start = self.week_start(mf);
            for n in 0..42 {
                let d = start + n.days();
                if d.month() != m + 1 {
                    continue;
                }
                let l = gtk::Button::builder().label(d.day().to_string()).css_classes(["flat", "yearday"]).build();
                if busy.contains(&d) {
                    l.add_css_class("busy");
                }
                if d == self.anchor.get() { l.add_css_class("chosen"); }
                if d == today {
                    l.add_css_class("today");
                }
                let (w, d2) = (Rc::downgrade(self), d);
                l.connect_clicked(move |_| {
                    if let Some(me) = w.upgrade() {
                        me.anchor.set(d2);
                        me.view.set(View::Day);
                        me.redraw();
                    }
                });
                g.attach(&l, n % 7, n / 7 + 1, 1, 1);
            }
            b.append(&g);
            grid.attach(&b, (m % 4) as i32, (m / 4) as i32, 1, 1);
        }
        let scroll = gtk::ScrolledWindow::builder().child(&grid).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
        no_scroll_to_focus(&scroll);
        self.body.append(&scroll);
    }


    pub(super) fn month(self: &Rc<Self>) {
        let a = self.anchor.get();
        let first = a.first_of_month();
        let start = self.week_start(first);
        let occ = self.between(start, start + 42.days());
        let today = self.today();
        let heads = gtk::Box::builder().homogeneous(true).build();
        for d in self.weekday_names(false) {
            heads.append(&gtk::Label::builder().label(d).xalign(1.0).margin_end(8).css_classes(["dim"]).build());
        }
        self.body.append(&heads);
        let grid = gtk::Grid::builder().row_homogeneous(true).column_homogeneous(true).hexpand(true).vexpand(true).build();
        grid.add_css_class("calendar-month");
        for n in 0..42 {
            let day = start + n.days();
            let cell = gtk::Box::new(gtk::Orientation::Vertical, 1);
            cell.add_css_class("day");
            if day == a { cell.add_css_class("chosen"); }
            if day.month() != a.month() {
                cell.add_css_class("other");
            }
            if day.weekday().to_monday_one_offset() >= 6 {
                cell.add_css_class("weekend");
            }
            let num = gtk::Label::builder()
                .label(if day.day() == 1 { day.strftime("%-d %b").to_string() } else { day.day().to_string() })
                .halign(gtk::Align::End)
                .css_classes(["daynum"])
                .build();
            if day == today {
                num.add_css_class("today");
            }
            cell.append(&num);
            let mine: Vec<&Occurrence> = occ.iter().filter(|o| o.start.date() <= day && (o.end > self.midnight(day) || o.start.date() == day)).collect();
            const SHOWN: usize = 4;
            for o in mine.iter().take(if mine.len() > SHOWN { SHOWN - 1 } else { SHOWN }) {
                cell.append(&self.chip(o));
            }
            if mine.len() > SHOWN {
                let more = gtk::Button::builder().label(format!("{} more…", mine.len() - (SHOWN - 1))).css_classes(["flat", "more"]).halign(gtk::Align::Start).build();
                let (w, d) = (Rc::downgrade(self), day);
                more.connect_clicked(move |_| {
                    if let Some(me) = w.upgrade() {
                        me.anchor.set(d);
                        me.view.set(View::Day);
                        me.redraw();
                    }
                });
                cell.append(&more);
            }
            let click = gtk::GestureClick::new();
            let (w, d, c2) = (Rc::downgrade(self), day, cell.downgrade());
            click.connect_pressed(move |_, n, x, y| {
                let (Some(me), Some(c2)) = (w.upgrade(), c2.upgrade()) else { return };
                if n == 1 {
                    me.anchor.set(d);
                    if let Some(parent) = c2.parent() {
                        let mut sibling = parent.first_child();
                        while let Some(item) = sibling {
                            item.remove_css_class("chosen");
                            sibling = item.next_sibling();
                        }
                    }
                    c2.add_css_class("chosen");
                    me.select_mini(d);
                } else if n == 2 {
                    let at = d.at(9, 0, 0, 0);
                    me.new_event(at, at + me.default_len(), false, c2.upcast_ref(), gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
                }
            });
            cell.add_controller(click);
            self.drop_day(&cell, day);
            let menu = gtk::GestureClick::new();
            menu.set_button(3);
            let (w, d, c2) = (Rc::downgrade(self), day, cell.downgrade());
            menu.connect_pressed(move |_, _, x, y| {
                if let (Some(me), Some(c2)) = (w.upgrade(), c2.upgrade()) {
                    me.slot_menu(c2.upcast_ref(), x, y, d.at(9, 0, 0, 0));
                }
            });
            cell.add_controller(menu);
            let (w, d) = (Rc::downgrade(self), day);
            let nclick = gtk::GestureClick::new();
            nclick.connect_released(move |_, _, _, _| {
                if let Some(me) = w.upgrade() {
                    me.anchor.set(d);
                    me.view.set(View::Day);
                    me.redraw();
                }
            });
            num.add_controller(nclick);
            grid.attach(&cell, n % 7, n / 7, 1, 1);
        }
        self.body.append(&grid);
    }

    /// An event as a small button (month view and the all-day row).
    pub(super) fn chip(self: &Rc<Self>, o: &Occurrence) -> gtk::Button {
        let rgba = self.colour_of(o.calendar);
        let text = if o.all_day {
            format!("<span foreground=\"{}\">▌</span>{}", hex(&rgba), glib::markup_escape_text(&o.summary))
        } else {
            format!("<span foreground=\"{}\">●</span> {} <span alpha=\"60%\">{}</span>", hex(&rgba), glib::markup_escape_text(&o.summary), o.start.strftime(hm()))
        };
        let l = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build();
        l.set_markup(&text);
        let b = gtk::Button::builder().child(&l).css_classes(["flat", "chip"]).build();
        if o.all_day {
            b.add_css_class("allday-chip");
        }
        b.set_tooltip_text(Some(&describe(o)));
        let (w, o2) = (Rc::downgrade(self), o.clone());
        b.connect_clicked(move |b| {
            if let Some(me) = w.upgrade() {
                me.open(&o2, b.upcast_ref(), gtk::gdk::Rectangle::new(0, 0, b.width(), b.height()));
            }
        });
        if !self.readonly(o.calendar) {
            let key = format!("{}#{}", o.url, o.start.instant.as_second());
            self.chips.borrow_mut().insert(key.clone(), o.clone());
            let src = gtk::DragSource::new();
            src.set_actions(gtk::gdk::DragAction::MOVE);
            src.connect_prepare(move |_, _, _| Some(gtk::gdk::ContentProvider::for_value(&format!("thurn-event:{key}").to_value())));
            b.add_controller(src);
        }
        let menu = gtk::GestureClick::new();
        menu.set_button(3);
        let (w, o2, b2) = (Rc::downgrade(self), o.clone(), b.clone());
        menu.connect_pressed(move |_, _, x, y| {
            if let Some(me) = w.upgrade() {
                me.event_menu(&o2, b2.upcast_ref(), x, y);
            }
        });
        b.add_controller(menu);
        b
    }

    /// A day (month cell, all-day column) takes dropped events: moved there.
    pub(super) fn drop_day(self: &Rc<Self>, w: &impl IsA<gtk::Widget>, day: Date) {
        let t = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
        let me = Rc::downgrade(self);
        t.connect_drop(move |_, v, _, _| {
            let (Some(me), Ok(text)) = (me.upgrade(), v.get::<String>()) else { return false };
            let Some(key) = text.strip_prefix("thurn-event:") else { return false };
            let Some(o) = me.chips.borrow().get(key).cloned() else { return false };
            let delta = day - o.start.date();
            if delta.is_zero() {
                return false;
            }
            let zone = o.tzid.as_deref().map(cal::zone).unwrap_or(o.start.zone);
            let shifted = |t: CalendarTime| cal::at_local(zone, t.in_zone(zone).datetime() + delta);
            let (Some(s), Some(e)) = (shifted(o.start), shifted(o.end)) else {
                return false;
            };
            glib::idle_add_local_once(move || me.reschedule(&o, s, e));
            true
        });
        w.add_controller(t);
    }

    pub(super) fn event_menu(self: &Rc<Self>, o: &Occurrence, at: &gtk::Widget, x: f64, y: f64) {
        let ro = self.readonly(o.calendar);
        let mut items: Vec<(&str, MenuAction)> = vec![];
        let o1 = o.clone();
        items.push(("Copy", Box::new(move |me| *me.copied.borrow_mut() = Some(o1.clone()))));
        if !ro {
            let o2 = o.clone();
            items.push(("Duplicate", Box::new(move |me| me.paste_at(&o2, o2.start))));
            let (o3, at2) = (o.clone(), at.clone());
            items.push(("Open…", Box::new(move |me| me.open(&o3, &at2, gtk::gdk::Rectangle::new(0, 0, 1, 1)))));
        }
        self.menu(at, x, y, items);
    }

    pub(super) fn slot_menu(self: &Rc<Self>, at: &gtk::Widget, x: f64, y: f64, when: DateTime) {
        let mut items: Vec<(&str, MenuAction)> = vec![];
        let (at2, rect) = (at.clone(), gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
        items.push(("New Event", Box::new(move |me| me.new_event(when, when + me.default_len(), false, &at2, rect))));
        if let Some(c) = self.copied.borrow().clone() {
            items.push(("Paste", Box::new(move |me| {
                if let Some(at) = cal::at_local(me.tz.get(), when) { me.paste_at(&c, at); }
            })));
        }
        self.menu(at, x, y, items);
    }

    pub(super) fn menu(self: &Rc<Self>, at: &gtk::Widget, x: f64, y: f64, items: Vec<(&str, MenuAction)>) {
        let pop = gtk::Popover::new();
        pop.set_has_arrow(false);
        let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
        for (label, f) in items {
            let x = gtk::Button::with_label(label);
            x.add_css_class("flat");
            if let Some(l) = x.child().and_downcast::<gtk::Label>() {
                l.set_xalign(0.0);
            }
            let (w, p2) = (Rc::downgrade(self), pop.clone());
            x.connect_clicked(move |_| {
                p2.popdown();
                if let Some(me) = w.upgrade() {
                    f(&me);
                }
            });
            b.append(&x);
        }
        pop.set_child(Some(&b));
        let (at, rect) = anchor(at, gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
        crate::dialogs::attach_popover(&pop, &at, Some(&rect));
        self.track(&pop);
        pop.popup();
    }

    /// A copy of an event at another time (timed: that time; all-day: that day).
    pub(super) fn paste_at(self: &Rc<Self>, o: &Occurrence, at: CalendarTime) {
        let Some(g) = self.gui() else { return };
        let calendar = match self.calendar(o.calendar).filter(|c| !c.readonly) {
            Some(c) => c,
            None => match self.cals.borrow().iter().find(|c| !c.readonly).cloned() {
                Some(c) => c,
                None => return,
            },
        };
        let Ok(acct) = g.cfg().pim_account(&calendar.account) else { return };
        let tzv = o.tzid.as_deref().map(cal::zone).unwrap_or(self.tz.get());
        let len = o.end - o.start;
        let (start, end) = if o.all_day {
            let d = at.date();
            let days = last_day(o.end) - o.start.date();
            (d.to_datetime(Time::MIN), (d + days).to_datetime(Time::MIN))
        } else {
            (at.in_zone(tzv).datetime(), (at + len).in_zone(tzv).datetime())
        };
        let edit = Edit {
            summary: o.summary.clone(),
            location: o.location.clone(),
            description: o.description.clone(),
            all_day: o.all_day,
            start,
            end,
            repeat: Repeat::Never,
            tz: o.tzid.clone().or_else(|| self.tz_name()),
            alert: o.alert.map(Alert::Before).unwrap_or(Alert::None),
            url: Some(o.link.clone()),
            busy: Some(o.busy),
            private: Some(o.private),
            ..Default::default()
        };
        let (paths, name) = (g.paths.clone(), o.summary.clone());
        self.run("Copying", move || {
            thurn_core::send::block_on(cal::create(&acct, &paths, &calendar, &edit)).map(|_| format!("Added a copy of {name}")).map_err(|e| format!("{e:#}"))
        });
    }


    pub(super) fn results(self: &Rc<Self>, q: &str) {
        // Expand matching events into occurrences within ten years of today in either direction.
        let t = self.today();
        let (from, to) = (self.midnight(t - 3653.days()), self.midnight(t + 3653.days()));
        self.load_range(from, to);
        let hidden = self.hidden.borrow().clone();
        let matching: Vec<Object> = self
            .objects
            .borrow()
            .iter()
            .filter(|o| !hidden.contains(&o.calendar))
            .filter(|o| o.ical.children_named("VEVENT").any(|e| ["SUMMARY", "LOCATION", "DESCRIPTION"].iter().any(|k| e.text(k).to_lowercase().contains(q))))
            .cloned()
            .collect();
        let mut occ = cal::occurrences(&matching, from, to);
        // List upcoming matches first, followed by past matches in reverse date order.
        let now = self.midnight(t);
        occ.sort_by_key(|o| if o.end >= now { (0, o.start.instant.as_second()) } else { (1, -o.start.instant.as_second()) });

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        let mut seen = HashSet::new();
        let mut results = Vec::new();
        for o in occ.iter().filter(|o| [&o.summary, &o.location, &o.description].iter().any(|s| s.to_lowercase().contains(q))) {
            if !seen.insert((o.calendar, o.uid.clone(), o.instance, o.start.instant)) {
                continue;
            }
            if results.len() == 400 { break; }
            results.push(o.clone());
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.set_margin_top(4);
            row.set_margin_bottom(4);
            row.set_margin_start(8);
            let when = gtk::Label::builder().label(o.start.strftime("%a %-d %b %Y").to_string()).width_chars(16).xalign(0.0).css_classes(["dim"]).build();
            let time = gtk::Label::builder().label(if o.all_day { "all-day".into() } else { o.start.strftime(hm()).to_string() }).width_chars(7).xalign(0.0).css_classes(["dim"]).build();
            let title = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
            title.set_markup(&format!(
                "<span foreground=\"{}\">●</span> {}{}",
                hex(&self.colour_of(o.calendar)),
                glib::markup_escape_text(&o.summary),
                if o.location.is_empty() { String::new() } else { format!("  <span alpha=\"60%\">{}</span>", glib::markup_escape_text(&o.location)) }
            ));
            row.append(&when);
            row.append(&time);
            row.append(&title);
            if let Some(c) = self.calendar(o.calendar) {
                let source = self.calendar_label(&c);
                row.append(&gtk::Label::builder().label(&source).tooltip_text(&source).max_width_chars(26)
                    .ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["dim"]).margin_end(8).build());
            }
            let r = gtk::ListBoxRow::new();
            r.set_child(Some(&row));
            list.append(&r);
        }
        let count = results.len();
        let weak = Rc::downgrade(self);
        list.connect_row_activated(move |_, row| {
            if let Some(me) = weak.upgrade() && let Some(event) = results.get(row.index() as usize) {
                me.view.set(View::Day);
                me.show_saved_event(event);
            }
        });
        if count == 0 {
            self.body.append(&gtk::Label::builder().label("Nothing found.").css_classes(["dim"]).margin_top(20).build());
        } else {
            self.title.set_text(&format!("Search · {}{count} results", if count == 400 { "first " } else { "" }));
            self.body.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        }
    }
}

impl CalendarWin {
    pub(super) fn step(self: &Rc<Self>, dir: i64) {
        let a = self.anchor.get();
        self.anchor.set(match self.view.get() {
            View::Day => a + dir.days(),
            View::Week => a + dir.weeks(),
            View::Month => a + dir.months(),
            View::Year => a + dir.years(),
        });
        self.redraw();
    }
}
