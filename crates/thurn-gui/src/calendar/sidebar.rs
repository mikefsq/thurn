use super::*;

impl CalendarWin {
    pub(super) fn show_calendar(&self, id: i64, visible: bool) {
        if let Some(g) = self.gui() && let Err(e) = g.store.set_calendar_visible(id, visible) {
            g.set_status(&format!("Could not save calendar visibility: {e}"), true);
        }
        #[cfg(target_os = "linux")]
        if let Some(g) = self.gui() { crate::calendar_bus::changed(&g); }
        if let Some(g) = self.gui() { g.refresh_tasks(); }
        if visible { self.hidden.borrow_mut().remove(&id); }
        else { self.hidden.borrow_mut().insert(id); }
    }

    pub(super) fn calendar_label(&self, c: &Calendar) -> String {
        let account = if c.is_subscription() { "Subscription".into() } else { self.account_label(&c.account) };
        format!("{} ({account})", c.display_label())
    }

    pub(super) fn fill_side(self: &Rc<Self>) {
        let b = &self.side_cals;
        crate::dialogs::clear_box(b);
        let cals = self.cals.borrow().clone();
        let Some(g) = self.gui() else { return };
        let cfg = g.cfg();
        let mut groups: Vec<String> = cal::accounts(&cfg).into_iter().map(|a| a.name).collect();
        for c in &cals {
            if !c.is_subscription() && !groups.contains(&c.account) {
                groups.push(c.account.clone());
            }
        }
        if cals.iter().any(Calendar::is_subscription) {
            groups.push(cal::SUBSCRIPTIONS.into());
        }
        for group in groups {
            let title = if group == cal::SUBSCRIPTIONS { "Subscriptions".to_string() } else { self.account_label(&group) };
            let account = cfg.pim_account(&group).ok().filter(|_| group != thurn_core::config::LOCAL_PIM);
            let rows = self.account_section(b, &group, &title, account.as_ref());
            let sharing = account.as_ref().is_some_and(|a| a.jmap_calendars());
            // Task-only collections appear in the separate Tasks panel.
            for c in cals.iter().filter(|c| c.account == group && c.has_events()) {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                let check = gtk::CheckButton::new();
                check.set_active(!self.hidden.borrow().contains(&c.id));
                check.set_tooltip_text(Some("Show or hide events. Hiding does not change sync or reminder settings."));
                check.update_property(&[gtk::accessible::Property::Label(&format!("Show {}", c.name))]);
                let rgba = rgba_of(c);
                let dot = gtk::Label::new(None);
                dot.set_markup(&format!("<span foreground=\"{}\" size=\"large\">●</span>", hex(&rgba)));
                row.append(&check);
                row.append(&dot);
                let name = gtk::Label::builder().label(c.display_label()).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
                row.append(&name);
                if c.is_subscription() {
                    let refresh = cal::subscription(&cfg, c).and_then(|s| s.refresh.as_deref()).unwrap_or("1h");
                    row.append(&gtk::Label::builder().label(format!("Read only · {refresh}")).tooltip_text("Feed refresh interval")
                        .css_classes(["dim", "caption"]).build());
                } else if c.readonly {
                    row.append(&gtk::Label::builder().label("read only").css_classes(["dim", "caption"]).build());
                }
                let hint = if c.is_local() || c.is_subscription() { c.name.clone() }
                    else { format!("{}\n{}", c.display_label(), c.details.access_label()) };
                name.set_tooltip_text(Some(&hint));
                if sharing {
                    let button = gtk::Button::builder().child(&sharing::person_icon())
                        .tooltip_text("Calendar sharing and access").css_classes(["flat", "cal-action"]).build();
                    let (weak, calendar) = (Rc::downgrade(self), c.clone());
                    button.connect_clicked(move |_| {
                        if let Some(me) = weak.upgrade() { me.sharing(&calendar); }
                    });
                    row.append(&button);
                }
                let (w, id) = (Rc::downgrade(self), c.id);
                check.connect_toggled(move |b| {
                    if let Some(me) = w.upgrade() {
                        me.show_calendar(id, b.is_active());
                        me.fill_tasks();
                        me.redraw();
                    }
                });
                let menu = gtk::GestureClick::new();
                menu.set_button(3);
                let (w, c2, r2) = (Rc::downgrade(self), c.clone(), row.downgrade());
                menu.connect_pressed(move |_, _, x, y| {
                    if let (Some(me), Some(r2)) = (w.upgrade(), r2.upgrade()) {
                        me.calendar_menu(&c2, &r2, x, y);
                    }
                });
                row.add_controller(menu);
                rows.append(&row);
            }
        }
    }

    pub(super) fn calendar_menu(self: &Rc<Self>, c: &Calendar, at: &gtk::Box, x: f64, y: f64) {
        let pop = gtk::Popover::new();
        pop.set_has_arrow(false);
        let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let item = |label: &str| {
            let x = gtk::Button::with_label(label);
            x.add_css_class("flat");
            if let Some(l) = x.child().and_downcast::<gtk::Label>() {
                l.set_xalign(0.0);
            }
            x
        };
        let info = item("Get Info…");
        let del = item(if c.is_subscription() { "Unsubscribe…" } else { "Delete Calendar…" });
        let new = item("New Calendar…");
        let sub = item("New Subscription…");
        b.append(&info);
        if self.gui().is_some_and(|g| g.cfg().pim_account(&c.account).is_ok_and(|a| a.jmap_calendars())) {
            let share = item("Sharing…");
            let (weak, calendar, pop) = (Rc::downgrade(self), c.clone(), pop.clone());
            share.connect_clicked(move |_| {
                pop.popdown();
                if let Some(me) = weak.upgrade() { me.sharing(&calendar); }
            });
            b.append(&share);
        }
        b.append(&del);
        b.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        b.append(&new);
        b.append(&sub);
        if !c.can_delete() && !c.is_subscription() {
            del.set_sensitive(false);
        }
        pop.set_child(Some(&b));
        let (at, rect) = anchor(at.upcast_ref(), gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1));
        crate::dialogs::attach_popover(&pop, &at, Some(&rect));
        self.track(&pop);
        let (w, c2, p2) = (Rc::downgrade(self), c.clone(), pop.clone());
        info.connect_clicked(move |_| {
            p2.popdown();
            if let Some(me) = w.upgrade() {
                me.calendar_info(&c2);
            }
        });
        let (w, c2, p2) = (Rc::downgrade(self), c.clone(), pop.clone());
        del.connect_clicked(move |_| {
            p2.popdown();
            if let Some(me) = w.upgrade() {
                me.calendar_delete(&c2);
            }
        });
        let (w, p2) = (Rc::downgrade(self), pop.clone());
        new.connect_clicked(move |_| {
            p2.popdown();
            if let Some(me) = w.upgrade() {
                me.new_calendar();
            }
        });
        let (w, p2) = (Rc::downgrade(self), pop.clone());
        sub.connect_clicked(move |_| {
            p2.popdown();
            if let Some(me) = w.upgrade() {
                me.new_subscription();
            }
        });
        pop.popup();
    }
}

impl CalendarWin {
    /// Track the active popover so an outside click can dismiss it.
    pub(super) fn track(&self, pop: &gtk::Popover) {
        if let Some(old) = self.open_pop.replace(Some(pop.clone()))
            && old != *pop
        {
            old.popdown();
        }
    }

    /// The Tasks panel's list: not done (by due date), then done if shown.
    pub(super) fn fill_tasks(self: &Rc<Self>) {
        let l = &self.tasks_list;
        l.remove_all();
        let today = self.today();
        let show_done = self.tasks_done.is_active();
        let Some(g) = self.gui() else { return };
        let cals = self.cals.borrow();
        let lists: Vec<_> = cals.iter().filter(|c| c.has_tasks() && c.tasks_visible(&g.store).unwrap_or(false)).collect();
        let ids: Vec<_> = lists.iter().map(|c| c.task_list_id()).collect();
        let mut names = vec!["All Tasks".to_owned()];
        names.extend(lists.iter().map(|c| self.calendar_label(c)));
        let scope = self.task_scope.get();
        let selected = scope.map_or(0, |id| ids.iter().position(|i| *i == id).map_or_else(|| {
            names.push("List unavailable".to_owned());
            names.len() - 1
        }, |i| i + 1));
        self.updating_lists.set(true);
        let unchanged = self.task_lists.model().and_downcast::<gtk::StringList>().is_some_and(|model| {
            model.n_items() as usize == names.len() && names.iter().enumerate().all(|(i, name)| model.string(i as u32).as_deref() == Some(name.as_str()))
        });
        if !unchanged {
            self.task_lists.set_model(Some(&gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>())));
        }
        self.task_lists.set_selected(selected as u32);
        self.updating_lists.set(false);
        self.task_lists.set_visible(!lists.is_empty() || scope.is_some());
        *self.task_list_ids.borrow_mut() = ids;
        match self.task_target(&g, &cals) {
            Ok(c) => {
                self.task_destination.set_text(&format!("New tasks in {}", self.calendar_label(c)));
                self.new_task.set_visible(true);
            }
            Err(e) => {
                self.task_destination.set_text(&e.to_string());
                self.new_task.set_visible(false);
            }
        }
        if !cals.iter().any(Calendar::can_create_task) {
            let add = gtk::Button::with_label("Create Local Task List…");
            let weak = Rc::downgrade(self);
            add.connect_clicked(move |_| if let Some(me) = weak.upgrade() { me.calendar_dialog(true, cal::CollectionKind::Tasks); });
            l.append(&add);
        }
        let visible: Vec<_> = lists.into_iter().filter(|c| scope.is_none_or(|id| c.task_list_id() == id)).cloned().collect();
        let tasks = cal::tasks(&visible, &self.task_objects.borrow());
        drop(cals);
        let parents: HashSet<_> = tasks.iter().filter_map(|t| Some((t.calendar, t.parent.clone()?))).collect();
        for t in tasks.into_iter().filter(|t| show_done || !(t.done || t.cancelled)) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row.set_margin_top(2);
            row.set_margin_bottom(2);
            row.set_margin_start((t.depth.min(8)*14) as i32);
            let check = gtk::CheckButton::new();
            check.set_active(t.done);
            let Some(list) = self.calendar(t.calendar) else { continue };
            if let Err(reason) = t.check_change(&list, cal::TaskChange::SetDone(!t.done)) {
                check.set_sensitive(false);
                row.set_tooltip_text(Some(&reason.to_string()));
            }
            row.append(&check);
            let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let title = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).build();
            title.set_markup(&format!(
                "<span foreground=\"{}\">●</span> {}",
                hex(&self.colour_of(t.calendar)),
                if t.cancelled { format!("Cancelled · {}", glib::markup_escape_text(&t.summary)) } else if t.done { format!("<s>{}</s>", glib::markup_escape_text(&t.summary)) } else { glib::markup_escape_text(&t.summary).to_string() }
            ));
            text.append(&title);
            if let Some(action) = t.pending_action() {
                text.append(&gtk::Label::builder().xalign(0.0).label(format!("Pending {action}")).build());
            }
            if let Some(d) = t.due() {
                let late = !t.done && !t.cancelled && d.date() < today;
                let when = if t.due_has_time() { d.strftime(&format!("%a %-d %b {}", hm())).to_string() } else { d.strftime("%a %-d %b").to_string() };
                let l2 = gtk::Label::builder().xalign(0.0).css_classes(["caption"]).build();
                l2.set_markup(&if late { format!("<span foreground=\"#e5484d\">due {when}</span>") } else { format!("<span alpha=\"60%\">due {when}</span>") });
                text.append(&l2);
            }
            let open = gtk::Button::builder().child(&text).hexpand(true).css_classes(["flat"]).tooltip_text("Open in Tasks").build();
            let weak = Rc::downgrade(&g);
            let id = t.binding.id.to_string();
            open.connect_clicked(move |_| if let Some(g) = weak.upgrade() { g.tasks_window().reveal(&id); });
            row.append(&open);
            let (w, t2) = (Rc::downgrade(self), t.clone());
            check.connect_toggled(move |c| {
                let Some(me) = w.upgrade() else { return };
                let done = c.is_active();
                me.change_task(t2.clone(), cal::TaskChange::SetDone(done));
            });
            if t.check_change(&list, cal::TaskChange::Delete).is_err() {
                l.append(&row);
                continue;
            }
            let has_children = parents.contains(&(t.calendar, t.binding.uid.clone()));
            let menu = gtk::GestureClick::new();
            menu.set_button(3);
            let (w, r2) = (Rc::downgrade(self), row.downgrade());
            menu.connect_pressed(move |_, _, x, y| {
                let (Some(me), Some(row)) = (w.upgrade(), r2.upgrade()) else { return };
                let task = t.clone();
                me.menu(row.upcast_ref(), x, y, vec![(if has_children { "Manage Subtree…" } else { "Delete Task" }, Box::new(move |me: &Rc<CalendarWin>| {
                    if has_children {
                        if let Some(g) = me.gui() { g.tasks_window().reveal(&task.binding.id.to_string()); }
                    } else { me.change_task(task.clone(), cal::TaskChange::Delete); }
                }) as Box<dyn Fn(&Rc<CalendarWin>)>)]);
            });
            row.add_controller(menu);
            l.append(&row);
        }
        if l.first_child().is_none() {
            l.append(&gtk::Label::builder().label("No tasks.").css_classes(["dim"]).margin_top(10).build());
        }
    }

    fn change_task(self: &Rc<Self>, task: cal::Task, change: cal::TaskChange) {
        let (Some(g), Some(calendar)) = (self.gui(), self.calendar(task.calendar)) else { return };
        let Ok(acct) = g.cfg().pim_account(&calendar.account) else { return };
        let paths = g.paths.clone();
        let cfg = g.cfg();
        let (action, result) = match change {
            cal::TaskChange::SetDone(true) => ("Saving", "Done:"),
            cal::TaskChange::SetDone(false) => ("Saving", "Reopened"),
            cal::TaskChange::Delete => ("Deleting", "Deleted"),
        };
        self.run(action, move || {
            if calendar.is_local() {
                let store = thurn_core::store::Store::open_reader(&paths).map_err(|e| e.to_string())?;
                let workflow = cal::Workflow::read(&store, &calendar, &task).map_err(|e| e.to_string())?;
                let item = cal::TaskItem { task: task.clone(), workflow };
                cal::save_tasks(&paths, &cfg, &[cal::TaskAction::Change(Box::new(item), change)]).map(drop)
            } else {
                thurn_core::send::block_on(cal::change_task(&acct, &paths, &calendar, &task, change))
            }
                .map(|_| format!("{result} {}", task.summary)).map_err(|e| format!("{e:#}"))
        });
    }

    fn task_target<'a>(&self, g: &Gui, cals: &'a [Calendar]) -> anyhow::Result<&'a Calendar> {
        let c = if let Some(id) = self.task_scope.get() {
            let c = cals.iter().find(|c| c.task_list_id() == id)
                .ok_or_else(|| anyhow::anyhow!("List unavailable. Choose another list."))?;
            anyhow::ensure!(c.can_create_task(), "Read only. Choose a writable list to add tasks.");
            c
        } else { cal::CollectionKind::Tasks.destination(&g.cfg(), cals)? };
        anyhow::ensure!(c.tasks_visible(&g.store)?, "List hidden. Show it or choose another list.");
        Ok(c)
    }

    pub(super) fn add_task(self: &Rc<Self>, title: &str) {
        let title = title.trim().to_string();
        if title.is_empty() { return; }
        let Some(g) = self.gui() else { return };
        let calendar = match self.task_target(&g, &self.cals.borrow()) {
            Ok(c) => c.clone(),
            Err(e) => return self.status.set_text(&e.to_string()),
        };
        self.new_task.set_text("");
        let Ok(acct) = g.cfg().pim_account(&calendar.account) else { return };
        let paths = g.paths.clone();
        self.run("Adding the task", move || {
            thurn_core::send::block_on(cal::create_task(&acct, &paths, &calendar, &title, None)).map(|_| format!("Added {title}")).map_err(|e| format!("{e:#}"))
        });
    }
}
