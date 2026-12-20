use super::*;

impl CalendarWin {
    /// Runs a server call on a thread, then reloads from the cache.
    pub(super) fn run(self: &Rc<Self>, what: &str, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
        self.run_job(what, None, None, false, job);
    }

    pub(super) fn run_config(self: &Rc<Self>, what: &str, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
        self.run_job(what, None, None, true, job);
    }

    // Only dismiss the editor which submitted this operation, and only on success.
    pub(super) fn run_edit(self: &Rc<Self>, what: &str, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
        self.run_edit_then(what, None, job);
    }

    pub(super) fn run_edit_then(self: &Rc<Self>, what: &str, after: AfterSave, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
        let Some(form) = self.editor.child().filter(|w| w.is_sensitive()) else { return };
        form.set_sensitive(false);
        self.run_job(what, Some(form), after, false, job);
    }

    pub(super) fn current(&self) -> bool {
        self.gui().is_some_and(|g| g.windows.calendar.borrow().as_deref().is_some_and(|w| std::ptr::eq(w,self)))
    }

    pub(super) fn run_job(self: &Rc<Self>, what: &str, form: Option<gtk::Widget>, after: AfterSave, config_changed: bool, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
        if self.jobs.begin_or_queue() {
            let what = what.to_owned();
            self.jobs.enqueue(Box::new(move |me| me.run_job(&what, form, after, config_changed, job)));
            return;
        }
        if self.current() { self.status.set_text(&format!("{what}…")); }
        let me = Rc::clone(self);
        glib::spawn_future_local(async move {
            let result = crate::jobs::work("calendar", job).await.and_then(|r| r);
            let mut reload = !config_changed;
            if let Some(g) = me.gui() {
                g.engine.pim_sync_finished();
                // The file write can succeed even when the subsequent feed fetch fails.
                if config_changed {
                    let before = g.cfg();
                    g.reload_config().await;
                    // A concurrent save may have published the subscription before
                    // its feed arrived. Only then is the cache still due a refresh.
                    reload = result.is_ok() && before.subscriptions == g.cfg().subscriptions;
                } else {
                    g.refresh_invitations();
                    g.refresh_sidebar(crate::sidebar::Tab::Calendar);
                }
                match &result {
                    Err(e) => { g.record_activity(e, true); g.set_status(e, true); }
                    Ok(text) if !me.current() => g.set_status(text, false),
                    _ => {}
                }
                if reload && !me.current() && let Some(win) = g.windows.calendar.borrow().clone() { win.reload(); }
            }
            if me.current() {
                let mut resume = after.filter(|_| result.is_ok());
                if let Some(form) = form {
                    form.set_sensitive(true);
                    if result.is_ok() && me.editor.child().as_ref() == Some(&form) {
                        dismiss_editor(&me.editor);
                    } else { resume = None; }
                }
                if reload { me.reload(); }
                me.status.set_text(result.as_deref().unwrap_or_default());
                if let Some(next) = resume { next(&me); }
                if let Err(e) = result {
                    gtk::AlertDialog::builder().message("Calendar operation failed").detail(&e).build().show(Some(&me.window));
                }
            }
            me.jobs.complete(&me);
        });
    }

    pub fn sync(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        let cfg = g.cfg();
        if cal::accounts(&cfg).is_empty() && cfg.subscriptions.is_empty() {
            self.reload();
            self.status.set_text("Local calendars are saved on this computer.");
            return;
        }
        g.calendar_sync.request();
        self.status.set_text(if g.connectivity.network.online() { "Syncing…" } else { "Offline · Sync will resume on reconnect" });
    }
}

impl Gui {
    /// Sync calendar data and subscribed feeds in the background. Report failures in Activity.
    pub(crate) fn start_calendar_sync(self: &Rc<Self>) {
        let g = Rc::downgrade(self);
        if let Some(timer) = self.calendar_timer.take() { timer.remove(); }
        let minutes = self.cfg().calendar.sync_minutes.unwrap_or(15).max(1);
        let timer = glib::timeout_add_local(std::time::Duration::from_secs(minutes * 60), move || {
            let Some(g) = g.upgrade() else { return glib::ControlFlow::Break };
            g.invite_check_due.set(true);
            g.calendar_sync.request();
            glib::ControlFlow::Continue
        });
        self.calendar_timer.replace(Some(timer));
    }

    /// One calendar sync (and, after it, invitations applied if that's
    /// on, and answers given on another device found).
    pub(crate) fn refresh_calendar_if_due(self: &Rc<Self>) {
        if self.windows.calendar.borrow().as_ref().is_some_and(|w| w.jobs.busy()) || !self.calendar_sync.start() { return; }
        {
            let g = self.clone();
            let (cfg, paths) = (g.cfg(), g.paths.clone());
            let accounts = g.calendar_sync.take_accounts();
            if cal::accounts(&cfg).is_empty() && cfg.subscriptions.is_empty() {
                g.calendar_sync.finish(false);
                return;
            }
            let network = g.connectivity.network.clone();
            let check_invites = g.invite_check_due.replace(false);
            let w = Rc::downgrade(&g);
            crate::jobs::run("calendar-sync", move || {
                let mut out = vec![];
                let mut retry = false;
                let mut batch = crate::tools::PimBatch::default();
                for a in cal::accounts(&cfg) {
                    if !accounts.is_empty() && !accounts.contains(&a.name) { continue; }
                    if !network.online() { retry = true; break; }
                    let result = thurn_core::send::block_on(network.read(cal::sync(&a, &paths)));
                    retry |= batch.add(a.name, result);
                }
                if accounts.is_empty() && network.online() && let Ok(now) = Config::load(&paths.config_file)
                    && !now.subscriptions.is_empty()
                {
                    match thurn_core::send::block_on(network.read(cal::sync_subscriptions(&now, &paths, false))) {
                        Ok(n) if n > 0 => out.push((format!("calendar subscriptions: {n} changed"), false)),
                        Ok(_) => {}
                        Err(e) if thurn_core::sync::network::interrupted(&e) => retry = true,
                        Err(e) => out.push((format!("calendar subscriptions: {e:#}"), true)),
                    }
                }
                // Settings may have changed since the window opened.
                let now = Config::load(&paths.config_file).map(std::sync::Arc::new).unwrap_or(cfg);
                let mut elsewhere = vec![];
                if check_invites && network.online() {
                    match thurn_core::send::block_on(invite::auto_apply(&now, &paths)) {
                        Ok(done) => out.extend(done.into_iter().map(|m| (format!("calendar: applied: {m}"), false))),
                        Err(e) if thurn_core::sync::network::interrupted(&e) => retry = true,
                        Err(e) => out.push((format!("calendar: applying invitations: {e:#}"), true)),
                    }
                    elsewhere = invite::answered_elsewhere(&now, &paths).unwrap_or_default();
                }
                Ok((out, elsewhere, retry, batch))
            }, move |result| {
                let Some(g) = w.upgrade() else { return };
                // This job also reconciles native tasks and queued task edits.
                // Its worker has dropped response bodies on both success and failure.
                g.engine.pim_sync_finished();
                let (mut lines, elsewhere, retry, batch) = result.unwrap_or_else(|e| (vec![(e, true)], vec![], false, Default::default()));
                g.calendar_sync.finish(retry);
                if retry && check_invites { g.invite_check_due.set(true); }
                for (l, err) in &lines {
                    g.record_activity(l, *err);
                }
                batch.finish(&g, crate::tools::Service::Calendar, &mut lines);
                let win = g.windows.calendar.borrow().clone();
                if win.is_none() { g.refresh_tasks(); }
                if let Some(tasks) = g.windows.tasks.borrow().as_ref() {
                    tasks.sync_status(crate::connectivity::refresh_status(&lines, retry, g.connectivity.network.online()));
                }
                if let Some(win) = win {
                    win.reload();
                    win.status.set_text(crate::connectivity::refresh_status(&lines, retry, g.connectivity.network.online()));
                }
                g.refresh_invitations();
                g.refresh_sidebar(crate::sidebar::Tab::Calendar);
                g.ask_elsewhere(elsewhere);
            });
        }
    }

    /// Answers you gave on another device: send them from the address the
    /// invitation came to? (Asked once per run each; "Later" asks again
    /// next time thurn starts.)
    pub(super) fn ask_elsewhere(self: &Rc<Self>, mut list: Vec<invite::Elsewhere>) {
        thread_local! {
            static ASKED: RefCell<std::collections::HashSet<(String, i64, String)>> = RefCell::new(Default::default());
        }
        list.retain(|e| ASKED.with(|a| a.borrow_mut().insert((e.uid.clone(), e.instance, e.partstat.clone()))));
        let Some(e) = list.first().cloned() else { return };
        let rest = list[1..].to_vec();
        let ask = gtk::AlertDialog::builder()
            .message(e.describe())
            .detail(format!(
                "Your response changed from {} to {} on another device. If the organizer still needs a reply from {}, send it now or choose Later to review it in Calendar Activity.",
                invite::Person { email: String::new(), name: None, partstat: e.was.clone() }.status(),
                invite::Person { email: String::new(), name: None, partstat: e.partstat.clone() }.status(),
                e.email
            ))
            .buttons(["Later", "Don't Send", "Send"])
            .cancel_button(0)
            .default_button(2)
            .build();
        let parent = self.windows.calendar.borrow().as_ref().map(|w| w.window.clone().upcast::<gtk::Window>()).unwrap_or_else(|| self.window.clone().upcast());
        let w = Rc::downgrade(self);
        ask.choose(Some(&parent), gio::Cancellable::NONE, move |r| {
            let Some(g) = w.upgrade() else { return };
            match r {
                Ok(1) => {
                    if let Err(err) = invite::keep_elsewhere(&g.paths, &e) {
                        g.record_activity(&format!("calendar: {err:#}"), true);
                    }
                }
                Ok(2) => {
                    let e2 = e.clone();
                    g.invite_job("Sending your answer", move |cfg, paths| thurn_core::send::block_on(invite::send_elsewhere(&cfg, &paths, &e2)));
                }
                _ => {}
            }
            g.ask_elsewhere(rest);
        });
    }
}
