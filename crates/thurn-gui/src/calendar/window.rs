use super::*;

impl Gui {
    pub(crate) fn calendar_window(self: &Rc<Self>) -> Rc<CalendarWin> {
        if let Some(w) = self.windows.calendar.borrow().as_ref() {
            w.window.present();
            return w.clone();
        }
        thread_local!(static STYLED: Cell<bool> = const { Cell::new(false) });
        if !STYLED.with(|s| s.replace(true))
            && let Some(d) = gtk::gdk::Display::default()
        {
            let css = gtk::CssProvider::new();
            css.load_from_string(CSS);
            gtk::style_context_add_provider_for_display(&d, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
        let prefs = self.cfg().calendar.clone();
        let tz_support = prefs.timezone_support;
        TWELVE.with(|t| t.set(prefs.twelve_hour()));
        let window = gtk::Window::builder().title("Calendar — thurn").default_width(1180).default_height(800).build();
        window.set_application(self.window.application().as_ref());
        let bar = gtk::CenterBox::new();
        let left = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let side_btn = gtk::ToggleButton::builder().label("Calendars").active(true).tooltip_text("Show or hide the calendar list").build();
        let add = gtk::Button::from_icon_name("list-add-symbolic");
        add.set_tooltip_text(Some("New event (n)"));
        left.append(&side_btn);
        left.append(&add);
        let more = gtk::MenuButton::builder().icon_name("view-more-symbolic").tooltip_text("Import, export, print").build();
        left.append(&more);
        bar.set_start_widget(Some(&left));
        let views = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        views.add_css_class("linked");
        let day = gtk::ToggleButton::with_label("Day");
        let week = gtk::ToggleButton::with_label("Week");
        let month = gtk::ToggleButton::with_label("Month");
        let year = gtk::ToggleButton::with_label("Year");
        for b in [&week, &month, &year] {
            b.set_group(Some(&day));
        }
        for b in [&day, &week, &month, &year] {
            views.append(b);
        }
        bar.set_center_widget(Some(&views));
        let right = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let local_name = format!("Local ({})", cal::local_zone().map(|z| z.name().to_string()).unwrap_or_else(|| "this computer".into()));
        let (zone_dd, zone_names) = zone_menu(Some(&local_name));
        zone_dd.set_tooltip_text(Some("Show the calendar in this time zone"));
        zone_dd.set_visible(tz_support);
        let search = gtk::SearchEntry::builder().placeholder_text("Search").width_chars(9).build();
        let activity_btn = gtk::Button::with_label("Activity");
        activity_btn.set_margin_start(12);
        activity_btn.set_tooltip_text(Some("Review pending invitations, responses, and calendar activity"));
        right.append(&activity_btn);
        let tasks_btn = gtk::ToggleButton::with_label("Tasks");
        tasks_btn.set_margin_start(12);
        tasks_btn.set_tooltip_text(Some("Show or hide your tasks"));
        right.append(&tasks_btn);
        right.append(&search);
        bar.set_end_widget(Some(&right));
        let nav = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let title = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).margin_start(4).build();
        let prev = gtk::Button::from_icon_name("go-previous-symbolic");
        let today = gtk::Button::with_label("Today");
        let next = gtk::Button::from_icon_name("go-next-symbolic");
        let navb = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        navb.add_css_class("linked");
        navb.append(&prev);
        navb.append(&today);
        navb.append(&next);
        nav.append(&title);
        nav.append(&zone_dd);
        nav.append(&navb);
        let back = gtk::Button::builder().visible(false).tooltip_text("Leave search (Escape)").build();
        nav.append(&back);
        let side = gtk::Box::new(gtk::Orientation::Vertical, 4);
        side.set_margin_end(6);
        side.set_width_request(210);
        let side_cals = gtk::Box::new(gtk::Orientation::Vertical, 2);
        side.append(&gtk::ScrolledWindow::builder().child(&side_cals).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build());
        let side_btns = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let new_cal = gtk::Button::with_label("+ Calendar");
        new_cal.add_css_class("flat");
        let new_sub = gtk::Button::with_label("+ Subscription");
        new_sub.add_css_class("flat");
        side_btns.append(&new_cal);
        side_btns.append(&new_sub);
        side.append(&side_btns);
        let manage = gtk::Button::with_label("Manage Calendars and Lists…");
        manage.add_css_class("flat");
        side.append(&manage);
        let mini = gtk::Calendar::new();
        mini.add_css_class("mini");
        side.append(&mini);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.set_hexpand(true);
        body.set_vexpand(true);
        let tasks = gtk::Box::new(gtk::Orientation::Vertical, 6);
        tasks.set_width_request(250);
        tasks.set_margin_start(8);
        tasks.append(&gtk::Label::builder().label("<b>Tasks</b>").use_markup(true).xalign(0.0).build());
        let new_task = gtk::Entry::builder().placeholder_text("New task (Enter)").build();

        let task_lists = gtk::DropDown::from_strings(&[]);
        task_lists.set_tooltip_text(Some("Show all tasks or choose a list"));
        let task_destination = gtk::Label::builder().xalign(0.0).wrap(true).max_width_chars(27)
            .wrap_mode(gtk::pango::WrapMode::WordChar).css_classes(["dim","caption"]).build();
        let manage_tasks = gtk::Button::with_label("Manage Calendars and Lists…");
        manage_tasks.add_css_class("flat");
        task_lists.set_visible(false);
        tasks.append(&task_lists);
        tasks.append(&task_destination);
        tasks.append(&new_task);
        let tasks_list = gtk::ListBox::new();
        tasks_list.set_selection_mode(gtk::SelectionMode::None);
        tasks.append(&gtk::ScrolledWindow::builder().child(&tasks_list).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build());
        let tasks_done = gtk::CheckButton::with_label("Show done and cancelled");
        tasks.append(&tasks_done);
        let open_tasks = gtk::Button::with_label("Open Tasks…");
        let weak = Rc::downgrade(self);
        open_tasks.connect_clicked(move |_| if let Some(g) = weak.upgrade() { g.tasks_window(); });
        let capture = gtk::Button::with_label("New Task…");
        let weak = Rc::downgrade(self);
        capture.connect_clicked(move |_| if let Some(g) = weak.upgrade() { g.tasks_window().capture(false,None,None); });
        let task_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        task_buttons.set_homogeneous(true);
        task_buttons.append(&capture);
        task_buttons.append(&open_tasks);
        tasks.append(&task_buttons);
        tasks.append(&manage_tasks);
        tasks.set_visible(false);
        let middle = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        middle.append(&body);
        middle.append(&tasks);
        let main = gtk::Box::new(gtk::Orientation::Vertical, 6);
        main.append(&nav);
        main.append(&middle);
        let paned = gtk::Paned::builder().start_child(&side).end_child(&main).position(220).resize_start_child(false).shrink_start_child(false).vexpand(true).build();
        let status = gtk::Label::builder().xalign(0.0).css_classes(["dim", "caption"]).ellipsize(gtk::pango::EllipsizeMode::End).build();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.set_margin_start(8);
        root.set_margin_end(8);
        root.set_margin_top(6);
        root.set_margin_bottom(4);
        root.append(&bar);
        root.append(&paned);
        root.append(&status);
        // Keep event details on the calendar's surface so the window manager
        // stacks the editor and calendar together when switching applications.
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&root));
        let editor = gtk::ScrolledWindow::builder().visible(false).valign(gtk::Align::Center)
            .propagate_natural_height(true).propagate_natural_width(true)
            .css_classes(["background", "frame", "inspector"]).build();
        overlay.add_overlay(&editor);
        window.set_child(Some(&overlay));
        let me = Rc::new(CalendarWin {
            window: window.clone(),
            gui: Rc::downgrade(self),
            view: Cell::new(View::Week),
            anchor: Cell::new(Tz::LOCAL.now().date()),
            timeline_offset: Cell::new(None),
            back: back.clone(), nav: navb, views,
            tz: Cell::new(Tz::LOCAL),
            prefs: RefCell::new(prefs),
            zone_selector: zone_dd.clone(),
            cals: Default::default(),
            hidden: Default::default(),
            objects: Default::default(),
            object_range: Cell::new(None),
            task_objects: Default::default(),
            title,
            side_cals,
            mini: mini.clone(),
            mini_quiet: Cell::new(false),
            body,
            search: search.clone(),
            status,
            jobs: Default::default(),
            toggles: RefCell::new(vec![(View::Day, day.clone()), (View::Week, week.clone()), (View::Month, month.clone()), (View::Year, year.clone())]),
            area: Default::default(),
            hits: Default::default(),
            days: Default::default(),
            drag: Default::default(),
            ghost: Cell::new(None),
            open_pop: Default::default(),
            editor,
            editor_calendars: RefCell::default(),
            guard: RefCell::default(),
            chips: Default::default(),
            copied: Default::default(),
            tasks_list: tasks_list.clone(),
            tasks_done: tasks_done.clone(),
            task_lists: task_lists.clone(),
            task_list_ids: Default::default(),
            task_scope: Default::default(),
            updating_lists: Default::default(),
            task_destination,
            tasks_btn: tasks_btn.clone(),
            new_task: new_task.clone(),
        });
        let weak = Rc::downgrade(&me);
        me.editor.connect_visible_notify(move |editor| {
            if !editor.get_visible() && let Some(me) = weak.upgrade() {
                me.guard.take();
                me.editor_calendars.take();
            }
        });
        week.set_active(true);
        {
            let pop = gtk::Popover::new();
            let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let items: [(&str, WinFn); 3] = [("Import…", CalendarWin::import), ("Export…", CalendarWin::export), ("Print…", CalendarWin::print)];
            for (label, f) in items {
                let x = gtk::Button::with_label(label);
                x.add_css_class("flat");
                if let Some(l) = x.child().and_downcast::<gtk::Label>() {
                    l.set_xalign(0.0);
                }
                let (w, p2) = (Rc::downgrade(&me), pop.clone());
                x.connect_clicked(move |_| {
                    p2.popdown();
                    if let Some(me) = w.upgrade() {
                        f(&me);
                    }
                });
                b.append(&x);
            }
            pop.set_child(Some(&b));
            more.set_popover(Some(&pop));
        }
        for (b, v) in [(&day, View::Day), (&week, View::Week), (&month, View::Month), (&year, View::Year)] {
            let w = Rc::downgrade(&me);
            b.connect_toggled(move |b| {
                if b.is_active()
                    && let Some(me) = w.upgrade()
                {
                    me.view.set(v);
                    me.redraw();
                }
            });
        }
        let s2 = side.clone();
        side_btn.connect_toggled(move |b| s2.set_visible(b.is_active()));
        let t2 = tasks.clone();
        tasks_btn.connect_toggled(move |b| t2.set_visible(b.is_active()));
        let w = Rc::downgrade(&me);
        activity_btn.connect_clicked(move |_| {
            if let Some(g) = w.upgrade().and_then(|me| me.gui()) {
                g.calendar_activity();
            }
        });
        let w = Rc::downgrade(&me);
        for b in [manage, manage_tasks] {
            let weak = w.clone();
            b.connect_clicked(move |_| if let Some(me) = weak.upgrade() { me.manage_collections(); });
        }
        let weak = w.clone();
        task_lists.connect_selected_notify(move |d| {
            let Some(me) = weak.upgrade() else { return };
            if me.updating_lists.get() { return; }
            let selected = d.selected();
            if selected == 0 { me.task_scope.set(None); }
            else if let Some(id) = me.task_list_ids.borrow().get((selected - 1) as usize) {
                me.task_scope.set(Some(*id));
            } else { return; }
            me.fill_tasks();
        });
        new_task.connect_activate(move |e| {
            if let Some(me) = w.upgrade() {
                me.add_task(&e.text());
            }
        });
        let w = Rc::downgrade(&me);
        tasks_done.connect_toggled(move |_| {
            if let Some(me) = w.upgrade() {
                me.fill_tasks();
            }
        });
        #[cfg(feature = "dev-shots")]
        if std::env::var("THURN_SHOT_TASKS").is_ok() {
            tasks_btn.set_active(true);
        }
        let w = Rc::downgrade(&me);
        today.connect_clicked(move |_| {
            if let Some(me) = w.upgrade() {
                me.anchor.set(me.today());
                me.redraw();
            }
        });
        for (b, dir) in [(&prev, -1), (&next, 1)] {
            let w = Rc::downgrade(&me);
            b.connect_clicked(move |_| {
                if let Some(me) = w.upgrade() {
                    me.step(dir);
                }
            });
        }
        let w = Rc::downgrade(&me);
        add.connect_clicked(move |b| {
            if let Some(me) = w.upgrade() {
                let d = me.anchor.get();
                let now = me.tz.get().now();
                let hour = if d == now.date() { (now.datetime().hour() + 1).min(23) } else { 9 };
                let at = d.at(hour, 0, 0, 0);
                me.new_event(at, at + me.default_len(), false, b.upcast_ref(), gtk::gdk::Rectangle::new(0, 0, b.width(), b.height()));
            }
        });
        let w = Rc::downgrade(&me);
        new_cal.connect_clicked(move |_| {
            if let Some(me) = w.upgrade() {
                me.new_calendar();
            }
        });
        let w = Rc::downgrade(&me);
        new_sub.connect_clicked(move |_| {
            if let Some(me) = w.upgrade() {
                me.new_subscription();
            }
        });
        let w = Rc::downgrade(&me);
        mini.connect_day_selected(move |c| {
            let Some(me) = w.upgrade() else { return };
            if me.mini_quiet.get() {
                return;
            }
            let d = c.date();
            if let Some(n) = selected_date(&d) {
                me.search.set_text("");
                me.anchor.set(n);
                me.redraw();
            }
        });
        let w = Rc::downgrade(&me);
        back.connect_clicked(move |_| {
            if let Some(me) = w.upgrade() { me.search.set_text(""); }
        });
        let w = Rc::downgrade(&me);
        search.connect_search_changed(move |_| {
            if let Some(me) = w.upgrade() {
                me.redraw();
            }
        });
        let w = Rc::downgrade(&me);
        zone_dd.connect_selected_notify(move |d| {
            let Some(me) = w.upgrade() else { return };
            let i = d.selected() as usize;
            me.tz.set(if i == 0 { Tz::LOCAL } else { zone_names.get(i).map(|n| cal::zone(n)).unwrap_or(Tz::LOCAL) });
            me.redraw();
        });
        let keys = gtk::EventControllerKey::new();
        let (w, bd, bw, bm, by) = (Rc::downgrade(&me), day.clone(), week.clone(), month.clone(), year.clone());
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(me) = w.upgrade() else { return glib::Propagation::Proceed };
            use gtk::gdk::Key;
            if me.editor.is_visible() {
                if key == Key::Escape {
                    me.leave_editor(|_| {});
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            // Let the search entry consume typing before interpreting calendar shortcuts.
            let typing = GtkWindowExt::focus(&me.window).is_some_and(|f| f.is::<gtk::Text>() || f.is::<gtk::TextView>() || f.is_ancestor(&me.search));
            if typing {
                if key == Key::Escape && me.search.is_ancestor(&me.window) && !me.search.text().is_empty() {
                    me.search.set_text("");
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            if state.intersects(crate::SHORTCUT) {
                if key == Key::f {
                    me.search.grab_focus();
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            if !me.search.text().trim().is_empty() {
                if key == Key::Escape { me.search.set_text(""); return glib::Propagation::Stop; }
                return glib::Propagation::Proceed;
            }
            match key {
                Key::t => {
                    me.anchor.set(me.today());
                    me.redraw();
                }
                Key::Left | Key::Page_Up => me.step(-1),
                Key::Right | Key::Page_Down => me.step(1),
                Key::d => bd.set_active(true),
                Key::w => bw.set_active(true),
                Key::m => bm.set_active(true),
                Key::y => by.set_active(true),
                Key::n => {
                    let at = me.anchor.get().at(9, 0, 0, 0);
                    let a: gtk::Widget = me.area.borrow().clone().map(|a| a.upcast()).unwrap_or_else(|| me.body.clone().upcast());
                    me.new_event(at, at + me.default_len(), false, &a, gtk::gdk::Rectangle::new(60, (9.0 * HOUR) as i32, 100, HOUR as i32));
                }
                Key::Escape => me.window.close(),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        window.add_controller(keys);
        // Clicks on the popover use a separate surface. Outside clicks dismiss only an untouched editor.
        let outside = gtk::GestureClick::new();
        outside.set_button(0);
        outside.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(&me);
        outside.connect_pressed(move |_, _, x, y| {
            if let Some(me) = w.upgrade()
                && me.editor.is_visible() && !me.has_event_edits()
                && me.window.pick(x, y, gtk::PickFlags::DEFAULT).is_some_and(|hit| hit != me.editor && !hit.is_ancestor(&me.editor))
            {
                dismiss_editor(&me.editor);
            }
            if let Some(me) = w.upgrade()
                && let Some(p) = me.open_pop.borrow_mut().take()
                && p.is_visible()
            {
                p.popdown();
            }
        });
        window.add_controller(outside);
        let g = Rc::downgrade(self);
        let weak = Rc::downgrade(&me);
        window.connect_close_request(move |_| {
            if let Some(me) = weak.upgrade() {
                if me.has_event_edits() {
                    me.leave_editor(|me| me.window.close());
                    return glib::Propagation::Stop;
                }
                dismiss_editor(&me.editor);
            }
            if let Some(g) = g.upgrade() {
                *g.windows.calendar.borrow_mut() = None;
            }
            glib::Propagation::Proceed
        });
        *self.windows.calendar.borrow_mut() = Some(me.clone());
        me.reload();
        window.present();
        let cfg = self.cfg();
        if !cal::accounts(&cfg).is_empty() || !cfg.subscriptions.is_empty() {
            me.sync();
        }
        me
    }
}

const CSS: &str = "
.calendar-month .day { border-right: 1px solid alpha(currentColor, 0.10); border-bottom: 1px solid alpha(currentColor, 0.10); padding: 2px; }
.calendar-month .day.weekend { background-color: alpha(currentColor, 0.03); }
.calendar-month .day.other .daynum { opacity: 0.4; }
.calendar-month .daynum { padding: 1px 6px; }
.calendar-month .day.chosen, .yearday.chosen, .timeline-date.chosen { background-color: alpha(@theme_selected_bg_color, 0.25); }
.calendar-month .daynum.today, .timeline-date.today, .yearday.today { box-shadow: inset 0 0 0 2px #e5484d; border-radius: 4px; font-weight: bold; }
button.timeline-date { padding: 3px; min-height: 0; }
.chip, .more { padding: 0 4px; min-height: 0; font-size: smaller; }
.chip.allday-chip { background-color: alpha(currentColor, 0.08); }
.allday { min-height: 22px; }
button.cal-action { padding: 2px 4px; min-height: 18px; min-width: 18px; }
.group { font-weight: bold; font-size: smaller; opacity: 0.7; }
.yearmonth { font-weight: bold; color: #e5484d; padding: 0 4px; min-height: 0; }
.yearday { padding: 0; min-height: 0; min-width: 0; font-size: smaller; }
.yearday.busy { font-weight: bold; text-decoration: underline; }
.inspector button.link label { color: #3584e4; text-decoration-line: underline; }
.inspector entry.title { font-size: larger; font-weight: bold; }
calendar.mini { font-size: smaller; }
";
