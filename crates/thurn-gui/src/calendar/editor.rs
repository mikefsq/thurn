use super::*;

pub(super) type AfterSave = Option<Box<dyn FnOnce(&Rc<CalendarWin>)>>;

pub(super) struct EventGuard {
    changed: Box<dyn Fn() -> bool>,
    save: Rc<dyn Fn(AfterSave)>,
}

impl CalendarWin {
    pub(crate) fn has_event_edits(&self) -> bool {
        self.editor.is_visible() && (self.editor.child().is_some_and(|w| !w.is_sensitive())
            || self.guard.borrow().as_ref().is_some_and(|guard| (guard.changed)()))
    }

    pub(crate) fn leave_editor(self: &Rc<Self>, next: impl FnOnce(&Rc<Self>) + 'static) {
        if self.editor.child().is_some_and(|w| !w.is_sensitive()) {
            return self.status.set_text("Wait for the calendar change to finish.");
        }
        if !self.has_event_edits() {
            dismiss_editor(&self.editor);
            return next(self);
        }
        let weak = Rc::downgrade(self);
        let original = self.editor.child();
        crate::dialogs::unsaved(&self.window, "this event", move |save| {
            let Some(me) = weak.upgrade() else { return };
            if me.editor.child() != original { return; }
            let Some(save) = save else {
                if let Some(g) = me.gui() { g.restart_requested.set(false); }
                return;
            };
            if save {
                let action = me.guard.borrow().as_ref().map(|g| g.save.clone());
                if let Some(action) = action { action(Some(Box::new(next))); }
            } else {
                dismiss_editor(&me.editor);
                next(&me);
            }
        });
    }
}

pub(super) struct EditorCalendars {
    pub(super) which: gtk::DropDown,
    pub(super) original: Option<i64>,
    pub(super) ids: RefCell<Vec<(i64, cal::TaskListId)>>,
}

impl EditorCalendars {
    pub(super) fn selected(&self) -> Option<i64> {
        self.selection().map(|(id, _)| id)
    }

    fn selection(&self) -> Option<(i64, cal::TaskListId)> {
        self.ids.borrow().get(self.which.selected() as usize).copied()
    }

    pub(super) fn update(&self, g: &Gui, calendars: &[Calendar], preferred: Option<i64>) {
        let choices: Vec<_> = calendars.iter().filter(|c| Some(c.id) == self.original || (c.can_add() && c.has_events())).collect();
        let ids: Vec<_> = choices.iter().map(|c| (c.id, c.task_list_id())).collect();
        if ids == *self.ids.borrow() { return; }
        let previous = self.selection();
        let selected = ids.iter().position(|i| Some(i.0) == preferred && previous.is_none_or(|old| old == *i))
            .map_or(gtk::INVALID_LIST_POSITION, |i| i as u32);
        let names: Vec<_> = choices.iter().map(|c| if c.is_subscription() { c.name.clone() } else { format!("{} ({})", c.display_label(), g.account_label(&c.account)) }).collect();
        self.which.set_model(Some(&gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>())));
        self.which.set_selected(selected);
        *self.ids.borrow_mut() = ids;
    }
}

/// The alert choices: (label, minutes before the start).
pub(super) const ALERTS: [(&str, Option<i64>); 10] = [
    ("None", None),
    ("At time of event", Some(0)),
    ("5 minutes before", Some(5)),
    ("10 minutes before", Some(10)),
    ("15 minutes before", Some(15)),
    ("30 minutes before", Some(30)),
    ("1 hour before", Some(60)),
    ("2 hours before", Some(120)),
    ("1 day before", Some(1440)),
    ("2 days before", Some(2880)),
];

fn event_zone(dd: &gtk::DropDown) -> Tz {
    dd.selected_item().and_downcast::<gtk::StringObject>().map(|o| cal::zone(&o.string())).unwrap_or(Tz::LOCAL)
}

/// A time field: type a time, or pick one (every 15 minutes) from its menu.
pub(crate) fn time_field(t: Time) -> gtk::Entry {
    let e = gtk::Entry::builder().text(t.strftime(hm()).to_string()).width_chars(8).max_width_chars(8).build();
    e.set_icon_from_icon_name(gtk::EntryIconPosition::Secondary, Some("pan-down-symbolic"));
    e.set_icon_tooltip_text(gtk::EntryIconPosition::Secondary, Some("Select a time"));
    // Normalize typed times when focus leaves the field.
    let focus = gtk::EventControllerFocus::new();
    focus.connect_leave(|c| {
        if let Some(e2) = c.widget().and_downcast::<gtk::Entry>() && let Some(v) = parse_time(&e2.text()) {
            e2.set_text(&v.strftime(hm()).to_string());
        }
    });
    e.add_controller(focus);
    e.connect_icon_press(|e, _| {
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        let now = parse_time(&e.text());
        let mut current = None;
        for q in 0..96 {
            let v = Time::new(q / 4, (q % 4) * 15, 0, 0).unwrap();
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&gtk::Label::builder().label(v.strftime(hm()).to_string()).xalign(0.0).margin_start(8).margin_end(8).build()));
            row.set_widget_name(&v.strftime(hm()).to_string());
            list.append(&row);
            if now.is_some_and(|n| n >= v) {
                current = Some(row);
            }
        }
        let scroll = gtk::ScrolledWindow::builder().child(&list).min_content_height(240).hscrollbar_policy(gtk::PolicyType::Never).build();
        let pop = gtk::Popover::builder().child(&scroll).build();
        let (at, rect) = anchor(e.upcast_ref(), gtk::gdk::Rectangle::new(0, 0, e.width(), e.height()));
        crate::dialogs::attach_popover(&pop, &at, Some(&rect));
        let (e2, p2) = (e.downgrade(), pop.downgrade());
        list.connect_row_activated(move |_, row| {
            // Use the same clock format as the visible row.
            if let (Some(e2), Some(v)) = (e2.upgrade(), parse_time(&row.widget_name())) {
                e2.set_text(&v.strftime(hm()).to_string());
            }
            if let Some(p) = p2.upgrade() { p.popdown(); }
        });
        pop.popup();
        if let Some(r) = current {
            list.select_row(Some(&r));
            let r2 = r.clone();
            glib::idle_add_local_once(move || {
                r2.grab_focus();
            });
        }
    });
    e
}

/// Anchor the popover to a plain container so clicks inside it cannot reactivate a button or
/// focus a field.
pub(crate) fn anchor(at: &gtk::Widget, rect: gtk::gdk::Rectangle) -> (gtk::Widget, gtk::gdk::Rectangle) {
    let (mut at, mut rect) = (at.clone(), rect);
    while (at.is::<gtk::Button>() || at.is::<gtk::Entry>() || at.is::<gtk::Text>() || at.is::<gtk::MenuButton>())
        && let Some(p) = at.parent()
    {
        if let Some(pt) = at.compute_point(&p, &gtk::graphene::Point::new(rect.x() as f32, rect.y() as f32)) {
            rect = gtk::gdk::Rectangle::new(pt.x() as i32, pt.y() as i32, rect.width(), rect.height());
        }
        at = p;
    }
    (at, rect)
}

/// Disable focus scrolling so opening a popover preserves the day view's position.
pub(super) fn no_scroll_to_focus(scroll: &gtk::ScrolledWindow) {
    if let Some(v) = scroll.child().and_downcast::<gtk::Viewport>() {
        v.set_scroll_to_focus(false);
    }
}

/// A drop-down of every time zone, searchable by typing.
pub(super) fn zone_menu(first: Option<&str>) -> (gtk::DropDown, Vec<String>) {
    let mut names: Vec<String> = vec![];
    if let Some(f) = first {
        names.push(f.to_string());
    }
    names.extend(cal::zone_names().into_iter().map(str::to_string));
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let model = gtk::StringList::new(&refs);
    let expr = gtk::PropertyExpression::new(gtk::StringObject::static_type(), None::<gtk::Expression>, "string");
    let d = gtk::DropDown::new(Some(model), Some(expr));
    d.set_enable_search(true);
    d.set_search_match_mode(gtk::StringFilterMatchMode::Substring);
    (d, names)
}

impl CalendarWin {
    pub(super) fn new_event(self: &Rc<Self>, start: DateTime, end: DateTime, all_day: bool, at: &gtk::Widget, rect: gtk::gdk::Rectangle) {
        if !self.cals.borrow().iter().any(|c| c.can_add() && c.has_events()) {
            gtk::AlertDialog::builder().message("No calendar to add to").detail("Choose + Calendar and select On this computer, or enable a calendar account.").build().show(Some(&self.window));
            return;
        }
        let alert = self.prefs.borrow().default_alert.map(Alert::Before).unwrap_or(Alert::None);
        let e = Edit { summary: String::new(), location: String::new(), description: String::new(), all_day, start, end, repeat: Repeat::Never, tz: self.tz_name(), alert, busy: Some(true), private: Some(false), url: Some(String::new()), ..Default::default() };
        self.inspector(None, e, at, rect);
    }

    pub(super) fn open(self: &Rc<Self>, o: &Occurrence, at: &gtk::Widget, rect: gtk::gdk::Rectangle) {
        let Some(obj) = self.objects.borrow().iter().find(|x| x.calendar == o.calendar && x.url == o.url).cloned() else { return };
        // Show the event's own local time alongside the editor's zone selector.
        let tzv = o.tzid.as_deref().map(cal::zone).unwrap_or(self.tz.get());
        let (s, e) = (o.start.in_zone(tzv), o.end.in_zone(tzv));
        let end = if o.all_day { last_day(e).to_datetime(Time::MIN) } else { e.datetime() };
        let edit = Edit {
            summary: o.summary.clone(),
            location: o.location.clone(),
            description: o.description.clone(),
            all_day: o.all_day,
            start: s.datetime(),
            end,
            repeat: if o.recurring && o.rrule.is_none() { Repeat::Keep } else { Repeat::of(o.rrule.as_deref()) },
            tz: o.tzid.clone().or_else(|| self.tz_name()),
            alert: o.alert.map(Alert::Before).unwrap_or(Alert::None),
            url: Some(o.link.clone()),
            busy: Some(o.busy),
            private: Some(o.private),
            ..Default::default()
        };
        self.inspector(Some((obj, o.clone())), edit, at, rect);
    }
}

fn selected_repeat(index: u32, custom: &Option<String>) -> Repeat {
    match index {
        1 => Repeat::Daily,
        2 => Repeat::Weekly,
        3 => Repeat::Monthly,
        4 => Repeat::Yearly,
        5 => custom.clone().map(Repeat::Custom).unwrap_or(Repeat::Keep),
        _ => Repeat::Never,
    }
}

struct Participants {
    invitees: gtk::Entry,
    from: gtk::DropDown,
    identities: Vec<(String, Addr)>,
    invited_me: bool,
    had_people: bool,
}

struct EditorActions<'a> {
    calendar: &'a Rc<CalendarWin>,
    gui: &'a Rc<Gui>,
    existing: Option<(Object, Occurrence)>,
    people: Participants,
}

impl CalendarWin {
    /// An absent event opens the editor in creation mode.
    pub(super) fn inspector(self: &Rc<Self>, existing: Option<(Object, Occurrence)>, e: Edit, at: &gtk::Widget, rect: gtk::gdk::Rectangle) {
        let Some(g) = self.gui() else { return };
        if self.has_event_edits() {
            let at = at.clone();
            return self.leave_editor(move |me| me.inspector(existing, e, &at, rect));
        }
        let current = existing.as_ref().and_then(|(_, o)| self.calendar(o.calendar));
        let readonly = existing.is_some() && current.as_ref().is_none_or(|c| !c.can_update());
        let is_new = existing.is_none();
        let panel = &self.editor;
        dismiss_editor(panel);
        let x = at.compute_point(&self.window, &gtk::graphene::Point::new(rect.x() as f32, rect.y() as f32))
            .map(|point| point.x()).unwrap_or_default();
        panel.set_halign(if x < self.window.width() as f32 / 2.0 { gtk::Align::End } else { gtk::Align::Start });
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        b.set_margin_start(10);
        b.set_margin_end(10);
        b.set_margin_top(8);
        b.set_margin_bottom(8);
        // Keep the same editor open when adding guests or expanding details.
        let compact = 420.min((self.window.width() - 48).max(320));
        let meeting = 600.min((self.window.width() - 48).max(compact));
        b.set_width_request(compact);
        let title = gtk::Entry::builder().text(&e.summary).placeholder_text("New Event").css_classes(["title"]).build();
        let location = gtk::Entry::builder().text(&e.location).placeholder_text("Add Location").build();
        b.append(&title);
        b.append(&location);
        b.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        if let Some((obj, _)) = &existing {
            self.duplicate_notice(&g, &b, obj);
        }
        if let Some((_, occurrence)) = &existing {
            links_section(&b, &g, occurrence);
        }
        let grid = gtk::Grid::builder().row_spacing(8).column_spacing(12).build();
        let all_day = gtk::CheckButton::new();
        all_day.set_active(e.all_day);
        let (sd, st) = date_time(e.start);
        let (ed, et) = date_time(e.end);
        let start_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        start_row.append(&sd.0);
        start_row.append(&st);
        let end_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        end_row.append(&ed.0);
        end_row.append(&et);
        let (zone_dd, zone_names) = zone_menu(Some("Local"));
        if let Some(z) = &e.tz
            && let Some(i) = zone_names.iter().position(|n| n == cal::zone(z).name())
        {
            zone_dd.set_selected(i as u32);
        }
        let repeat = gtk::DropDown::from_strings(&["None", "Every Day", "Every Week", "Every Month", "Every Year", "Custom…"]);
        let rule: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(match &e.repeat {
            Repeat::Custom(r) => Some(r.clone()),
            _ => None,
        }));
        repeat.set_selected(match &e.repeat {
            Repeat::Never => 0,
            Repeat::Daily => 1,
            Repeat::Weekly => 2,
            Repeat::Monthly => 3,
            Repeat::Yearly => 4,
            Repeat::Keep | Repeat::Custom(_) => 5,
        });
        let rule_l = gtk::Label::builder().xalign(0.0).wrap(true).max_width_chars(46).css_classes(["dim", "caption"]).build();
        let master_start = existing.as_ref().and_then(|(obj, occ)| {
            let master = obj.ical.master(Some(&occ.uid))?;
            let stamp = Timestamp::from_second(cal::when_of(master.get("DTSTART")?)?).ok()?;
            let zone = if occ.all_day { Tz::UTC } else { occ.tzid.as_deref().map(cal::zone).unwrap_or(Tz::LOCAL) };
            Some(zone.display(stamp).datetime())
        });
        let preview = {
            let (dd, date, time, zone, ad) = (repeat.downgrade(), sd.1.downgrade(), st.downgrade(), zone_dd.downgrade(), all_day.downgrade());
            let (l, rule, original, start) = (rule_l.clone(), rule.clone(), e.repeat.clone(), e.start);
            move || {
                let (Some(dd), Some(date), Some(time), Some(zone), Some(ad)) =
                    (dd.upgrade(), date.upgrade(), time.upgrade(), zone.upgrade(), ad.upgrade()) else { return };
                let pattern = selected_repeat(dd.selected(), &rule.borrow());
                l.set_visible(pattern != Repeat::Never);
                let Some(value) = pattern.rule() else {
                    l.set_text("Uses the existing series dates.");
                    return;
                };
                let zone = if ad.is_active() { Tz::UTC } else { event_zone(&zone) };
                let description = dialogs::pattern_description(&value, zone);
                let dates = selected_date(&date.date()).and_then(|date| {
                    let from = date.to_datetime(if ad.is_active() { Time::MIN } else { parse_time(&time.text())? });
                    let first = if original == pattern && start == from { master_start.unwrap_or(from) } else { from };
                    cal::preview_rule(&value, first, from, zone)
                });
                let fmt = if ad.is_active() { "%-d %b %Y".to_string() } else { format!("%-d %b %Y {}", hm()) };
                let zone = if ad.is_active() { "All day" } else { zone.name() };
                let dates = match dates {
                    Some(v) if !v.is_empty() => v.iter().map(|d| d.strftime(&fmt).to_string()).collect::<Vec<_>>().join(" · "),
                    Some(_) => "No dates in the next 20 years".into(),
                    None => "Preview unavailable".into(),
                };
                l.set_text(&format!("{description} · {zone}\nPattern from this date · {dates}"));
                l.set_tooltip_text(Some("Regular dates only. Individual changes and skipped dates appear in the calendar."));
            }
        };
        preview();
        let refresh = preview.clone();
        sd.1.connect_day_selected(move |_| refresh());
        let refresh = preview.clone();
        st.connect_changed(move |_| refresh());
        let refresh = preview.clone();
        all_day.connect_toggled(move |_| refresh());
        let refresh = preview.clone();
        zone_dd.connect_selected_notify(move |_| refresh());
        let repeat_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        repeat.set_hexpand(true);
        repeat_row.append(&repeat);
        let edit_rule = gtk::Button::with_label("Edit…");
        edit_rule.set_tooltip_text(Some("Edit custom repeat"));
        edit_rule.set_visible(repeat.selected() == 5);
        repeat_row.append(&edit_rule);
        {
            let (ad, zone) = (all_day.clone(), zone_dd.clone());
            let (w, r2, prev, sdc) = (Rc::downgrade(self), rule.clone(), Rc::new(Cell::new(repeat.selected())), sd.1.clone());
            let (previous, refresh) = (prev.clone(), preview.clone());
            let open = move |dd: &gtk::DropDown| {
                let Some(me) = w.upgrade() else { return };
                let start = selected_date(&sdc.date()).unwrap_or_else(|| me.today());
                let (r3, refresh, dd2, prev2) = (r2.clone(), refresh.clone(), dd.clone(), previous.clone());
                let current = r2.borrow().clone();
                me.repeat_dialog(start, (!ad.is_active()).then(|| event_zone(&zone)), current.as_deref(), move |chosen| match chosen {
                    Some(r) => {
                        *r3.borrow_mut() = Some(r);
                        prev2.set(5);
                        refresh();
                    }
                    None => dd2.set_selected(prev2.get()),
                });
            };
            let dd = repeat.downgrade();
            let edit = open.clone();
            edit_rule.connect_clicked(move |_| if let Some(dd) = dd.upgrade() { edit(&dd); });
            repeat.connect_selected_notify(move |dd| {
                edit_rule.set_visible(dd.selected() == 5);
                if dd.selected() == 5 {
                    open(dd);
                } else {
                    prev.set(dd.selected());
                    preview();
                }
            });
        }
        let mut alert_opts: Vec<(String, Option<i64>)> = ALERTS.iter().map(|(l, m)| (l.to_string(), *m)).collect();
        if let Alert::Before(m) = e.alert
            && !alert_opts.iter().any(|(_, x)| *x == Some(m))
        {
            alert_opts.push((format!("{m} minutes before"), Some(m)));
        }
        let alert_refs: Vec<&str> = alert_opts.iter().map(|(l, _)| l.as_str()).collect();
        let alert_dd = gtk::DropDown::from_strings(&alert_refs);
        let want = match e.alert {
            Alert::Before(m) => Some(m),
            _ => None,
        };
        alert_dd.set_selected(alert_opts.iter().position(|(_, m)| *m == want).unwrap_or(0) as u32);
        let initial_alert = existing.as_ref().map(|_| alert_dd.selected());
        let show_as = gtk::DropDown::from_strings(&["Busy", "Free"]);
        show_as.set_selected(if e.busy == Some(false) { 1 } else { 0 });
        let private = gtk::CheckButton::with_label("Private");
        private.set_active(e.private == Some(true));
        let flags = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        flags.append(&show_as);
        flags.append(&private);
        let url = gtk::Entry::builder().text(e.url.as_deref().unwrap_or("")).placeholder_text("Add URL").build();
        url.set_tooltip_text(Some("Event URL"));
        let existing_files: Vec<(String, String)> = existing.as_ref().map(|(_, o)| o.attachments.clone()).unwrap_or_default();
        let pending: Rc<RefCell<Vec<NewFile>>> = Rc::default();
        #[cfg(test)]
        LIVE_PENDING.replace(Rc::downgrade(&pending));
        let dropped: Rc<RefCell<Vec<String>>> = Rc::default();
        let files_l = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(24).css_classes(["dim"]).build();
        let show_files = {
            let (l, ex, pe, dr) = (files_l.clone(), existing_files.clone(), pending.clone(), dropped.clone());
            move || {
                let names: Vec<String> = ex.iter().map(|(n, _)| n.clone()).filter(|n| !dr.borrow().contains(n)).chain(pe.borrow().iter().map(|(n, _, _)| n.clone())).collect();
                l.set_text(&if names.is_empty() { "None".to_string() } else { names.join(", ") });
                let links: Vec<String> = ex.iter().filter(|(_, u)| u != "inline").map(|(n, u)| format!("{n}: {u}")).collect();
                l.set_tooltip_text(Some(&if links.is_empty() { names.join("\n") } else { links.join("\n") }));
            }
        };
        show_files();
        let attach_b = gtk::Button::with_label("Attach…");
        let clear_b = gtk::Button::from_icon_name("edit-clear-symbolic");
        clear_b.set_tooltip_text(Some("Remove all attachments"));
        let files_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        files_row.append(&files_l);
        files_row.append(&attach_b);
        files_row.append(&clear_b);
        {
            let (w, pe, sf) = (Rc::downgrade(self), pending.clone(), Rc::new(show_files.clone()));
            attach_b.connect_clicked(move |_| {
                let Some(me) = w.upgrade() else { return };
                let (pe2, sf2) = (pe.clone(), sf.clone());
                gtk::FileDialog::builder().title("Attach to the Event").modal(true).build().open_multiple(Some(&me.window), gio::Cancellable::NONE, move |r| {
                    let Ok(files) = r else { return };
                    for i in 0..files.n_items() {
                        let Some(f) = files.item(i).and_downcast::<gio::File>() else { continue };
                        let Some(path) = f.path() else { continue };
                        let Ok(data) = std::fs::read(&path) else { continue };
                        if data.len() > 5 << 20 {
                            continue;  // Limit attachment size before submitting to calendar servers.
                        }
                        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
                        let (ctype, _) = gio::content_type_guess(Some(&path), Some(&data[..]));
                        let ctype = gio::content_type_get_mime_type(&ctype).map(|m| m.to_string()).unwrap_or_else(|| "application/octet-stream".into());
                        pe2.borrow_mut().push((name, ctype, data));
                    }
                    sf2();
                });
            });
            let (pe, dr, ex, sf) = (pending.clone(), dropped.clone(), existing_files.clone(), Rc::new(show_files));
            clear_b.connect_clicked(move |_| {
                pe.borrow_mut().clear();
                *dr.borrow_mut() = ex.iter().map(|(n, _)| n.clone()).collect();
                sf();
            });
        }
        let which = gtk::DropDown::from_strings(&[]);
        let original = existing.as_ref().map(|(_, o)| o.calendar);
        let picker = Rc::new(EditorCalendars { which: which.clone(), original, ids: RefCell::default() });
        let cals = self.cals.borrow();
        let preferred = original.or_else(|| match cal::CollectionKind::Events.destination(&g.cfg(), &cals) {
            Ok(c) => Some(c.id),
            Err(e) => { self.status.set_text(&e.to_string()); None }
        });
        picker.update(&g, &cals, preferred);
        drop(cals);
        *self.editor_calendars.borrow_mut() = Some(picker.clone());
        which.set_tooltip_text(Some("Move the event to another calendar, including all occurrences"));
        let mut rows: Vec<(&str, gtk::Widget)> = vec![("all-day", all_day.clone().upcast()), ("starts", start_row.upcast()), ("ends", end_row.upcast())];
        zone_dd.set_tooltip_text(Some("Time zone for this event"));
        rows.push(("calendar", which.clone().upcast()));
        rows.push(("time zone", zone_dd.clone().upcast()));
        rows.push(("repeat", repeat_row.upcast()));
        let extra = gtk::Grid::builder().row_spacing(8).column_spacing(12).build();
        let primary = rows.len();
        rows.push(("alert", alert_dd.clone().upcast()));
        rows.push(("show as", flags.upcast()));
        rows.push(("URL", url.clone().upcast()));
        if let Some((_, o)) = &existing && !o.exchange_files.is_empty() {
            let files = gtk::Box::new(gtk::Orientation::Vertical, 3);
            let list = gtk::Box::new(gtk::Orientation::Vertical, 3);
            files.append(&list);
            if let Some(cal) = self.calendar(o.calendar).filter(graph_calendar::is_graph)
                && !o.exchange_event_id.is_empty() {
                self.exchange_attachment_list(&list, cal.account, o);
            } else {
                list.append(&gtk::Label::builder().label(&o.exchange_files).wrap(true).selectable(true).xalign(0.0).build());
            }
            if o.outlook_url.starts_with("https://") {
                files.append(&link_button(&g, "View attachments in Outlook", &o.outlook_url));
            }
            b.append(&gtk::Label::builder().label("Event attachments · Download on demand").xalign(0.0).build());
            b.append(&files);
        } else {
            rows.push(("files", files_row.upcast()));
        }
        for (i, (l, w)) in rows.iter().enumerate() {
            let (grid, i) = if i < primary { (&grid, i) } else { (&extra, i - primary) };
            w.set_hexpand(true);
            grid.attach(&crate::adaptive::caption(l, w), 0, i as i32, 1, 1);
            grid.attach(w, 1, i as i32, 1, 1);
        }
        b.append(&grid);
        b.append(&rule_l);
        let master = existing.as_ref().and_then(|(o, occ)| o.ical.children_named("VEVENT").find(|v| v.text("UID") == occ.uid && v.get("RECURRENCE-ID").is_none()).cloned());
        // A modified occurrence can have responses independent of its series.
        let this_time = existing.as_ref().and_then(|(o, occ)| {
            let k = occ.instance?;
            o.ical.children_named("VEVENT").find(|v| v.text("UID") == occ.uid && v.get("RECURRENCE-ID").and_then(cal::when_of).is_some_and(|w| w == k)).cloned()
        });
        let (organizer, mut attendees) = this_time.as_ref().or(master.as_ref()).map(invite::people).unwrap_or_default();
        if attendees.is_empty() && this_time.is_some() && let Some(m) = &master {
            attendees = invite::people(m).1;
        }
        let organizer = organizer.or_else(|| master.as_ref().and_then(|m| invite::people(m).0));
        let invited_me = organizer.as_ref().is_some_and(|o| !g.cfg().accounts.iter().any(|a| a.is_me(&o.email)));
        let ids = identities(&g.cfg());
        let people_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let invitees = gtk::Entry::builder().placeholder_text("Add Invitees (addresses, comma separated)").build();
        // Show suggestions in a separate popup to keep the editor's dimensions stable.
        let completion = crate::complete::AddressCompletion::new(&g);
        completion.attach(&invitees);
        let id_labels: Vec<String> = ids.iter().map(|(a, x)| format!("{x} ({})", g.account_label(a))).collect();
        let id_refs: Vec<&str> = id_labels.iter().map(String::as_str).collect();
        let from_dd = gtk::DropDown::from_strings(&id_refs);
        let people = Participants { invitees, from: from_dd, identities: ids, invited_me, had_people: !attendees.is_empty() };
        if invited_me && !is_new {
            let cancelled = this_time.iter().chain(master.iter()).any(|e| e.text("STATUS").eq_ignore_ascii_case("CANCELLED"));
            self.rsvp_section(&people_box, &existing, master.as_ref(), organizer.as_ref().unwrap(), &attendees, cancelled);
        } else {
            let org_email = organizer.as_ref().map(|o| o.email.as_str()).unwrap_or_default();
            self.invitees_section(&people_box, picker.selected(), org_email, &attendees, &people);
            if attendees.is_empty() && organizer.is_none() {
                let add = gtk::Button::builder().label("Add Guests").halign(gtk::Align::Start).build();
                add.set_visible(!readonly);
                b.append(&add);
                people_box.set_visible(false);
                let (section, field, container) = (people_box.clone(), people.invitees.clone(), b.downgrade());
                add.connect_clicked(move |button| {
                    button.set_visible(false);
                    section.set_visible(true);
                    if let Some(b) = container.upgrade() { b.set_width_request(meeting); }
                    field.grab_focus();
                });
                #[cfg(feature = "dev-shots")]
                if std::env::var_os("THURN_SHOT_INVITEE").is_some() { add.emit_clicked(); }
            }
        }
        if people_box.get_visible() { b.set_width_request(meeting); }
        b.append(&people_box);
        let advanced = gtk::Expander::builder().label("More Options").child(&extra)
            .expanded(!existing_files.is_empty() || !url.text().is_empty() || private.is_active() || e.busy == Some(false)).build();
        b.append(&advanced);
        let notes = gtk::TextView::builder().wrap_mode(gtk::WrapMode::WordChar).top_margin(4).left_margin(6).right_margin(6).build();
        notes.buffer().set_text(&e.description);
        let details = gtk::ScrolledWindow::builder().child(&notes).min_content_height(80).has_frame(true).build();
        if e.description.is_empty() {
            extra.attach(&gtk::Label::builder().label("notes").xalign(1.0).valign(gtk::Align::Start).css_classes(["dim"]).build(), 0, 4, 1, 1);
            extra.attach(&details, 1, 4, 1, 1);
        } else {
            b.append(&details);
        }
        if let Some((_, o)) = &existing {
            let mut lines = vec![];
            if readonly {
                lines.push("This calendar is read-only.".to_string());
            }
            if o.meeting && !invited_me {
                lines.push("Saving asks before sending anything to the invitees.".to_string());
            }
            if !lines.is_empty() {
                b.append(&gtk::Label::builder().label(lines.join("\n")).xalign(0.0).wrap(true).max_width_chars(44).css_classes(["dim", "caption"]).build());
            }
        }
        let times = {
            let (a, z, zd) = (st.clone(), et.clone(), zone_dd.clone());
            // Disable the control in place to avoid dismissing the popover during layout.
            move |on: bool| {
                a.set_sensitive(!on);
                z.set_sensitive(!on);
                zd.set_sensitive(!on);
            }
        };
        times(e.all_day);
        all_day.connect_toggled(move |c| times(c.is_active()));
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let delete = gtk::Button::with_label(if invited_me { "Remove from Calendar…" } else { "Delete" });
        delete.add_css_class("destructive-action");
        delete.set_visible(current.as_ref().is_some_and(Calendar::can_remove));
        let spacer = gtk::Label::builder().hexpand(true).build();
        let save = gtk::Button::with_label(if is_new { "Add" } else { "Save" });
        save.add_css_class("suggested-action");
        save.set_visible(!readonly);
        let cancel = gtk::Button::with_label(if readonly { "Close" } else { "Cancel" });
        cancel.set_tooltip_text(Some("Close without saving (Escape)"));
        let weak = Rc::downgrade(self);
        cancel.connect_clicked(move |_| if let Some(me) = weak.upgrade() { me.leave_editor(|_| {}); });
        buttons.append(&delete);
        buttons.append(&cancel);
        buttons.append(&spacer);
        buttons.append(&save);
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, k, _, _| {
            if k == gtk::gdk::Key::Escape {
                if let Some(me) = weak.upgrade() { me.leave_editor(|_| {}); }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        b.add_controller(keys);
        let overwrite = gtk::CheckButton::with_label("Overwrite the server version even if it has changed");
        overwrite.set_visible(!readonly && existing.as_ref().is_some_and(|(o, _)|
            self.calendar(o.calendar).as_ref().is_some_and(graph_calendar::is_graph)));
        extra.attach(&overwrite, 0, 5, 2, 1);
        b.append(&buttons);
        if readonly {
            for w in [title.upcast_ref::<gtk::Widget>(), location.upcast_ref(), grid.upcast_ref(), extra.upcast_ref(), notes.upcast_ref(), people_box.upcast_ref()] {
                w.set_sensitive(false);
            }
        }
        panel.set_child(Some(&b));

        let read = {
            let (title, all_day, sdc, st, edc, et, repeat, location, notes, zone_dd, tz0) =
                (title.clone(), all_day.clone(), sd.1.clone(), st.clone(), ed.1.clone(), et.clone(), repeat.clone(), location.clone(), notes.clone(), zone_dd.clone(), e.tz.clone());
            let (rule, alert_dd, alert_opts, show_as, private, url, dropped) =
                (rule.clone(), alert_dd.clone(), alert_opts.clone(), show_as.clone(), private.clone(), url.clone(), dropped.clone());
            move || -> Result<Edit, String> {
                let day = |c: &gtk::Calendar| {
                    let d = c.date();
                    selected_date(&d).ok_or("bad date".to_string())
                };
                let time = |t: &gtk::Entry| parse_time(&t.text()).ok_or_else(|| format!("{}: give a time like {}", t.text(), Time::new(14, 30, 0, 0).unwrap().strftime(hm())));
                let ad = all_day.is_active();
                let s = day(&sdc)?.to_datetime(if ad { Time::MIN } else { time(&st)? });
                let en = day(&edc)?.to_datetime(if ad { Time::MIN } else { time(&et)? });
                if en < s {
                    return Err("it ends before it starts".into());
                }
                let b = notes.buffer();
                let tz = zone_dd.selected_item().and_downcast::<gtk::StringObject>().map(|o| o.string().to_string()).or_else(|| tz0.clone());
                Ok(Edit {
                    summary: Some(title.text().trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "New Event".into()),
                    location: location.text().trim().to_string(),
                    description: b.text(&b.start_iter(), &b.end_iter(), false).to_string(),
                    all_day: ad,
                    start: s,
                    end: en,
                    repeat: selected_repeat(repeat.selected(), &rule.borrow()),
                    tz,
                    alert: if initial_alert == Some(alert_dd.selected()) {
                        Alert::Keep
                    } else {
                        alert_opts.get(alert_dd.selected() as usize).and_then(|(_, m)| *m).map(Alert::Before).unwrap_or(Alert::None)
                    },
                    url: Some(url.text().trim().to_string()),
                    busy: Some(show_as.selected() == 0),
                    private: Some(private.is_active()),
                    attach: vec![],
                    detach: dropped.borrow().clone(),
                })
            }
        };
        #[cfg(feature = "dev-shots")]
        super::shots::editor_opened(&people.invitees, &completion, panel);
        let actions = EditorActions {
            calendar: self, gui: &g, existing,
            people,
        };
        actions.connect_save(&save, &title, read, picker, overwrite, pending);
        actions.connect_delete(&delete);
        panel.set_visible(true);
        if is_new {
            title.grab_focus();
        }
    }

    fn rsvp_section(self: &Rc<Self>, people_box: &gtk::Box, existing: &Option<(Object, Occurrence)>,
        master: Option<&thurn_dav::ical::Component>, o: &invite::Person, attendees: &[invite::Person], cancelled: bool) {
        let Some(g) = self.gui() else { return };
        let Some((obj, occ)) = existing else { return };
        let Some(calendar) = self.calendar(obj.calendar) else { return };
        let graph_reply = graph_calendar::is_graph(&calendar) && graph_calendar::exchange_meeting(obj);
        let mine = master.and_then(|v| invite::attendee_identity(&g.cfg(), v, &calendar.account));
        let my_status = mine.as_ref().and_then(|(_, m)| attendees.iter().find(|p| p.email.eq_ignore_ascii_case(&m.email))).map(|p| p.status()).unwrap_or("no answer yet");
        let from = response_address(&g.cfg(), &calendar, graph_reply, mine.as_ref());
        let context = format!("Organizer · {}\nReply as · {from}\nYour answer · {my_status}", o.addr());
        people_box.append(&gtk::Label::builder().label(&context).xalign(0.).wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(54).selectable(true).build());
        if !calendar.can_edit() && calendar.details.rights.rsvp != Some(true) {
            people_box.append(&gtk::Label::builder().label("You don’t have permission to respond.").xalign(0.).build());
            return;
        }
        if cancelled {
            people_box.append(&gtk::Label::builder().label("Cancelled by the organizer. No reply is needed.").xalign(0.).build());
            return;
        }
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let say = gtk::Entry::builder().placeholder_text("Comment to the organizer (optional)").build();
        let notify = gtk::CheckButton::with_label("Send a response email to the organizer");
        notify.set_active(true);
        let explanation = gtk::Label::builder().xalign(0.).wrap(true).max_width_chars(50).css_classes(["dim", "caption"]).build();
        let enabled = mine.is_some() || graph_reply;
        let update = {
            let (text, say) = (explanation.clone(), say.clone());
            move |check: &gtk::CheckButton| {
                say.set_visible(check.is_active() && enabled);
                text.set_text(if !enabled {
                    "Configure a matching mail identity in Settings to reply."
                } else if !check.is_active() {
                    "Your answer is recorded without emailing the organizer."
                } else if graph_reply {
                    "Microsoft 365 sends your answer and comment to the organizer."
                } else {
                    "Thurn sends your answer and comment to the organizer."
                });
            }
        };
        update(&notify);
        notify.connect_toggled(update);
        for (label, ps) in [("Accept", "ACCEPTED"), ("Maybe", "TENTATIVE"), ("Decline", "DECLINED")] {
            let btn = gtk::Button::with_label(label);
            let (w, ex, say2, notify) = (Rc::downgrade(self), existing.clone(), say.clone(), notify.clone());
            let context = context.clone();
            btn.connect_clicked(move |_| {
                let (Some(me), Some((obj, occ))) = (w.upgrade(), ex.clone()) else { return };
                let (Some(g), Some(c)) = (me.gui(), me.calendar(obj.calendar)) else { return };
                let (cfg, paths) = (g.cfg(), g.paths.clone());
                let text = notify.is_active().then(|| say2.text().to_string());
                if me.has_event_edits() {
                    return me.status.set_text("Save or discard your event changes before answering.");
                }
                let (Some(k), true) = (occ.instance, occ.recurring) else {
                    me.run_edit("Answering", move || thurn_core::send::block_on(invite::respond(&cfg, &paths, &obj, &c, ps, text.as_deref())).map_err(|e| format!("{e:#}")));
                    return;
                };
                let ask = gtk::AlertDialog::builder()
                    .message(format!("{} repeats.", occ.summary))
                    .detail(format!("{context}\n{label} · {} · {}", occ.start.strftime("%a %-d %b %Y"),
                        if text.is_some() { "Email the organizer" } else { "No response email" }))
                    .buttons(["Cancel", "This Occurrence", "Entire Series"])
                    .cancel_button(0)
                    .default_button(0)
                    .build();
                let w = Rc::downgrade(&me);
                ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| {
                    let Some(me) = w.upgrade() else { return };
                    match r {
                        Ok(1) => {
                            let len = occ.end - occ.start;
                            me.run_edit("Answering", move || {
                                thurn_core::send::block_on(invite::respond_one(&cfg, &paths, &obj, &c, &occ.uid, k, len, ps, text.as_deref())).map_err(|e| format!("{e:#}"))
                            })
                        }
                        Ok(2) => me.run_edit("Answering", move || thurn_core::send::block_on(invite::respond(&cfg, &paths, &obj, &c, ps, text.as_deref())).map_err(|e| format!("{e:#}"))),
                        _ => {}
                    }
                });
            });
            row.append(&btn);
        }
        row.set_sensitive(enabled);
        notify.set_sensitive(enabled);
        people_box.append(&row);
        people_box.append(&notify);
        people_box.append(&explanation);
        people_box.append(&say);
        let more = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let new_time = gtk::Button::with_label("Propose New Time…");
        let pass_on = gtk::Button::with_label("Delegate…");
        pass_on.set_tooltip_text(Some("Delegate the invitation and notify the organizer"));
        let other = master.and_then(|ev| invite::identity_of(&g.cfg(), ev));
        more.set_sensitive(graph_reply || other.is_some());
        let sender = response_address(&g.cfg(), &calendar, graph_reply, other.as_ref());
        let route = format!("From {sender}\nOrganizer · {}", o.addr());
        let proposal = route.clone();
        let series = occ.recurring;
        if graph_reply { pass_on.set_label("Forward Invitation…"); }
        more.append(&new_time);
        more.append(&pass_on);
        people_box.append(&more);
        let (w, ex) = (Rc::downgrade(self), existing.clone());
        new_time.connect_clicked(move |_| {
            let (Some(me), Some((obj, occ))) = (w.upgrade(), ex.clone()) else { return };
            let route = proposal.clone();
            me.leave_editor(move |me| me.propose_dialog(obj, occ, &route, graph_reply));
        });
        let (w, ex) = (Rc::downgrade(self), existing.clone());
        pass_on.connect_clicked(move |_| {
            let (Some(me), Some((obj, _))) = (w.upgrade(), ex.clone()) else { return };
            let route = route.clone();
            me.leave_editor(move |me| me.delegate_dialog(obj, &route, series, graph_reply));
        });
    }

    fn invitees_section(&self, people_box: &gtk::Box, selected: Option<i64>,
        org_email: &str, attendees: &[invite::Person], people: &Participants) {
        let Participants { invitees, from: from_dd, identities: ids, .. } = people;
        let others: Vec<&invite::Person> = attendees.iter().filter(|p| !p.email.eq_ignore_ascii_case(org_email)).collect();
        invitees.set_text(&others.iter().map(|p| p.addr().to_string()).collect::<Vec<_>>().join(", "));
        invitees.set_sensitive(!ids.is_empty());
        people_box.append(invitees);
        if !others.is_empty() {
            let st = others.iter().map(|p| format!("{}: {}", p.name.clone().unwrap_or(p.email.clone()), p.status())).collect::<Vec<_>>().join(" · ");
            people_box.append(&gtk::Label::builder().label(st).xalign(0.0).wrap(true).css_classes(["dim", "caption"]).build());
        }
        // Prefer the organizer identity for outgoing invitations, then the calendar account.
        let cal_account = selected.and_then(|id| self.calendar(id)).map(|c| c.account);
        if ids.is_empty() {
            people_box.append(&gtk::Label::builder().label("Add a sending identity in Settings to invite guests.").xalign(0.).wrap(true).build());
        }
        let pick = ids
            .iter()
            .position(|(_, x)| x.email.eq_ignore_ascii_case(org_email))
            .or_else(|| ids.iter().position(|(a, _)| Some(a) == cal_account.as_ref()))
            .unwrap_or(0);
        from_dd.set_selected(pick as u32);
        from_dd.set_tooltip_text(Some("Invitations and updates are sent from this address"));
        let fr = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        fr.append(&gtk::Label::builder().label("from").css_classes(["dim"]).build());
        from_dd.set_hexpand(true);
        fr.append(from_dd);
        fr.set_sensitive(!ids.is_empty());
        people_box.append(&fr);
    }
}

fn response_address(cfg: &Config, calendar: &Calendar, graph: bool, mine: Option<&(String, Addr)>) -> String {
    if graph && let Ok(acct) = cfg.pim_account(&calendar.account) {
        return format!("{} (Microsoft 365)", if acct.user().is_empty() { acct.label() } else { acct.user() });
    }
    mine.map_or_else(|| "No matching identity".into(), |(_, m)| m.email.clone())
}

fn link_button(g: &Rc<Gui>, label: &str, uri: &str) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.add_css_class("flat");
    button.add_css_class("link");
    button.set_halign(gtk::Align::Start);
    let (gui, url, caption) = (Rc::downgrade(g), uri.to_owned(), label.to_owned());
    button.connect_clicked(move |b| {
        if let Some(g) = gui.upgrade() {
            g.show_link(b.upcast_ref(), &url, &caption, 0.0, f64::from(b.height()));
        }
    });
    button
}

fn links_section(b: &gtk::Box, g: &Rc<Gui>, occurrence: &Occurrence) {
    let extra = gtk::Box::new(gtk::Orientation::Vertical, 3);
    if !occurrence.call_details.is_empty() {
        extra.append(&gtk::Label::builder().label(&occurrence.call_details).selectable(true).wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(55).xalign(0.0).build());
    }
    let mut seen = std::collections::HashSet::new();
    for uri in &occurrence.conference_links {
        let link = thurn_render::links::inspect(0, "", uri);
        if seen.insert(link.target) {
            if seen.len() == 1 { b.append(&link_button(g, "Join meeting", uri)); }
            else { extra.append(&link_button(g, "Alternate meeting link", uri)); }
        }
    }
    for l in &occurrence.body_links {
        if !seen.insert(l.target.clone()) { continue; }
        let text = l.text.trim();
        let label = if text.is_empty() || text.contains("://") { l.host.as_str() } else { text };
        extra.append(&link_button(g, if label.is_empty() { "Link" } else { label }, &l.url));
    }
    if extra.first_child().is_some() {
        b.append(&gtk::Expander::builder().label("Call details and links").child(&extra).build());
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Scope { One, Following, Series }

pub(super) fn meeting_notice(obj: &Object, occ: &Occurrence, calendar: &Calendar) -> String {
    let mut note = format!("{} · {}", calendar.name, occ.start.strftime(&format!("%a %-d %b %Y {}", hm())));
    if occ.meeting {
        note.push_str(if graph_calendar::is_graph(calendar) && graph_calendar::exchange_meeting(obj) {
            "\nMicrosoft 365 may notify meeting participants automatically."
        } else {
            "\nThurn sends no meeting email unless you explicitly choose to send."
        });
    }
    note
}

pub(super) fn choose_scope(window: &gtk::Window, summary: &str, detail: &str, scopes: &'static [Scope], done: impl FnOnce(Scope) + 'static) {
    let mut buttons = vec!["Cancel"];
    buttons.extend(scopes.iter().map(|s| match s {
        Scope::One => "This Occurrence", Scope::Following => "This and Following", Scope::Series => "Entire Series",
    }));
    let dialog = gtk::AlertDialog::builder().message("Which events should change?")
        .detail(format!("{summary}\n{detail}")).buttons(buttons).cancel_button(0).default_button(0).build();
    dialog.choose(Some(window), gio::Cancellable::NONE, move |result| {
        if let Ok(i) = result && i > 0 && let Some(&scope) = scopes.get(i as usize - 1) { done(scope); }
    });
}

impl EditorActions<'_> {
    fn connect_save(&self, save: &gtk::Button, title: &gtk::Entry, read: impl Fn() -> Result<Edit, String> + 'static,
        picker: Rc<EditorCalendars>, overwrite: gtk::CheckButton, pending: Rc<RefCell<Vec<NewFile>>>) {
        let Self { calendar, existing, people, gui: g } = self;
        let (invited_me, had_people) = (people.invited_me, people.had_people);
        let (w, ex, paths) = (Rc::downgrade(calendar), existing.clone(), g.paths.clone());
        let cfg = g.cfg();
        let (inv_e, from_e, ids2) = (people.invitees.clone(), people.from.clone(), people.identities.clone());
        let read = Rc::new(read);
        let changed = {
            let (read, picker, to, from) = (read.clone(), picker.clone(), inv_e.clone(), from_e.clone());
            let files = pending.clone();
            let snapshot = move || (read(), picker.selected(), to.text(), from.selected(), files.borrow().len());
            let initial = snapshot();
            Box::new(move || snapshot() != initial)
        };
        let initial_guests = (inv_e.text(), from_e.selected());
        let initial_repeat = read().ok().map(|edit| edit.repeat);
        let save_it = Rc::new(move |after: AfterSave| {
            let Some(me) = w.upgrade() else { return };
            let mut edit = match read() {
                Ok(e) => e,
                Err(e) => return gtk::AlertDialog::builder().message("Not saved").detail(&e).build().show(Some(&me.window)),
            };
            edit.attach = pending.borrow().clone();
            let people: Option<(String, Addr, Vec<Addr>)> = if invited_me {
                None
            } else {
                let list = thurn_core::compose::parse_addrs(inv_e.text().trim());
                if !inv_e.text().trim().is_empty() && (list.is_empty() || list.iter().any(|a| !a.email.contains('@'))) {
                    inv_e.grab_focus();
                    return me.status.set_text("Enter a valid email address for each guest.");
                }
                match ids2.get(from_e.selected() as usize) {
                    Some((a, f)) if !list.is_empty() || had_people => Some((a.clone(), f.clone(), list)),
                    _ => None,
                }
            };
            let changed_guests = initial_guests != (inv_e.text(), from_e.selected());
            let series = ex.as_ref().filter(|(_, o)| o.recurring);
            let mut prompt = None;
            if let Some((obj, occ)) = series {
                let Some(calendar) = me.calendar(obj.calendar) else { return me.status.set_text("Calendar unavailable.") };
                let mut detail = meeting_notice(obj, occ, &calendar);
                let scopes: &'static [Scope] = if picker.selected() != Some(obj.calendar) || changed_guests {
                    detail.push_str("\nMoving calendars or changing guests affects the entire series.");
                    &[Scope::Series]
                } else if initial_repeat.as_ref() != Some(&edit.repeat) {
                    detail.push_str("\nA repeat pattern applies to multiple dates.");
                    &[Scope::Following, Scope::Series]
                } else {
                    if people.is_some() {
                        detail.push_str("\nOnly Entire Series offers to send invitations. Other choices keep the guest list unchanged.");
                    }
                    &[Scope::One, Scope::Following, Scope::Series]
                };
                prompt = Some((occ.summary.clone(), detail, scopes));
            }
            let window = me.window.clone();
            let (picker, mut ex, cfg, paths) = (picker.clone(), ex.clone(), cfg.clone(), paths.clone());
            if let Some((obj, _)) = &mut ex { obj.graph.overwrite = overwrite.is_active(); }
            let decide = move |scope: Scope| {
                let send_to = people.as_ref().filter(|(_, _, l)| scope == Scope::Series && !l.is_empty()).map(|(_, from, list)| {
                    let names = list.iter().map(|a| a.email.as_str()).collect::<Vec<_>>().join(", ");
                    let source = picker.selection().and_then(|(id, key)| me.calendar(id).filter(|c| c.task_list_id() == key)).filter(graph_calendar::is_graph)
                        .map(|c| format!("Microsoft 365 ({})", me.account_label(&c.account))).unwrap_or_else(|| from.email.clone());
                    format!("From {source}\nTo {names}\nSave Only skips the invitation email. Your provider may send meeting updates.")
                });
                let parent = me.window.clone();
                let go = move |send: bool| {
                    let people = if changed_guests || send { people } else { None };
                    save_event(&me, edit, people, send, scope, &picker, ex, &cfg, &paths, after)
                };
                let Some(detail) = send_to else { return go(false) };
                let ask = gtk::AlertDialog::builder().message("Send invitations?").detail(detail)
                    .buttons(["Cancel", "Save Only", "Save and Send"]).cancel_button(0).default_button(0).build();
                ask.choose(Some(&parent), gio::Cancellable::NONE, move |r| match r {
                    Ok(1) => go(false),
                    Ok(2) => go(true),
                    _ => {}
                });
            };
            if let Some((summary, detail, scopes)) = prompt {
                choose_scope(&window, &summary, &detail, scopes, decide);
            } else {
                decide(Scope::Series);
            }
        });
        calendar.guard.replace(save.get_visible().then(|| EventGuard { changed, save: save_it.clone() }));
        let s2 = save_it.clone();
        save.connect_clicked(move |_| s2(None));
        let s2 = Rc::downgrade(&save_it);
        title.connect_activate(move |_| if let Some(save) = s2.upgrade() { save(None) });
    }

    fn connect_delete(self, delete: &gtk::Button) {
        let (invited_me, had_people) = (self.people.invited_me, self.people.had_people);
        let (w, ex) = (Rc::downgrade(self.calendar), self.existing);
        let (cfg, paths) = (self.gui.cfg(), self.gui.paths.clone());
        delete.connect_clicked(move |_| {
            let (Some(me), Some((mut obj, occ))) = (w.upgrade(), ex.clone()) else { return };
            let Some(calendar) = me.calendar(obj.calendar) else { return };
            let Ok(acct) = cfg.pim_account(&calendar.account) else { return };
            let exchange = graph_calendar::is_graph(&calendar);
            let notify = !invited_me && had_people && !occ.recurring;
            let buttons: Vec<&str> = if occ.recurring {
                vec!["Cancel", "This Occurrence", "This and Following", "Entire Series"]
            } else if notify {
                vec!["Cancel", "Delete Only", "Delete and Notify"]
            } else {
                vec!["Cancel", "Delete"]
            };
            let mut detail = meeting_notice(&obj, &occ, &calendar);
            detail.push_str(if calendar.is_local() { "\nRemoved on this computer." } else { "\nRemoved from this calendar on all synced devices." });
            if invited_me {
                detail.push_str("\nThis removes your copy. Use Decline to answer the organizer.");
            } else if notify {
                detail.push_str("\nDelete and Notify sends a cancellation to the guests.");
            }
            if exchange { detail.push_str("\nExchange may also delete newer changes."); }
            let ask = gtk::AlertDialog::builder()
                .message(format!("{} {}?", if invited_me { "Remove your copy of" } else { "Delete" }, occ.summary))
                .detail(detail)
                .buttons(buttons)
                .cancel_button(0)
                .default_button(0)
                .build();
            let (w, paths, cfg) = (Rc::downgrade(&me), paths.clone(), cfg.clone());
            ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| {
                let Some(me) = w.upgrade() else { return };
                let (one, tell) = match (r, occ.recurring) {
                    (Ok(1), true) => (true, false),
                    (Ok(2), true) => {
                        obj.graph.overwrite = exchange;
                        let name = occ.summary.clone();
                        me.run_edit("Deleting", move || {
                            thurn_core::send::block_on(cal::end_series(&acct, &paths, &calendar, &obj, &occ)).map(|_| format!("Deleted {name} from this time on")).map_err(|e| format!("{e:#}"))
                        });
                        return;
                    }
                    (Ok(3), true) | (Ok(1), false) => (false, false),
                    (Ok(2), false) if notify => (false, true),
                    _ => return,
                };
                obj.graph.overwrite = exchange;
                let name = occ.summary.clone();
                let cfg2 = cfg.clone();
                me.run_edit("Deleting", move || {
                    if tell {
                        thurn_core::send::block_on(invite::send_invitations(&cfg2, &paths, &calendar, &obj, &obj.ical, &occ.uid, "CANCEL")).map_err(|e| format!("Not deleted: {e:#}"))?;
                        if exchange { return Ok(format!("Canceled {name}")); }
                    }
                    let r = if one {
                        thurn_core::send::block_on(cal::delete_one(&acct, &paths, &calendar, &obj, &occ))
                    } else {
                        thurn_core::send::block_on(cal::delete(&acct, &paths, &calendar, &obj))
                    };
                    r.map(|_| format!("Deleted {name}")).map_err(|e| format!("{e:#}"))
                });
            });
        });
    }
}

pub(super) fn dismiss_editor(panel: &gtk::ScrolledWindow) {
    panel.set_visible(false);
    panel.set_child(gtk::Widget::NONE);
}

/// Save the event edit before updating invitees or sending invitations.
#[allow(clippy::too_many_arguments)]
pub(super) fn save_event(
    me: &Rc<CalendarWin>,
    edit: Edit,
    people: Option<(String, Addr, Vec<Addr>)>,
    send: bool,
    scope: Scope,
    picker: &EditorCalendars,
    ex: Option<(Object, Occurrence)>,
    cfg: &Config,
    paths: &thurn_core::Paths,
    after: AfterSave,
) {
    let chosen = picker.selection().and_then(|(id, key)| me.calendar(id).filter(|c| c.task_list_id() == key));
    let calendar = match &ex {
        Some((o, _)) => me.calendar(o.calendar),
        None => chosen.clone(),
    };
    let Some(calendar) = calendar.filter(|_| chosen.is_some()) else {
        return me.status.set_text("Calendar unavailable. Choose an available calendar before saving.");
    };
    let Ok(acct) = cfg.pim_account(&calendar.account) else { return me.status.set_text("Calendar account unavailable.") };
    let (paths, name) = (paths.clone(), edit.summary.clone());
    let cfg2 = cfg.clone();
    // Moving a recurring event transfers the entire series.
    if let (Some((mut obj, occ)), Some(to)) = (ex.clone(), chosen)
        && to.id != obj.calendar
    {
        let Ok(to_acct) = cfg.pim_account(&to.account) else { return };
        let mut series = edit.clone();
        if occ.recurring {
            cal::anchor_series_edit(&obj, &occ, &mut series);
        }
        let to_name = to.name.clone();
        let exchange = graph_calendar::is_graph(&calendar);
        let warn = exchange || occ.meeting && graph_calendar::is_graph(&to);
        obj.graph.overwrite = exchange;
        let go = {
            let me = me.clone();
            move || me.run_edit_then("Moving", after, move || {
                let url = thurn_core::send::block_on(cal::move_to(&acct, &to_acct, &paths, &calendar, &to, &obj, &occ.uid, Some(&series))).map_err(|e| format!("{e:#}"))?;
                then_people(&cfg2, &paths, &to, &url, &people, send, format!("Moved {name} to {to_name}"))
            })
        };
        if warn {
            // Recreate the event in the target calendar because Graph cannot move it directly.
            let ask = gtk::AlertDialog::builder()
                .message("Move this event?")
                .detail(if exchange {
                    "Exchange may delete newer changes to the original. The copy will no longer receive updates from the organizer."
                } else {
                    "The meeting will be copied and the original deleted. The copy will no longer receive updates from the organizer."
                })
                .buttons(["Cancel", "Move Anyway"])
                .cancel_button(0)
                .default_button(0)
                .build();
            ask.choose(Some(&me.window), gio::Cancellable::NONE, move |r| {
                if r == Ok(1) {
                    go();
                }
            });
            return;
        }
        go();
        return;
    }
    match ex {
        None => {
            me.run_edit_then("Saving", after, move || {
                let url = thurn_core::send::block_on(cal::create(&acct, &paths, &calendar, &edit)).map_err(|e| format!("{e:#}"))?;
                then_people(&cfg2, &paths, &calendar, &url, &people, send, format!("Added {name}"))
            })
        }
        Some((obj, occ)) => me.run_edit_then("Saving", after, move || {
            match scope {
                Scope::One => {
                    thurn_core::send::block_on(cal::update_one(&acct, &paths, &calendar, &obj, &occ, &edit)).map_err(|e| format!("{e:#}"))?;
                    Ok(format!("Saved {name} (this occurrence)"))
                }
                Scope::Following => {
                    thurn_core::send::block_on(cal::update_following(&acct, &paths, &calendar, &obj, &occ, &edit)).map_err(|e| format!("{e:#}"))?;
                    Ok(format!("Saved {name} (this and following)"))
                }
                Scope::Series => {
                    let mut series = edit;
                    if occ.recurring { cal::anchor_series_edit(&obj, &occ, &mut series); }
                    thurn_core::send::block_on(cal::update(&acct, &paths, &calendar, &obj, &occ.uid, &series)).map_err(|e| format!("{e:#}"))?;
                    then_people(&cfg2, &paths, &calendar, &obj.url, &people, send, format!("Saved {name}"))
                }
            }
        }),
    }
}

/// After saving: the invitees set (from your chosen address), and the
/// invitations sent if asked. `done`: what the save said.
pub(super) fn then_people(cfg: &Config, paths: &thurn_core::Paths, c: &Calendar, url: &str, people: &Option<(String, Addr, Vec<Addr>)>, send: bool, done: String) -> Result<String, String> {
    let Some((acct, from, list)) = people else { return Ok(done) };
    let r = (|| -> anyhow::Result<String> {
        use anyhow::Context;
        let store = thurn_core::store::Store::open(paths)?;
        let o = cal::lookup(&store, std::slice::from_ref(c), cal::Lookup::Url(url))?.into_iter().next().context("Saved event not found")?;
        let uid = o.ical.children_named("VEVENT").next().map(|e| e.text("UID")).unwrap_or_default();
        if let Some(sent) = thurn_core::send::block_on(invite::organize(cfg, paths, c, &o, &uid, acct, from, list, send && !list.is_empty()))? {
            return Ok(format!("{done}; {sent}"));
        }
        Ok(done)
    })();
    r.map_err(|e| format!("Saved, but: {e:#}"))
}

/// Your identities to send from: (account, address); patterns left out.
pub(super) fn identities(cfg: &Config) -> Vec<(String, Addr)> {
    cfg.mail_accounts()
        .flat_map(|a| a.identities.iter().filter(|i| !i.address.contains('*')).map(move |i| (a.name.clone(), Addr { name: i.name.clone(), email: i.address.clone() })))
        .collect()
}

pub(crate) fn selected_date(d: &glib::DateTime) -> Option<Date> {
    Date::new(d.year().try_into().ok()?, d.month().try_into().ok()?, d.day_of_month().try_into().ok()?).ok()
}

/// A date button (with a calendar to pick from) and a time entry.
pub(super) fn date_time(t: DateTime) -> ((gtk::MenuButton, gtk::Calendar), gtk::Entry) {
    let c = gtk::Calendar::new();
    if let Ok(dt) = glib::DateTime::from_local(t.year().into(), t.month() as i32, t.day() as i32, 0, 0, 0.0) {
        c.select_day(&dt);
    }
    let pop = gtk::Popover::new();
    pop.set_child(Some(&c));
    let b = gtk::MenuButton::builder().label(t.strftime("%a %-d %b %Y").to_string()).popover(&pop).build();
    let (b2, p2) = (b.downgrade(), pop.downgrade());
    c.connect_day_selected(move |c| {
        let (Some(b2), Some(p2)) = (b2.upgrade(), p2.upgrade()) else { return };
        let d = c.date();
        if let Some(n) = selected_date(&d) {
            b2.set_label(&n.strftime("%a %-d %b %Y").to_string());
        }
        p2.popdown();
    });
    ((b, c), time_field(t.time()))
}
