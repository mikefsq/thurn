//! Calendar edits, one at a time.
use super::{activity, editor::{After, Form}, window};
use crate::Gui;
use std::{rc::Rc, sync::Arc};
use thurn_app::{config::Config, jobs, runtime};
use thurn_base::Paths;
use thurn_mail::send::block_on;
use thurn_pim::{calendar as cal, invite::{self, Elsewhere, Person}};

pub struct Plan {
    /// Closes only when the job worked.
    pub form: Option<Rc<Form>>,
    pub after: After,
    /// The job writes config.toml.
    pub config: bool,
}

/// Server call on a worker, then a reload from the cache.
pub fn run(g: &Gui, what: &str, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
    start(g, what, Plan { form: None, after: None, config: false }, job);
}

pub fn run_config(g: &Gui, what: &str, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
    start(g, what, Plan { form: None, after: None, config: true }, job);
}

pub fn run_then(g: &Gui, what: &str, after: impl FnOnce(&Rc<Gui>) + 'static, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
    start(g, what, Plan { form: None, after: Some(Box::new(after)), config: false }, job);
}

pub fn start(g: &Gui, what: &str, plan: Plan, job: impl FnOnce() -> Result<String, String> + Send + 'static) {
    let serial = &g.calendar.events.jobs;
    if serial.begin_or_queue() {
        let what = what.to_owned();
        return serial.enqueue(Box::new(move |g| start(g, &what, plan, job)));
    }
    window::status(g, &format!("{what}…"));
    // A committed edit must finish, so this keeps the Gui.
    let g = g.rc();
    runtime::spawn(async move {
        let result = jobs::work("calendar", job).await.and_then(|r| r);
        finish(&g, plan, result).await;
        g.calendar.events.jobs.complete(&g);
    });
}

async fn finish(g: &Rc<Gui>, plan: Plan, result: Result<String, String>) {
    g.engine.pim_sync_finished();
    let mut reload = !plan.config;
    if plan.config {
        // The file can be written even when the feed fetch after it fails.
        let before = g.cfg();
        reload_config(g).await;
        // A concurrent save may have published the subscription before
        // its feed arrived. Only then is the cache still due a refresh.
        reload = result.is_ok() && before.subscriptions == g.cfg().subscriptions;
    } else {
        g.invitations_changed();
    }
    let frame = g.calendar.frame.borrow().clone();
    if let Err(e) = &result { g.record_activity(e, true); g.set_status(e, true); }
    let mut after = plan.after.filter(|_| result.is_ok());
    let mut parent = frame.clone();
    if let Some(form) = &plan.form {
        form.window.set_busy(false);
        if result.is_ok() && form.frame.is_open() {
            form.frame.close();
        } else {
            after = None;
            if form.frame.is_open() { parent = Some(form.frame.clone()); }
        }
    }
    if reload { window::reload(g); }
    if frame.is_none() {
        if let Ok(text) = &result { g.set_status(text, false); }
        return;
    }
    window::status(g, result.as_deref().unwrap_or_default());
    if let Some(next) = after { next(g); }
    if let Err(e) = result { g.alert_in(parent.as_ref(), "Calendar operation failed", &e); }
}

async fn reload_config(g: &Rc<Gui>) {
    loop {
        let before = g.cfg();
        let file = g.paths.config_file.clone();
        let loaded = jobs::work("settings", move || Config::load_for_setup(&file)).await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Settings loader stopped.")));
        // Newer settings arrived while this read ran.
        if !Arc::ptr_eq(&before, &g.cfg()) { continue; }
        match loaded {
            Ok(cfg) => crate::system::refresh_settings(g, cfg, false),
            Err(e) => g.set_status(&format!("Cannot reload settings: {e:#}"), true),
        }
        return;
    }
}

pub fn busy(g: &Gui) -> bool { g.calendar.events.jobs.busy() }

pub fn sync(g: &Gui) {
    let cfg = g.cfg();
    if cal::accounts(&cfg).is_empty() && cfg.subscriptions.is_empty() {
        window::reload(g);
        return window::status(g, "Local calendars are saved on this computer.");
    }
    g.calendar_sync.request();
    window::status(g, if g.network.online() { "Syncing…" } else { "Offline · Sync will resume on reconnect" });
}

/// Send or store an answer to an invitation. The result shows in the main window.
pub fn invite_job(g: &Gui, what: &str, job: impl FnOnce(&Config, &Paths) -> anyhow::Result<String> + Send + 'static) {
    g.set_status(&format!("{what}…"), false);
    let (cfg, paths, g) = (g.cfg(), g.paths.clone(), g.rc());
    runtime::spawn(async move {
        match jobs::work("invitation", move || job(&cfg, &paths).map_err(|e| format!("{e:#}"))).await.and_then(|r| r) {
            Ok(text) => {
                g.set_status(&text, false);
                g.record_activity(&format!("calendar: {text}"), false);
            }
            Err(e) => g.set_status(&e, true),
        }
        g.invitations_changed();
        window::reload(&g);
        activity::refresh(&g);
    });
}

fn answer(partstat: &str) -> &'static str { Person { email: String::new(), name: None, partstat: partstat.into() }.status() }

/// Ask about each answer given on another device. "Later" asks again after the next start.
pub fn ask_elsewhere(g: &Gui, list: Vec<Elsewhere>) {
    if list.is_empty() { return; }
    let g = g.rc();
    runtime::spawn(async move {
        for e in list {
            let detail = format!("Your response changed from {} to {} on another device. If the organizer still needs a reply from {}, send it now or choose Later to review it in Calendar Activity.",
                answer(&e.was), answer(&e.partstat), e.email);
            let parent = g.calendar.frame.borrow().clone().or_else(|| g.main_frame());
            match g.choose(parent.as_ref(), &e.describe(), &detail, &["Later", "Don't Send", "Send"], Some(2)).await {
                1 => if let Err(e) = invite::keep_elsewhere(&g.paths, &e) { g.record_activity(&format!("calendar: {e:#}"), true); },
                2 => invite_job(&g, "Sending your answer", move |cfg, paths| block_on(invite::send_elsewhere(cfg, paths, &e))),
                _ => {}
            }
        }
    });
}
