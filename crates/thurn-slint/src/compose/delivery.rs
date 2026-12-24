//! Send, Send Later, drafts and templates, with every question before a message leaves.
use super::window::{Compose, SendState};
use crate::{Gui, addresses::strings, ui::compose as area};
use jiff::{Timestamp, ToSpan, Zoned, civil::{Date, Weekday}};
use slint::ComponentHandle;
use std::{rc::Rc, time::Duration};
use thurn_app::{jobs, outgoing::{Composer, fmt_when, next_send_time}, runtime};
use thurn_mail::{actions::FolderOp, compose::Draft, crypto, send::{self, ComposeAction}, sync::Cmd};
use thurn_pim::calendar::Tz;

#[cfg(test)]
thread_local! {
    /// Stand-ins for the next passphrase prompt and the next engine answer.
    pub static UNLOCK: std::cell::RefCell<Option<std::sync::mpsc::Receiver<Result<(), String>>>> = const { std::cell::RefCell::new(None) };
    pub static SUBMIT: std::cell::RefCell<Option<std::sync::mpsc::Receiver<Result<String, String>>>> = const { std::cell::RefCell::new(None) };
    pub static SUBMITTED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(vec![]) };
}

impl Composer for Compose {
    fn send(self: Rc<Self>, draft: Draft) { self.submit(draft, ComposeAction::Send); }
    fn reopen(&self) {
        self.edit_again();
        self.say("Not sent. Change what you like and send again.", false);
    }
}

impl Compose {
    pub(super) fn send(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        let mut d = self.collect();
        d.send_at = None;
        if let Err(e) = d.check() { return self.say(&format!("Cannot send: {e:#}"), true); }
        self.set_state(SendState::Confirming);
        let c = self.clone();
        // This snapshot is what gets sent. A late file dialog or paste must not change it.
        runtime::spawn(async move {
            let Some(g) = c.gui.upgrade() else { return };
            if c.may_retry(&g, &d).await && c.may_miss_attachment(&g, &d).await { c.unlock_then_queue(&g, d).await; }
        });
    }

    /// Ask when an earlier try of this message may have arrived.
    async fn may_retry(&self, g: &Rc<Gui>, d: &Draft) -> bool {
        match send::unconfirmed_id(&g.paths, d) {
            Ok(None) => true,
            Ok(Some(id)) => self.review_retry(g, d, &id).await,
            Err(e) => {
                self.edit_again();
                self.say(&format!("Cannot check the previous delivery attempt. {e}"), true);
                false
            }
        }
    }

    pub(super) async fn review_retry(&self, g: &Rc<Gui>, d: &Draft, id: &str) -> bool {
        let (found, detail) = g.unconfirmed_send(&d.account, id);
        let mut choices = vec!["Keep Editing", if d.send_at.is_some() { "Schedule Another Copy" } else { "Send Another Copy" }];
        if found.is_some() { choices.push("View Sent Copy"); }
        let answer = g.choose(Some(&self.frame), "The previous send was unconfirmed", detail, &choices, None).await;
        if answer == 1 { return true; }
        self.edit_again();
        if answer == 2 && let Some(Ok(Some(row))) = found.map(|id| g.store.row(id)) { g.open_related(row); }
        false
    }

    async fn may_miss_attachment(self: &Rc<Self>, g: &Rc<Gui>, d: &Draft) -> bool {
        let Some(word) = d.forgotten_attachment() else { return true };
        let detail = format!("Your message says “{word}”, but nothing is attached.");
        match g.choose(Some(&self.frame), "Send without an attachment?", &detail, &["Cancel", "Attach…", "Send Anyway"], Some(1)).await {
            2 => return true,
            1 => { self.edit_again(); self.attach(); }
            _ => self.edit_again(),
        }
        false
    }

    async fn unlock_then_queue(self: &Rc<Self>, g: &Rc<Gui>, d: Draft) {
        let (security, from) = (d.security.clone(), d.from.email.clone());
        #[cfg(test)]
        let fake = UNLOCK.take();
        let needed = crypto::needs_unlock(&security, &from);
        #[cfg(test)]
        let needed = needed || fake.is_some();
        if needed {
            self.set_state(SendState::Unlocking);
            self.say("Signing: GnuPG is asking for your passphrase…", false);
            let result = jobs::work("unlock", move || {
                #[cfg(test)]
                if let Some(rx) = fake { return rx.recv().unwrap_or_else(|_| Err("Signing stopped before it finished.".into())); }
                crypto::unlock(&security, &from).map_err(|e| format!("{e:#}"))
            }).await;
            if let Err(e) = result.unwrap_or_else(|_| Err("Signing stopped before it finished.".into())) {
                self.edit_again();
                return self.say(&e, true);
            }
        }
        self.checkpoint(true);
        self.set_state(SendState::Queued);
        let _ = self.ui.hide();
        if !g.queue_send(d, self.clone()) { log::error!("Composer already has a pending send"); }
    }

    fn submit(self: Rc<Self>, draft: Draft, action: ComposeAction) {
        let Some(g) = self.gui.upgrade() else { return };
        let sending = matches!(action, ComposeAction::Send);
        if self.state.get() != (if sending { SendState::Queued } else { SendState::Editing }) { return; }
        if sending && !g.network.online() {
            self.edit_again();
            return self.say("Offline · Save this draft or use Send Later", false);
        }
        self.set_state(SendState::Submitting);
        let destination = self.account_label();
        self.say(if !sending { "Saving to Drafts…" } else if draft.shared.iter().any(|p| !p.has_link()) { "Uploading shared files…" } else { "Sending…" }, false);
        #[cfg(test)]
        let result = match SUBMIT.take() {
            Some(rx) => { SUBMITTED.with_borrow_mut(|sent| sent.extend(draft.recipients())); rx }
            None => g.engine.compose(draft, action),
        };
        #[cfg(not(test))]
        let result = g.engine.compose(draft, action);
        // Holds the composer, so a failed send still has its text.
        runtime::spawn(async move {
            match jobs::reply(result).await.unwrap_or_else(|_| Err("The mail engine stopped before confirming the operation.".into())) {
                Ok(message) => {
                    self.set_state(SendState::Editing);
                    g.status(&if sending { message } else { format!("{destination} · {message} Saved locally. Server sync pending.") }, false);
                    self.done();
                    crate::system::resume_exit(&g);
                }
                Err(e) => {
                    self.edit_again();
                    self.say(&e, true);
                    g.status(&e, true);
                }
            }
        });
    }

    pub(super) fn save_draft(self: &Rc<Self>) {
        if self.state.get() == SendState::Editing { self.clone().submit(self.collect(), ComposeAction::Save); }
    }

    /// The window stays open. A missing Templates folder is made beside Drafts first.
    pub(super) fn save_template(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        let Some(g) = self.gui.upgrade() else { return };
        let d = self.collect();
        match send::save_template(&g.store, &d) {
            Ok(Some(_)) => {
                g.engine.sync_now();
                return self.say("Template saved.", false);
            }
            Ok(None) => {}
            Err(e) => return self.say(&format!("Not saved: {e:#}"), true),
        }
        let parent = g.store.special_folder(&d.account, "drafts").ok().flatten()
            .and_then(|(_, n)| n.rsplit_once(['/', '.']).map(|(p, _)| p.to_owned()));
        g.engine.send(&d.account, Cmd::Folder(FolderOp::Create { parent, name: "Templates".into() }));
        self.say("Making a Templates folder…", false);
        let weak = Rc::downgrade(self);
        runtime::spawn(async move {
            for _ in 0..41 {
                runtime::sleep(Duration::from_millis(700)).await;
                let Some(c) = weak.upgrade() else { return };
                let Some(g) = c.gui.upgrade() else { return };
                if !matches!(g.store.special_folder(&d.account, "templates"), Ok(Some(_))) { continue; }
                match send::save_template(&g.store, &d) {
                    Ok(Some(_)) => c.say("Saved as a template in the new Templates folder.", false),
                    Ok(None) => c.say("No Templates folder to save in.", true),
                    Err(e) => c.say(&format!("Not saved: {e:#}"), true),
                }
                return g.engine.sync_now();
            }
            if let Some(c) = weak.upgrade() { c.say("Create a Templates folder under Folder → New Folder, then save again.", true); }
        });
    }

    // ---- Send Later

    pub(super) fn update_schedule(&self) { self.ui.set_scheduled(self.draft.borrow().send_at.is_some()); }

    pub(super) fn send_later(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        let (Some(g), Ok(ui)) = (self.gui.upgrade(), area::SendLaterDialog::new()) else { return };
        let now = Zoned::now();
        let presets = presets(&now);
        ui.set_presets(strings(presets.iter().map(|(label, t)| format!("{label}   ({})", fmt_when(*t)))));
        let first = next_send_time(now.timestamp()).to_zoned(now.time_zone().clone());
        ui.set_day(area::Date { year: first.year().into(), month: first.month().into(), day: first.day().into() });
        ui.set_hour(first.hour().into());
        ui.set_minute(first.minute().into());
        if let Some(at) = self.draft.borrow().send_at { ui.set_cancel_text(format!("Don't Send Later (now {})", fmt_when(at)).into()); }
        refresh(&ui);
        let frame = Rc::downgrade(&g.open_modal(&ui, Some(&self.frame)));
        let close = move || if let Some(f) = frame.upgrade() { f.close(); };
        let weak = ui.as_weak();
        ui.on_changed_time(move || if let Some(ui) = weak.upgrade() { refresh(&ui); });
        let (c, done) = (Rc::downgrade(self), close.clone());
        ui.on_preset(move |i| {
            done();
            if let Some(c) = c.upgrade() { c.schedule(presets[i as usize].1); }
        });
        let (c, done, weak) = (Rc::downgrade(self), close.clone(), ui.as_weak());
        ui.on_accepted(move || {
            let (Some(c), Some(ui)) = (c.upgrade(), weak.upgrade()) else { return };
            match picked(&ui).filter(|t| *t > Timestamp::now()) {
                Some(t) => { done(); c.schedule(t.as_second()); }
                None => refresh(&ui),
            }
        });
        let c = Rc::downgrade(self);
        ui.on_unschedule(move || {
            close();
            let Some(c) = c.upgrade() else { return };
            c.draft.borrow_mut().send_at = None;
            c.update_schedule();
            c.say("Not scheduled. Send it now, or Save Draft to keep it.", false);
        });
    }

    fn schedule(self: &Rc<Self>, at: i64) {
        if self.state.get() != SendState::Editing { return; }
        let mut d = self.collect();
        if let Err(e) = d.check() { return self.say(&format!("Cannot send it later: {e:#}"), true); }
        d.send_at = Some(at);
        self.set_state(SendState::Confirming);
        let c = self.clone();
        runtime::spawn(async move {
            let Some(g) = c.gui.upgrade() else { return };
            if !c.may_retry(&g, &d).await { return; }
            c.set_state(SendState::Editing);
            c.submit(d, ComposeAction::Schedule);
        });
    }
}

fn presets(now: &Zoned) -> Vec<(&'static str, i64)> {
    let at = |days: i64, hour| Tz::LOCAL.strict((now.date() + days.days()).at(hour, 0, 0, 0)).map(|t| t.as_second());
    let monday = (1i64..=7).find(|n| (now.date() + n.days()).weekday() == Weekday::Monday).unwrap();
    [
        ("In 1 hour", Some(now.timestamp().as_second() + 3600)),
        ("This evening, 18:00", at(0, 18).filter(|_| now.hour() < 17)),
        ("Tomorrow morning, 08:00", at(1, 8)),
        ("Tomorrow afternoon, 13:00", at(1, 13)),
        ("Monday morning, 08:00", at(monday, 8)),
    ].into_iter().filter_map(|(label, t)| Some((label, t?))).collect()
}

fn day(ui: &area::SendLaterDialog) -> Option<Date> {
    let d = ui.get_day();
    Date::new(d.year as i16, d.month as i8, d.day as i8).ok()
}

/// None for a time that a clock change skips.
fn picked(ui: &area::SendLaterDialog) -> Option<Timestamp> {
    Tz::LOCAL.strict(day(ui)?.at(ui.get_hour() as i8, ui.get_minute() as i8, 0, 0))
}

fn refresh(ui: &area::SendLaterDialog) {
    let (time, now) = (picked(ui), Timestamp::now());
    if let Some(d) = day(ui) { ui.set_day_text(d.strftime("%a %-d %b %Y").to_string().into()); }
    ui.set_can_send(time.is_some_and(|t| t > now));
    ui.set_send_text(match time {
        Some(t) if t > now => format!("Send {}", fmt_when(t.as_second())),
        Some(_) => "Choose a future time".into(),
        None => "Choose a valid local time".into(),
    }.into());
}

#[test]
fn presets_follow_the_clock() {
    let labels = |t: &str| presets(&t.parse().unwrap()).iter().map(|p| p.0).collect::<Vec<_>>();
    assert_eq!(labels("2026-12-21T10:00:00[UTC]").len(), 5);
    assert!(!labels("2026-12-21T17:00:00[UTC]").contains(&"This evening, 18:00"));
}
