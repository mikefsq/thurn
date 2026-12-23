//! Background sync of calendars, tasks and contacts.
use crate::{
    App, activity::{PimBatch, Service}, addressbook as ab, calendar as cal, config::Config, jobs,
    refresh::refresh_status, runtime, send::block_on, sync::network::interrupted,
};
use std::{sync::Arc, time::Duration};
use thurn_pim::invite;

impl App {
    /// Sync calendars and subscribed feeds at the interval in Settings. A new call replaces the timer.
    pub fn start_calendar_sync(&self) {
        let timer = self.calendar_timer.get() + 1;
        self.calendar_timer.set(timer);
        let every = Duration::from_secs(self.cfg().calendar.sync_minutes.unwrap_or(15).max(1) * 60);
        let weak = self.weak.clone();
        runtime::spawn(async move {
            loop {
                runtime::sleep(every).await;
                let Some(app) = weak.upgrade().filter(|a| a.calendar_timer.get() == timer) else { return };
                app.invite_check_due.set(true);
                app.calendar_sync.request();
            }
        });
    }

    /// One calendar sync. Then, if enabled, apply invitations and find answers given on another device.
    pub fn refresh_calendar_if_due(&self) {
        if !self.calendar_sync.start() { return; }
        let (cfg, paths) = (self.cfg(), self.paths.clone());
        let accounts = self.calendar_sync.take_accounts();
        if cal::accounts(&cfg).is_empty() && cfg.subscriptions.is_empty() {
            self.calendar_sync.finish(false);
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
                    let result = block_on(network.read(cal::sync(&a, &paths)));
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
            app.calendar_sync.finish(retry);
            if retry && check_invites { app.invite_check_due.set(true); }
            for (l, err) in &lines {
                app.record_activity(l, *err);
            }
            batch.finish(&app, Service::Calendar, &mut lines);
            app.ui(|ui| ui.calendar_synced(refresh_status(&lines, retry, app.network.online()), elsewhere));
        });
    }

    /// Rebuild the completion list and the checks' history from the index.
    pub fn reload_contacts(&self) {
        let generation = self.contacts_generation.get() + 1;
        self.contacts_generation.set(generation);
        let rx = self.contacts.reload(&self.paths);
        let weak = self.weak.clone();
        runtime::spawn(async move {
            if jobs::reply(rx).await.is_err() { return; }
            if let Some(app) = weak.upgrade() && app.contacts_generation.get() == generation {
                app.ui(|ui| ui.contacts_loaded());
            }
        });
    }

    /// Refresh address books on startup and every 15 minutes. Report errors in Activity.
    pub fn start_contacts_sync(&self) {
        for (delay, repeat) in [(Duration::from_secs(5), false), (Duration::from_secs(15 * 60), true)] {
            let weak = self.weak.clone();
            runtime::spawn(async move {
                loop {
                    runtime::sleep(delay).await;
                    let Some(app) = weak.upgrade() else { return };
                    app.contact_sync.request();
                    if !repeat { return; }
                }
            });
        }
    }

    pub fn refresh_contacts_if_due(&self) {
        if !self.contact_sync.start() { return; }
        let accounts = ab::accounts(&self.cfg());
        if accounts.is_empty() { self.contact_sync.finish(false); return; }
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
            app.contact_sync.finish(retry);
            batch.finish(&app, Service::Contacts, &mut lines);
            app.ui(|ui| ui.contacts_synced(refresh_status(&lines, retry, app.network.online())));
            if lines.iter().any(|(_, error)| !error) { app.reload_contacts(); }
        });
    }
}
