//! Background sync of calendars, tasks and contacts.
use crate::{
    App, activity::{PimBatch, Service}, addressbook as ab, calendar as cal, config::Config, jobs,
    refresh::refresh_status, runtime, send::block_on, sync::network::interrupted,
};
use std::{sync::Arc, time::Duration};
use thurn_pim::invite;

/// Services available to the front end. Calendar sync also carries task lists.
#[derive(Clone, Copy)]
pub struct Services {
    pub mail: bool,
    pub calendar: bool,
    pub contacts: bool,
}

impl Services {
    pub const ALL: Self = Self { mail: true, calendar: true, contacts: true };

    pub fn start(self, app: &App) {
        if !app.coordinate() { return; }
        app.start_private_sync();
        if self.calendar { app.start_calendar_sync(); }
        if self.contacts { app.start_contacts_sync(); }
    }

    pub fn sync_now(self, app: &App) {
        if self.mail { app.engine.sync_now(); }
        if self.calendar { app.calendar_sync.request_manual(); }
        if self.contacts { app.contact_sync.request(); }
    }
}

impl App {
    /// Platform adapters debounce connectivity. This transition owns all service requests.
    pub fn set_online(&self, online: bool) -> bool {
        if !self.network.set_online(online) { return false; }
        self.record_activity(if online { "Network connected" } else { "Network disconnected" }, false);
        if online {
            if self.services.contacts { self.contact_sync.request(); }
            if self.services.calendar {
                self.invite_check_due.set(true);
                self.calendar_sync.request();
            }
        }
        runtime::wake();
        true
    }

    /// Sync calendars and subscribed feeds at the interval in Settings. A new call replaces the timer.
    pub fn start_calendar_sync(&self) {
        if !self.services.calendar { return; }
        let every = Duration::from_secs(self.cfg().calendar.sync_minutes.unwrap_or(15).max(1) * 60);
        let weak = self.weak.clone();
        self.calendar_timer.replace(Some(runtime::after(every, move || {
            let Some(app) = weak.upgrade() else { return };
            app.start_calendar_sync();
            if !app.coordination.calendar.primary() { return; }
            log::debug!("Calendar sync requested: reason=timer interval_s={}", every.as_secs());
            app.invite_check_due.set(true);
            app.calendar_sync.request();
        })));
    }

    /// One calendar sync. Then, if enabled, apply invitations and find answers given on another device.
    pub fn refresh_calendar_if_due(&self) {
        if !self.services.calendar { return; }
        if !self.begin_refresh(true) { return; }
        let (cfg, paths) = (self.cfg(), self.paths.clone());
        let accounts = self.calendar_sync.take_accounts();
        let manual = self.calendar_sync.take_manual();
        let reason = if manual { "manual refresh or settings change" } else if accounts.is_empty() {
            "background refresh"
        } else { "account update" };
        log::info!("Calendar sync: reason={reason} targeted_accounts={}", accounts.len());
        if cal::accounts(&cfg).is_empty() && cfg.subscriptions.is_empty() {
            self.end_refresh(true, false, false);
            return;
        }
        let network = self.network.clone();
        let check_invites = self.invite_check_due.replace(false);
        let weak = self.weak.clone();
        runtime::spawn(async move {
            let result = jobs::work("calendar-sync", move || {
                let mut out = vec![];
                let mut retry = false;
                let mut batch = PimBatch::default();
                for a in cal::accounts(&cfg) {
                    if !accounts.is_empty() && !accounts.contains(&a.name) { continue; }
                    if !network.online() { retry = true; break; }
                    let result = if manual {
                        block_on(network.read(cal::sync(&a, &paths)))
                    } else {
                        block_on(network.read(cal::sync_background(&a, &paths)))
                    };
                    retry |= batch.add(a.name, result);
                }
                if accounts.is_empty() && network.online() && let Ok(now) = Config::load(&paths.config_file)
                    && !now.subscriptions.is_empty()
                {
                    match block_on(network.read(cal::sync_subscriptions(&now, &paths, false))) {
                        Ok(n) if n > 0 => out.push((format!("calendar subscriptions: {n} changed"), false)),
                        Ok(_) => {}
                        Err(e) if interrupted(&e) => retry = true,
                        Err(e) => out.push((format!("calendar subscriptions: {e:#}"), true)),
                    }
                }
                // Settings may have changed since the sync started.
                let now = Config::load(&paths.config_file).map(Arc::new).unwrap_or(cfg);
                let mut elsewhere = vec![];
                if check_invites && network.online() {
                    match block_on(invite::auto_apply(&now, &paths)) {
                        Ok(done) => out.extend(done.into_iter().map(|m| (format!("calendar: applied: {m}"), false))),
                        Err(e) if interrupted(&e) => retry = true,
                        Err(e) => out.push((format!("calendar: applying invitations: {e:#}"), true)),
                    }
                    elsewhere = invite::answered_elsewhere(&now, &paths).unwrap_or_default();
                }
                (out, elsewhere, retry, batch)
            }).await;
            let Some(app) = weak.upgrade() else { return };
            // This job also reconciles native tasks and queued task edits.
            // Its worker has dropped response bodies on both success and failure.
            app.engine.pim_sync_finished();
            let (mut lines, elsewhere, retry, batch) = result.unwrap_or_else(|e| (vec![(e, true)], vec![], false, Default::default()));
            if !retry && !lines.iter().any(|(_, err)| *err) && batch.successful() {
                app.calendar_sync.succeeded();
            }
            app.end_refresh(true, retry, !batch.successful() || lines.iter().any(|(_, err)| *err));
            if retry {
                let delay = app.calendar_sync.retry_in().unwrap_or_default();
                log::info!("Calendar sync pending: reason=interrupted or pages remaining retry_ms={}", delay.as_millis());
            }
            if retry && check_invites { app.invite_check_due.set(true); }
            for (l, err) in &lines {
                app.record_activity(l, *err);
            }
            batch.finish(&app, Service::Calendar, &mut lines);
            // A refresh may start this check itself. A check already in flight
            // predates the sync and must be followed by another pass.
            let checking = app.checking_linked_deadlines();
            app.ui(|ui| ui.calendar_synced(refresh_status(&lines, retry, app.network.online()), app.unasked(elsewhere)));
            if checking || !app.checking_linked_deadlines() { app.check_linked_deadlines(); }
        });
    }

    /// Answers not yet asked about in this run.
    fn unasked(&self, mut list: Vec<invite::Elsewhere>) -> Vec<invite::Elsewhere> {
        list.retain(|e| self.asked_elsewhere.borrow_mut().insert((e.uid.clone(), e.instance, e.partstat.clone())));
        list
    }

    /// Rebuild the completion list and the checks' history from the index.
    pub fn reload_contacts(&self) { self.reload_contact_index(true); }

    fn reload_contact_index(&self, address_books: bool) {
        let generation = self.contacts_generation.get() + 1;
        self.contacts_generation.set(generation);
        let rx = self.contacts.reload(&self.paths);
        let weak = self.weak.clone();
        runtime::spawn(async move {
            let built = jobs::reply(rx).await.is_ok();
            let Some(app) = weak.upgrade() else { return };
            if built && app.contacts_generation.get() == generation { app.ui(|ui| ui.contacts_loaded(address_books)); }
            app.contacts_settled.set(app.contacts_settled.get().max(generation));
        });
    }

    /// True until the latest reload has been handed to the UI.
    pub fn contacts_reloading(&self) -> bool { self.contacts_settled.get() < self.contacts_generation.get() }

    /// Refresh address books on startup and every 15 minutes. Report errors in Activity.
    pub fn start_contacts_sync(&self) {
        if !self.services.contacts { return; }
        for (delay, repeat) in [(Duration::from_secs(5), false), (Duration::from_secs(15 * 60), true)] {
            let weak = self.weak.clone();
            runtime::spawn(async move {
                loop {
                    runtime::sleep(delay).await;
                    let Some(app) = weak.upgrade() else { return };
                    if app.coordination.contacts.primary() { app.contact_sync.request(); }
                    if !repeat { return; }
                }
            });
        }
    }

    pub fn refresh_contacts_if_due(&self) {
        if !self.services.contacts { return; }
        if !self.begin_refresh(false) { return; }
        let accounts = ab::accounts(&self.cfg());
        if accounts.is_empty() { self.end_refresh(false, false, false); return; }
        let network = self.network.clone();
        let paths = self.paths.clone();
        let weak = self.weak.clone();
        runtime::spawn(async move {
            let result = jobs::work("contact-sync", move || {
                let mut batch = PimBatch::default();
                let mut retry = false;
                for a in accounts {
                    if !network.online() { retry = true; break; }
                    let result = block_on(network.read(ab::sync(&a, &paths)));
                    retry |= batch.add(a.name, result);
                }
                (batch, retry)
            }).await;
            let Some(app) = weak.upgrade() else { return };
            let mut lines = vec![];
            app.engine.pim_sync_finished();
            let (batch, retry) = result.unwrap_or_else(|e| {
                app.record_activity(&e, true);
                lines.push((e, true));
                (Default::default(), false)
            });
            app.end_refresh(false, retry, !batch.successful() || lines.iter().any(|(_, err)| *err));
            batch.finish(&app, Service::Contacts, &mut lines);
            app.ui(|ui| ui.contacts_synced(refresh_status(&lines, retry, app.network.online())));
            if lines.iter().any(|(_, error)| !error) { app.reload_contact_index(false); }
        });
    }
}

#[test]
fn each_answer_from_another_device_is_asked_once() -> anyhow::Result<()> {
    let s = crate::headless::Session::new(0)?;
    let answer = |uid: &str, partstat: &str| invite::Elsewhere {
        uid: uid.into(), instance: 0, summary: String::new(), calendar: String::new(), calendar_id: 1,
        account: String::new(), email: String::new(), partstat: partstat.into(), was: String::new(),
    };
    let both = vec![answer("a", "ACCEPTED"), answer("b", "ACCEPTED")];
    assert_eq!(s.app.unasked(both.clone()), both);
    assert!(s.app.unasked(both).is_empty());
    assert_eq!(s.app.unasked(vec![answer("a", "DECLINED")]).len(), 1);
    Ok(())
}
