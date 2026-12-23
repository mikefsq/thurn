//! The same management surface is available from the calendar and task panel.
use super::*;
use cal::CollectionKind::{Events, Tasks};
use sharing::{details, label, panel};

impl CalendarWin {
    pub(crate) fn manage_collections(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        let cfg = g.cfg();
        let (dialog, body) = panel(&self.window, "Manage Calendars and Lists");
        dialog.set_default_size(680, 520);
        crate::dialogs::clear_box(&body);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        for (title, kind) in [("New Calendar…", Events), ("New Task List…", Tasks)] {
            let button = gtk::Button::with_label(title);
            let (weak, dlg) = (Rc::downgrade(self), dialog.downgrade());
            button.connect_clicked(move |_| {
                if let Some(d) = dlg.upgrade() { d.close(); }
                if let Some(me) = weak.upgrade() { me.calendar_dialog(false, kind); }
            });
            actions.append(&button);
        }
        body.append(&actions);
        let accounts = cal::accounts(&cfg);
        let work=match g.store.task_operations(None) {
            Ok(work)=>work,
            Err(e)=>{body.append(&label(&e.to_string()));Vec::new()}
        };
        if !work.is_empty(){
            let title=label("Pending task changes");
            title.add_css_class("heading");
            body.append(&title);
        }
        for op in work {
            let row=gtk::Box::new(gtk::Orientation::Horizontal,8);
            let caption=format!("{} · {} · {}",cfg.account_label(&op.account),op.action(),op.state);
            let summary=op.draft.as_ref().or(op.original.as_ref()).and_then(|s|cal::parse_ical(s))
                .and_then(|r|r.children_named("VTODO").find(|t|t.text("UID")==op.uid).map(|t|t.text("SUMMARY"))).unwrap_or_default();
            let preview=gtk::Expander::builder().label(format!("{summary} · {caption}")).hexpand(true).build();
            let raw=label(&format!("Original\n{}\n\nLocal change\n{}",op.original.as_deref().unwrap_or("New task"),op.draft.as_deref().unwrap_or("Delete task")));
            raw.set_selectable(true);
            raw.set_wrap_mode(gtk::pango::WrapMode::Char);
            preview.set_child(Some(&raw));
            row.append(&preview);
            if op.state!="sending" {
                let cancel=gtk::Button::with_label(if op.state=="pending"{"Undo"}else{"Discard…"});
                cancel.set_valign(gtk::Align::Start);
                let (weak,dlg)=(Rc::downgrade(self),dialog.downgrade());
                cancel.connect_clicked(move |_| {
                    let Some(dialog)=dlg.upgrade() else{return};
                    let (weak,dlg,id)=(weak.clone(),dlg.clone(),op.id.clone());
                    crate::dialogs::confirm(&dialog,"Discard the saved task change?",
                        "This removes the local change. Any change already accepted by the server will remain.","Discard",move||{
                            let Some(me)=weak.upgrade() else{return};
                            let Some(g)=me.gui() else{return};
                            if let Err(e)=g.store.discard_task_operation(&id){
                                gtk::AlertDialog::builder().message(e.to_string()).build().show(Some(&me.window));
                                return;
                            }
                            if let Some(d)=dlg.upgrade(){d.close();}
                            me.reload();
                        });
                });
                row.append(&cancel);
            }
            body.append(&row);
        }
        if let Ok(history)=g.store.task_history() && !history.is_empty(){
            let recent=gtk::Expander::builder().label("Recent synced task changes").build();
            let rows=gtk::Box::new(gtk::Orientation::Vertical,4);
            for h in history{
                let row=gtk::Box::new(gtk::Orientation::Horizontal,8);
                let text=label(&format!("{} · {} · {}",h.summary(),cfg.account_label(&h.account),h.action()));
                text.set_hexpand(true);
                row.append(&text);
                let undo=gtk::Button::with_label("Undo…");
                let (weak,dlg)=(Rc::downgrade(self),dialog.downgrade());
                undo.connect_clicked(move |_| {
                    let Some(dialog)=dlg.upgrade() else{return};
                    let (weak,dlg,id,key)=(weak.clone(),dlg.clone(),h.id.clone(),h.account.clone());
                    crate::dialogs::confirm(&dialog,"Undo synced task change?",
                        "This sends a new change to the provider. If the task has changed, undo will stop.","Undo",move||{
                            let Some(me)=weak.upgrade() else{return};
                            let Some(g)=me.gui() else{return};
                            let Ok(a)=g.cfg().pim_account(&key) else{return};
                            let paths=g.paths.clone();
                            if let Some(d)=dlg.upgrade(){d.close();}
                            me.run("Undoing task change",move||thurn_mail::send::block_on(cal::undo_task_change(&a,&paths,&id))
                                .map(|_|"Task change undone".to_string()).map_err(|e|format!("{e:#}")));
                        });
                });
                row.append(&undo);
                rows.append(&row);
            }
            recent.set_child(Some(&rows));
            body.append(&recent);
        }
        for account in accounts.iter().filter(|a|a.calendars_enabled()) {
            let button = gtk::Button::with_label(&format!("Browse {}…", account.label()));
            let (weak, dlg, key) = (Rc::downgrade(self), dialog.downgrade(), account.name.clone());
            button.connect_clicked(move |_| {
                if let Some(d) = dlg.upgrade() { d.close(); }
                if let Some(me) = weak.upgrade() { me.browse(&key); }
            });
            body.append(&button);
        }
        let calendars = match cal::configured_calendars(&g.store,&cfg) {
            Ok(cals) => cals,
            Err(e) => return body.append(&label(&e.to_string())),
        };
        for (kind, key, text) in [(Events, &cfg.calendar.default_calendar, "event calendar"), (Tasks, &cfg.calendar.default_task_list, "task list")] {
            if key.is_some() && kind.destination(&cfg, &self.cals.borrow()).is_err() {
                body.append(&label(&format!("Default {text} unavailable. Choose a new default below.")));
            }
        }
        for heading in ["Calendars", "Task Lists", "Shared", "Subscriptions"] {
            let section = gtk::Box::new(gtk::Orientation::Vertical, 10);
            for c in &calendars {
                let group = if c.is_subscription() {
                    if cal::subscription(&cfg, c).is_none() { continue; }
                    "Subscriptions"
                } else if !c.is_local() && !accounts.iter().any(|a| a.name == c.account) {
                    continue;
                } else if c.delegated || c.details.owned == Some(false) {
                    "Shared"
                } else if c.has_tasks() && !c.has_events() {
                    "Task Lists"
                } else { "Calendars" };
                if group == heading { self.collection_row(&dialog, &section, c); }
            }
            if section.first_child().is_some() {
                let title = label(heading);
                title.add_css_class("heading");
                body.append(&title);
                body.append(&section);
            }
        }
    }

    fn collection_row(self: &Rc<Self>, dialog: &gtk::Window, body: &gtk::Box, c: &Calendar) {
        let Some(g) = self.gui() else { return };
        let cfg = g.cfg();
        let sync = if c.is_local() { "Local" } else if !c.sync_enabled { "Paused" }
            else if c.details.subscribed == Some(false) { "Not subscribed" }
            else if c.details.rights.read == Some(false) { "No access" } else { "Sync enabled" };
        let owner = if c.details.owned == Some(true) { "You" } else {
            c.details.owner.as_deref().or(c.remote_label()).unwrap_or("Unknown")
        };
        let note = if c.is_local() || c.is_subscription() { format!("{} · {sync}", c.contents()) }
            else { format!("{} · {sync} · Owner {owner}\n{}", c.contents(), c.details.access_label()) };
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        head.append(&details(&self.calendar_label(c), &note));
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let action = |row: &gtk::Box, title: &str, run: fn(&Rc<Self>, &Calendar)| {
            let b = gtk::Button::builder().label(title).valign(gtk::Align::Center).build();
            let (weak, dlg, c) = (Rc::downgrade(self), dialog.downgrade(), c.clone());
            b.connect_clicked(move |_| {
                if let Some(d) = dlg.upgrade() { d.close(); }
                if let Some(me) = weak.upgrade() { run(&me, &c); }
            });
            row.append(&b);
        };
        action(&head, "Info…", Self::calendar_info);
        if !c.is_local() && !c.is_subscription() && !c.details.service.native_tasks() {
            action(&head, "Sharing…", Self::sharing);
        }
        if c.can_delete() || c.is_subscription() {
            action(&head, if c.is_subscription() { "Unsubscribe…" }
                else if c.has_tasks() && !c.has_events() { "Delete List…" } else { "Delete Calendar…" }, Self::calendar_delete);
        }
        body.append(&head);
        if c.has_events() && c.has_tasks() {
            body.append(&label("Sharing or deleting this calendar affects both events and tasks."));
        }
        for (kind, title, default) in [(Events, "Show events", "Default calendar"), (Tasks, "Show tasks", "Default task list")] {
            if (kind == Events && !c.has_events()) || (kind == Tasks && !c.has_tasks()) { continue; }
            let check = gtk::CheckButton::with_label(title);
            check.set_active(if kind == Events { c.visible } else { c.tasks_visible(&g.store).unwrap_or(false) });
            let (weak, cal) = (Rc::downgrade(self), c.clone());
            check.connect_toggled(move |b| {
                let Some(me) = weak.upgrade() else { return };
                let Some(g) = me.gui() else { return };
                if kind == Events { me.show_calendar(cal.id, b.is_active()); }
                else if let Err(e) = cal.show_tasks(&g.store, b.is_active()) {
                    return me.status.set_text(&e.to_string());
                }
                #[cfg(target_os = "linux")]
                crate::calendar_bus::changed(&g);
                me.reload();
            });
            buttons.append(&check);
            if kind.writable(c) {
                let saved = if kind == Tasks { &cfg.calendar.default_task_list } else { &cfg.calendar.default_calendar };
                let active = saved.as_deref() == Some(&c.preference_key());
                let button = gtk::Button::builder().label(if active { format!("✓ {default}") } else { default.into() })
                    .sensitive(!active).tooltip_text("Use as the default in Thurn only").build();
                let (weak, dlg, c) = (Rc::downgrade(self), dialog.downgrade(), c.clone());
                button.connect_clicked(move |_| {
                    let Some(me) = weak.upgrade() else { return };
                    let Some(g) = me.gui() else { return };
                    if let Some(d) = dlg.upgrade() { d.close(); }
                    let (paths, c) = (g.paths.clone(), c.clone());
                    me.run_config("Saving default", move || kind.set_default(&paths, &c)
                        .map(|_| format!("Saved default · {}", c.name)).map_err(|e| format!("{e:#}")));
                });
                buttons.append(&button);
            }
        }
        body.append(&buttons);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        if !c.is_local() && !c.is_subscription() {
            action(&buttons, if c.sync_enabled { "Pause Sync…" } else { "Resume Sync" }, Self::toggle_sync);
            if c.details.service == cal::Service::Jmap && c.details.subscribed.is_some() {
                action(&buttons, if c.details.subscribed == Some(true) { "Unsubscribe…" } else { "Subscribe…" }, Self::toggle_membership);
            } else if (c.delegated || c.details.owned == Some(false)) && cfg.pim_account(&c.account).is_ok_and(|a| cal::google_dav(&a)) {
                action(&buttons, "Remove from Google Calendar…", Self::toggle_membership);
            }
        }
        if c.details.service == cal::Service::Jmap && c.can_add() && c.details.default_calendar != Some(true) {
            action(&buttons, "Set Provider Default…", Self::provider_default);
        }
        if buttons.first_child().is_some() { body.append(&buttons); }
        body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    }

    fn provider_default(self: &Rc<Self>, c: &Calendar) {
        let (weak, c) = (Rc::downgrade(self), c.clone());
        gtk::AlertDialog::builder().message(format!("Make {} the provider default?", self.calendar_label(&c)))
            .detail("This changes the default on the server for other clients too. Thurn’s own selection is separate.")
            .buttons(["Cancel", "Set Default"]).cancel_button(0).default_button(0).build()
            .choose(Some(&self.window), gio::Cancellable::NONE, move |answer| {
                let (Ok(1), Some(me)) = (answer, weak.upgrade()) else { return };
                let Some(g) = me.gui() else { return };
                let Ok(a) = g.cfg().pim_account(&c.account) else { return };
                let paths = g.paths.clone();
                me.run("Changing provider default", move || thurn_mail::send::block_on(cal::set_provider_default(&a, &paths, &c))
                    .map(|_| format!("Provider default · {}", c.name)).map_err(|e| format!("{e:#}")));
            });
    }
}

impl CalendarWin {
    fn toggle_sync(self: &Rc<Self>, c: &Calendar) {
        let c = c.clone();
        self.leave_editor(move |me| {
            let Some(g) = me.gui() else { return };
            let Ok(a) = g.cfg().pim_account(&c.account) else { return };
            let paths = g.paths.clone();
            let pause = c.sync_enabled;
            let weak = Rc::downgrade(me);
            let change = move || {
                let Some(me) = weak.upgrade() else { return };
                me.run("Updating sync", move || {
                    let store = thurn_store::store::Store::open(&paths).map_err(|e| e.to_string())?;
                    store.set_calendar_sync(&c, !c.sync_enabled).map_err(|e| e.to_string())?;
                    if c.sync_enabled { return Ok(format!("Sync paused · {}", c.name)); }
                    thurn_mail::send::block_on(cal::sync(&a, &paths)).map_err(|e| format!("Sync enabled. Refresh failed. {e:#}"))?;
                    Ok(format!("Sync resumed · {}", c.name))
                });
            };
            if !pause { return change(); }
            gtk::AlertDialog::builder().message("Pause sync on this device?")
                .detail("Hide this collection and stop reminders here. Your subscription, shared access and other devices stay unchanged.")
                .buttons(["Cancel", "Pause Sync"]).cancel_button(0).default_button(0).build()
                .choose(Some(&me.window), gio::Cancellable::NONE, move |answer| if answer == Ok(1) { change(); });
        });
    }

    fn toggle_membership(self: &Rc<Self>, c: &Calendar) {
        let Some(g) = self.gui() else { return };
        let Ok(a) = g.cfg().pim_account(&c.account) else { return };
        let (paths, c) = (g.paths.clone(), c.clone());
        let join = c.details.subscribed == Some(false);
        self.confirm_membership(self.calendar_label(&c), join, move ||
            thurn_mail::send::block_on(cal::change_membership(&a, &paths, &c, join)));
    }

    pub(super) fn confirm_membership(self: &Rc<Self>, name: String, join: bool, change: impl FnOnce() -> anyhow::Result<()> + Send + 'static) {
        self.leave_editor(move |me| {
            let action = if join { "Subscribe" } else { "Unsubscribe" };
            let weak = Rc::downgrade(me);
            gtk::AlertDialog::builder().message(format!("{action} · {name}?"))
                .detail(if join { "Add this calendar to your provider account. Local sync preferences are preserved." }
                    else { "Remove this calendar from your subscriptions on all devices. Its contents and access grants remain. Leaving the last calendar can hide a shared account. Use Browse or your provider’s calendar settings to add it again." })
                .buttons(["Cancel", action]).cancel_button(0).default_button(0).build()
                .choose(Some(&me.window), gio::Cancellable::NONE, move |answer| {
                    let (Ok(1), Some(me)) = (answer, weak.upgrade()) else { return };
                    me.run("Updating subscription", move || change()
                        .map(|_| format!("Subscription updated · {name}")).map_err(|e| format!("{e:#}")));
                });
        });
    }
}
