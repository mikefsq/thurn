use super::*;

impl CalendarWin {
    pub(super) fn timeline(self: &Rc<Self>, days: Vec<Date>) {
        let first = days[0];
        let after = *days.last().unwrap() + 1.day();
        let occ = self.between(first, after);
        let today = self.today();
        // Match the header gutter and column widths to the time grid.
        let heads = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        heads.append(&gtk::Label::builder().width_request(GUTTER as i32).build());
        let head_days = gtk::Box::builder().homogeneous(true).hexpand(true).build();
        heads.append(&head_days);
        let allday = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        allday.add_css_class("allday");
        allday.append(&gtk::Label::builder().label("all-day").width_request(GUTTER as i32).xalign(1.0).margin_end(6).css_classes(["dim", "caption"]).build());
        let allday_days = gtk::Box::builder().homogeneous(true).hexpand(true).build();
        allday.append(&allday_days);
        for d in &days {
            let l = gtk::Label::builder().hexpand(true).build();
            let wd = d.strftime("%a").to_string();
            l.set_markup(&if *d == today {
                format!("{wd} <span background=\"#e5484d\" foreground=\"white\"><b> {} </b></span>", d.day())
            } else {
                format!("{wd} <b>{}</b>", d.day())
            });
            head_days.append(&l);
            let col = gtk::Box::new(gtk::Orientation::Vertical, 1);
            col.set_hexpand(true);
            col.set_size_request(-1, 20);
            for o in occ.iter().filter(|o| o.all_day && o.start.date() <= *d && o.end > self.midnight(*d)) {
                col.append(&self.chip(o));
            }
            self.drop_day(&col, *d);
            allday_days.append(&col);
        }
        self.body.append(&heads);
        self.body.append(&allday);
        self.body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        *self.days.borrow_mut() = days.clone();
        let area = gtk::DrawingArea::builder().content_height((24.0 * HOUR) as i32).hexpand(true).build();
        let timed: Vec<Occurrence> = occ.into_iter().filter(|o| !o.all_day).collect();
        let me = Rc::downgrade(self);
        area.set_draw_func(move |area, cr, w, _h| {
            let Some(me) = me.upgrade() else { return };
            me.draw_timeline(area, cr, w as f64, &timed);
        });
        let drag = gtk::GestureDrag::new();
        let me = Rc::downgrade(self);
        drag.connect_drag_begin(move |_, x, y| {
            if let Some(me) = me.upgrade() {
                me.drag_begin(x, y);
            }
        });
        let me = Rc::downgrade(self);
        drag.connect_drag_update(move |g, dx, dy| {
            if let (Some(me), Some((x, y))) = (me.upgrade(), g.start_point()) {
                me.drag_update(x, y, dx, dy);
            }
        });
        let me = Rc::downgrade(self);
        drag.connect_drag_end(move |g, dx, dy| {
            if let (Some(me), Some((x, y))) = (me.upgrade(), g.start_point()) {
                me.drag_end(x, y, dx, dy);
            }
        });
        area.add_controller(drag);
        let dbl = gtk::GestureClick::new();
        let me = Rc::downgrade(self);
        dbl.connect_pressed(move |_, n, x, y| {
            let Some(me) = me.upgrade() else { return };
            if n == 2 && me.hit(x, y).is_none() && x > GUTTER {
                let (day, mins) = me.slot(x, y);
                let d = me.days.borrow()[day];
                let at = d.to_datetime(Time::MIN) + SignedDuration::from_mins(mins / 30 * 30);
                let Some(a) = me.area.borrow().clone() else { return };
                me.new_event(at, at + me.default_len(), false, a.upcast_ref(), gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
            }
        });
        area.add_controller(dbl);
        let menu = gtk::GestureClick::new();
        menu.set_button(3);
        let me = Rc::downgrade(self);
        menu.connect_pressed(move |_, _, x, y| {
            let Some(me) = me.upgrade() else { return };
            let Some(a) = me.area.borrow().clone() else { return };
            match me.hit(x, y) {
                Some((_, o)) => me.event_menu(&o, a.upcast_ref(), x, y),
                None if x > GUTTER => {
                    let (day, mins) = me.slot(x, y);
                    let d = me.days.borrow()[day];
                    me.slot_menu(a.upcast_ref(), x, y, d.to_datetime(Time::MIN) + SignedDuration::from_mins(mins / 30 * 30));
                }
                None => {}
            }
        });
        area.add_controller(menu);
        let motion = gtk::EventControllerMotion::new();
        let me = Rc::downgrade(self);
        motion.connect_motion(move |m, x, y| {
            let Some(me) = me.upgrade() else { return };
            let cursor = match me.hit(x, y) {
                Some((r, o)) if !me.readonly(o.calendar) && y > r.1 + r.3 - 6.0 => "ns-resize",
                Some(_) => "default",
                None => "crosshair",
            };
            if let Some(w) = m.widget() {
                w.set_cursor_from_name(Some(cursor));
            }
        });
        area.add_controller(motion);
        *self.area.borrow_mut() = Some(area.clone());
        let scroll = gtk::ScrolledWindow::builder().child(&area).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
        no_scroll_to_focus(&scroll);
        self.body.append(&scroll);
        // Wait for layout before scrolling to working hours so the range is known.
        let adj = scroll.vadjustment();
        let start_hour = self.prefs.borrow().day_start.unwrap_or(8) as f64;
        area.add_tick_callback(move |_, _| {
            if adj.upper() > adj.page_size() && adj.page_size() > 0.0 {
                adj.set_value((start_hour - 0.5).max(0.0) * HOUR);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    pub(super) fn readonly(&self, calendar: i64) -> bool {
        self.calendar(calendar).is_none_or(|c| c.readonly)
    }

    pub(super) fn hit(&self, x: f64, y: f64) -> Option<((f64, f64, f64, f64), Occurrence)> {
        self.hits.borrow().iter().rev().find(|((rx, ry, rw, rh), _)| x >= *rx && x < rx + rw && y >= *ry && y < ry + rh).cloned()
    }

    /// Which day column and minute of the day (snapped) a point is.
    pub(super) fn slot(&self, x: f64, y: f64) -> (usize, i64) {
        let n = self.days.borrow().len().max(1);
        let w = self.area.borrow().as_ref().map(|a| a.width() as f64).unwrap_or(800.0);
        let colw = (w - GUTTER) / n as f64;
        let day = (((x - GUTTER) / colw).floor().max(0.0) as usize).min(n - 1);
        let mins = ((y / HOUR * 60.0) as i64).clamp(0, 24 * 60 - SNAP);
        (day, mins / SNAP * SNAP)
    }

    pub(super) fn drag_begin(&self, x: f64, y: f64) {
        self.ghost.set(None);
        *self.drag.borrow_mut() = match self.hit(x, y) {
            Some((_, o)) if self.readonly(o.calendar) => None,
            Some((r, o)) if y > r.1 + r.3 - 6.0 => Some(Drag::Resize { occ: o }),
            Some((_, o)) => {
                let (_, at) = self.slot(x, y);
                let start = wall_minutes(o.start, o.start.date());
                Some(Drag::Move { occ: o, grab: at - start })
            }
            None if x > GUTTER => {
                let (day, at) = self.slot(x, y);
                Some(Drag::Create { day, at })
            }
            None => None,
        };
    }

    pub(super) fn drag_update(&self, x: f64, y: f64, dx: f64, dy: f64) {
        if dx.abs() < 4.0 && dy.abs() < 4.0 {
            return;
        }
        let Some(d) = self.drag.borrow().clone() else { return };
        let (day, at) = self.slot(x + dx, y + dy);
        let days = self.days.borrow().clone();
        let g = match d {
            Drag::Move { occ, grab } => {
                let len = occ.end.datetime().duration_since(occ.start.datetime()).as_mins().max(SNAP);
                let start = ((at - grab).clamp(0, 24 * 60 - SNAP)) / SNAP * SNAP;
                Ghost { day, start, end: start + len }
            }
            Drag::Resize { occ } => {
                let d0 = occ.start.date();
                let col = days.iter().position(|x| *x == d0).unwrap_or(0);
                let start = wall_minutes(occ.start, d0);
                Ghost { day: col, start, end: (at + SNAP).max(start + SNAP) }
            }
            Drag::Create { day: d0, at: a0 } => {
                let (s, e) = if at >= a0 { (a0, at + SNAP) } else { (at, a0 + SNAP) };
                Ghost { day: d0, start: s, end: e }
            }
        };
        self.ghost.set(Some(g));
        if let Some(a) = self.area.borrow().as_ref() {
            a.queue_draw();
        }
    }

    pub(super) fn drag_end(self: &Rc<Self>, x: f64, y: f64, dx: f64, dy: f64) {
        let drag = self.drag.borrow_mut().take();
        let ghost = self.ghost.take();
        let Some(area) = self.area.borrow().clone() else { return };
        area.queue_draw();
        if dx.abs() < 4.0 && dy.abs() < 4.0 {
            if let Some(((rx, ry, rw, rh), o)) = self.hit(x, y) {
                self.open(&o, area.upcast_ref(), gtk::gdk::Rectangle::new(rx as i32, ry as i32, rw as i32, rh as i32));
            }
            return;
        }
        let (Some(drag), Some(g)) = (drag, ghost) else { return };
        let day = self.days.borrow()[g.day];
        let tz = self.tz.get();
        let at = |m: i64| cal::at_local(tz, day.to_datetime(Time::MIN) + SignedDuration::from_mins(m));
        let rect = {
            let colw = (area.width() as f64 - GUTTER) / self.days.borrow().len() as f64;
            gtk::gdk::Rectangle::new((GUTTER + g.day as f64 * colw) as i32, (g.start as f64 / 60.0 * HOUR) as i32, colw as i32, ((g.end - g.start) as f64 / 60.0 * HOUR) as i32)
        };
        match drag {
            Drag::Create { .. } => {
                let s = day.to_datetime(Time::MIN) + SignedDuration::from_mins(g.start);
                let e = day.to_datetime(Time::MIN) + SignedDuration::from_mins(g.end.max(g.start + 30));
                self.new_event(s, e, false, area.upcast_ref(), rect);
            }
            Drag::Move { occ, .. } => {
                if let (Some(start), Some(end)) = (at(g.start), at(g.end)) {
                    self.reschedule(&occ, start, end);
                }
            }
            Drag::Resize { occ } => {
                if let Some(end) = at(g.end) {
                    self.reschedule(&occ, occ.start, end);
                }
            }
        }
    }

    /// Ask which recurrence slots to update before committing a drag.
    pub(super) fn reschedule(self: &Rc<Self>, occ: &Occurrence, start: CalendarTime, end: CalendarTime) {
        if start == occ.start && end == occ.end {
            return;
        }
        let Some((obj, calendar, acct)) = self.target(occ) else { return };
        let Some(g) = self.gui() else { return };
        let paths = g.paths.clone();
        // Preserve the event's zone when translating the drop position into a time.
        let ez = occ.tzid.clone();
        let tzv = ez.as_deref().map(cal::zone).unwrap_or(self.tz.get());
        let (s_n, e_n) = if occ.all_day {
            (start.date().to_datetime(Time::MIN), last_day(end).max(start.date()).to_datetime(Time::MIN))
        } else {
            (start.in_zone(tzv).datetime(), end.in_zone(tzv).datetime())
        };
        let edit = Edit {
            summary: occ.summary.clone(),
            location: occ.location.clone(),
            description: occ.description.clone(),
            all_day: occ.all_day,
            start: s_n,
            end: e_n,
            repeat: Repeat::Keep,
            tz: ez.or_else(|| self.tz_name()),
            ..Default::default()
        };
        let name = occ.summary.clone();
        if !occ.recurring {
            let uid = occ.uid.clone();
            self.run("Saving", move || {
                thurn_core::send::block_on(cal::update(&acct, &paths, &calendar, &obj, &uid, &edit)).map(|_| format!("Moved {name}")).map_err(|e| format!("{e:#}"))
            });
            return;
        }
        let ask = gtk::AlertDialog::builder()
            .message(format!("{name} repeats."))
            .detail("Change only this time, this and the following times, or every time?")
            .buttons(["Cancel", "Only This Event", "This and Following", "All Events"])
            .cancel_button(0)
            .default_button(1)
            .build();
        let (w, occ2) = (Rc::downgrade(self), occ.clone());
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let Some(me) = w.upgrade() else { return };
            match r {
                Ok(1) => me.run("Saving", move || {
                    thurn_core::send::block_on(cal::update_one(&acct, &paths, &calendar, &obj, &occ2, &edit)).map(|_| format!("Moved {name} (this time)")).map_err(|e| format!("{e:#}"))
                }),
                Ok(2) => me.run("Saving", move || {
                    thurn_core::send::block_on(cal::update_following(&acct, &paths, &calendar, &obj, &occ2, &edit)).map(|_| format!("Moved {name} (from this time on)")).map_err(|e| format!("{e:#}"))
                }),
                Ok(3) => {
                    let wall = |t: CalendarTime| t.in_zone(tzv).datetime();
                    let delta = wall(start).duration_since(wall(occ2.start));
                    let duration = wall(end).duration_since(wall(start));
                    let len = (duration != wall(occ2.end).duration_since(wall(occ2.start))).then_some(duration);
                    let uid = occ2.uid.clone();
                    me.run("Saving", move || {
                        thurn_core::send::block_on(cal::shift_series(&acct, &paths, &calendar, &obj, &uid, delta, len)).map(|_| format!("Moved {name} (every time)")).map_err(|e| format!("{e:#}"))
                    })
                }
                _ => me.redraw(),
            }
        });
    }

    /// The zone name of the view (for new events), if a named one.
    pub(super) fn tz_name(&self) -> Option<String> {
        let z = self.tz.get();
        if z.is_local() { cal::local_zone().map(|z| z.name().to_string()) } else { Some(z.name().to_string()) }
    }

    /// Only return writable events that still exist in the cache.
    pub(super) fn target(&self, occ: &Occurrence) -> Option<(Object, Calendar, thurn_core::config::Account)> {
        let g = self.gui()?;
        let obj = self.objects.borrow().iter().find(|x| x.calendar == occ.calendar && x.url == occ.url).cloned()?;
        let c = self.calendar(occ.calendar)?;
        if c.readonly {
            return None;
        }
        let acct = g.cfg().pim_account(&c.account).ok()?;
        Some((obj, c, acct))
    }

    pub(super) fn draw_timeline(&self, area: &gtk::DrawingArea, cr: &gtk::cairo::Context, width: f64, timed: &[Occurrence]) {
        let days = self.days.borrow().clone();
        let fg = area.color();
        let (r, g, b) = (fg.red() as f64, fg.green() as f64, fg.blue() as f64);
        let colw = (width - GUTTER) / days.len() as f64;
        for (i, d) in days.iter().enumerate() {
            if days.len() > 1 && d.weekday().to_monday_one_offset() >= 6 {
                cr.set_source_rgba(r, g, b, 0.035);
                cr.rectangle(GUTTER + i as f64 * colw, 0.0, colw, 24.0 * HOUR);
                let _ = cr.fill();
            }
        }
        let (ws, we) = (self.prefs.borrow().day_start.unwrap_or(8).min(23) as f64, self.prefs.borrow().day_end.unwrap_or(18).min(24) as f64);
        cr.set_source_rgba(r, g, b, 0.05);
        cr.rectangle(GUTTER, 0.0, width - GUTTER, ws * HOUR);
        cr.rectangle(GUTTER, we * HOUR, width - GUTTER, (24.0 - we) * HOUR);
        let _ = cr.fill();
        cr.set_line_width(1.0);
        for h in 0..24 {
            let y = h as f64 * HOUR + 0.5;
            cr.set_source_rgba(r, g, b, 0.13);
            cr.move_to(GUTTER, y);
            cr.line_to(width, y);
            let _ = cr.stroke();
            cr.set_source_rgba(r, g, b, 0.05);
            cr.move_to(GUTTER, y + HOUR / 2.0);
            cr.line_to(width, y + HOUR / 2.0);
            let _ = cr.stroke();
            if h > 0 {
                cr.set_source_rgba(r, g, b, 0.55);
                let layout = area.create_pango_layout(None);
                let label = if TWELVE.with(Cell::get) {
                    Time::new(h as i8, 0, 0, 0).ok().map(|t| t.strftime("%-I %p").to_string()).unwrap_or_default()
                } else {
                    format!("{h:02}:00")
                };
                layout.set_markup(&format!("<small>{label}</small>"));
                let (_, lh) = layout.pixel_size();
                cr.move_to(6.0, y - lh as f64 / 2.0);
                pangocairo::functions::show_layout(cr, &layout);
            }
        }
        for i in 0..=days.len() {
            let x = GUTTER + i as f64 * colw + 0.5;
            cr.set_source_rgba(r, g, b, 0.13);
            cr.move_to(x, 0.0);
            cr.line_to(x, 24.0 * HOUR);
            let _ = cr.stroke();
        }
        let mut hits = vec![];
        for (i, d) in days.iter().enumerate() {
            let day0 = self.midnight(*d);
            let day1 = self.midnight(*d + 1.day());
            // Use separate lanes for overlapping events on the same day.
            let parts: Vec<&Occurrence> = timed.iter().filter(|o| o.start < day1 && (o.end > day0 || o.start >= day0)).collect();
            let spans: Vec<(i64, i64)> = parts.iter().map(|o| (wall_minutes(o.start.max(day0), *d), wall_minutes(o.end.min(day1), *d))).collect();
            for (k, start, end, lane, lanes) in day_layout(&spans) {
                let o = parts[k];
                let (y0, y1) = (start as f64 / 60.0 * HOUR, end as f64 / 60.0 * HOUR);
                let lw = colw / lanes as f64;
                let x = GUTTER + i as f64 * colw + lane as f64 * lw + 1.5;
                let (y, w, h) = (y0 + 1.0, lw - 3.0, y1 - y0 - 2.0);
                let c = self.colour_of(o.calendar);
                let dim = if self.drag_is(o) { 0.35 } else { 1.0 };
                rounded(cr, x, y, w, h, 4.0);
                cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 0.25 * dim);
                let _ = cr.fill();
                cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 0.95 * dim);
                cr.rectangle(x, y, 3.0, h);
                let _ = cr.fill();
                let _ = cr.save();
                cr.rectangle(x + 5.0, y, w - 7.0, h);
                cr.clip();
                cr.set_source_rgba(r, g, b, 0.95 * dim);
                let layout = area.create_pango_layout(None);
                let title = glib::markup_escape_text(&o.summary);
                if h < 30.0 {
                    layout.set_markup(&format!("<small><b>{title}</b> {}</small>", o.start.strftime(hm())));
                } else {
                    let line3 = if o.location.is_empty() { String::new() } else { format!("\n<small>{}</small>", glib::markup_escape_text(&o.location)) };
                    layout.set_markup(&format!("<small><b>{title}</b></small>\n<small>{}</small>{line3}", o.start.strftime(hm())));
                }
                layout.set_width(((w - 9.0) * gtk::pango::SCALE as f64) as i32);
                layout.set_wrap(gtk::pango::WrapMode::WordChar);
                cr.move_to(x + 7.0, y + 2.0);
                pangocairo::functions::show_layout(cr, &layout);
                let _ = cr.restore();
                hits.push(((x, y, w, h), o.clone()));
            }
        }
        *self.hits.borrow_mut() = hits;
        if let Some(gh) = self.ghost.get() {
            let x = GUTTER + gh.day as f64 * colw + 1.5;
            let y = gh.start as f64 / 60.0 * HOUR + 1.0;
            let h = ((gh.end - gh.start) as f64 / 60.0 * HOUR - 2.0).max(10.0);
            let c = match self.drag.borrow().as_ref() {
                Some(Drag::Move { occ, .. }) | Some(Drag::Resize { occ }) => self.colour_of(occ.calendar),
                _ => self.cals.borrow().iter().find(|c| !c.readonly).map(rgba_of).unwrap_or(gtk::gdk::RGBA::BLUE),
            };
            rounded(cr, x, y, colw - 3.0, h, 4.0);
            cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 0.45);
            let _ = cr.fill_preserve();
            cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 1.0);
            cr.set_line_width(1.5);
            let _ = cr.stroke();
            cr.set_source_rgba(r, g, b, 1.0);
            let layout = area.create_pango_layout(None);
            let hm = |m: i64| format!("{:02}:{:02}", m / 60, m % 60);
            layout.set_markup(&format!("<small><b>{} – {}</b></small>", hm(gh.start), hm(gh.end.min(24 * 60))));
            cr.move_to(x + 7.0, y + 2.0);
            pangocairo::functions::show_layout(cr, &layout);
        }
        let now = self.tz.get().now();
        if let Some(i) = days.iter().position(|d| *d == now.date()) {
            let time = now.datetime();
            let y = (time.hour() as f64 + time.minute() as f64 / 60.0) * HOUR;
            cr.set_source_rgba(0.9, 0.28, 0.3, 1.0);
            cr.set_line_width(1.5);
            cr.move_to(GUTTER, y);
            cr.line_to(width, y);
            let _ = cr.stroke();
            cr.arc(GUTTER + i as f64 * colw, y, 4.0, 0.0, 2.0 * std::f64::consts::PI);
            let _ = cr.fill();
            let layout = area.create_pango_layout(None);
            layout.set_markup(&format!("<small><b>{}</b></small>", now.strftime(hm())));
            let (_, lh) = layout.pixel_size();
            cr.move_to(6.0, y - lh as f64 / 2.0);
            pangocairo::functions::show_layout(cr, &layout);
        }
    }

    pub(super) fn drag_is(&self, o: &Occurrence) -> bool {
        self.ghost.get().is_some()
            && matches!(self.drag.borrow().as_ref(), Some(Drag::Move { occ, .. }) | Some(Drag::Resize { occ }) if occ.url == o.url && occ.start == o.start)
    }
}

pub(super) fn rounded(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    use std::f64::consts::PI;
    let r = r.min(h / 2.0).min(w / 2.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * PI / 2.0);
    cr.close_path();
}

pub(super) fn last_day(exclusive_end: CalendarTime) -> Date {
    let end = exclusive_end.date();
    end.yesterday().unwrap_or(end)
}

pub(super) fn wall_minutes(at: CalendarTime, day: Date) -> i64 {
    at.datetime().duration_since(day.to_datetime(Time::MIN)).as_mins()
}

/// Assign overlapping timed events to lanes using minutes since midnight.
pub(super) fn day_layout(spans: &[(i64, i64)]) -> Vec<(usize, i64, i64, usize, usize)> {
    let mut out: Vec<(usize, i64, i64, usize, usize)> = spans
        .iter()
        .enumerate()
        .map(|(k, &(s, e))| {
            let s = s.clamp(0, 24 * 60 - MIN_EVENT_MINUTES);
            (k, s, e.max(s + MIN_EVENT_MINUTES), 0, 1)
        })
        .collect();
    out.sort_by_key(|p| (p.1, std::cmp::Reverse(p.2)));
    // Use the same column width for all events in a group of overlapping times.
    let mut lanes: Vec<i64> = vec![];
    let (mut group_start, mut group_end) = (0, i64::MIN);
    for k in 0..out.len() {
        let (s, e) = (out[k].1, out[k].2);
        if s >= group_end {
            let n = lanes.len();
            out[group_start..k].iter_mut().for_each(|p| p.4 = n);
            lanes.clear();
            group_start = k;
        }
        let lane = lanes.iter().position(|free| *free <= s).unwrap_or_else(|| {
            lanes.push(0);
            lanes.len() - 1
        });
        lanes[lane] = e;
        out[k].3 = lane;
        group_end = group_end.max(e);
    }
    let n = lanes.len().max(1);
    out[group_start..].iter_mut().for_each(|p| p.4 = n);
    out
}
