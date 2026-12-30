//! Send, Send Later, drafts and templates, with every question before a message leaves.
use super::window::{Compose, SendState};
use crate::{Gui, addresses::strings, ui::compose as area};
use jiff::{Timestamp, ZonedDateTime, civil::Date};
use slint::ComponentHandle;
use std::rc::Rc;
use thurn_app::{jobs, outgoing::{delivery::{self, Next, presets}, Composer, fmt_when, next_send_time}, runtime};
use thurn_mail::{compose::Draft, send::ComposeAction};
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
        self.review(None);
    }

    fn review(self: &Rc<Self>, at: Option<i64>) {
        if self.state.get() != SendState::Editing { return; }
        let Some(g) = self.gui.upgrade() else { return };
        let mut d = self.collect();
        let retry = match delivery::prepare(&g.paths, &mut d, at) {
            Ok(id) => id,
            Err(e) => return self.say(&e, true),
        };
        self.set_state(SendState::Confirming);
        let c = self.clone();
        runtime::spawn(async move {
            if let Some(id) = retry && !c.review_retry(&g, &d, &id).await { return; }
            match delivery::after_retry(&d) {
                Next::Schedule => {
                    c.set_state(SendState::Editing);
                    c.submit(d, ComposeAction::Schedule);
                }
                Next::ConfirmMissing(word) if !c.confirm_missing(&g, &word).await => {}
                _ => c.unlock_then_queue(&g, d).await,
            }
        });
    }

    pub(super) async fn review_retry(&self, g: &Rc<Gui>, d: &Draft, id: &str) -> bool {
        let (found, detail) = g.unconfirmed_send(&d.account, id);
        let choices = delivery::retry_choices(d.send_at.is_some(), found.is_some());
        let answer = g.choose(Some(&self.frame), "The previous send was unconfirmed", detail, &choices, None).await;
        if answer == 1 { return true; }
        self.edit_again();
        if answer == 2 && let Some(Ok(Some(row))) = found.map(|id| g.store.row(id)) { g.open_related(row); }
        false
    }

    async fn confirm_missing(self: &Rc<Self>, g: &Rc<Gui>, word: &str) -> bool {
        let detail = format!("Your message says “{word}”, but nothing is attached.");
        match g.choose(Some(&self.frame), "Send without an attachment?", &detail, &["Cancel", "Attach…", "Send Anyway"], Some(1)).await {
            2 => return true,
            1 => { self.edit_again(); self.attach(); }
            _ => self.edit_again(),
        }
        false
    }

    async fn unlock_then_queue(self: &Rc<Self>, g: &Rc<Gui>, d: Draft) {
        let unlock = delivery::unlock(&d);
        #[cfg(test)]
        let unlock = UNLOCK.take().map(delivery::test_unlock).or_else(|| unlock.map(|f| Box::pin(f) as _));
        if let Some(unlock) = unlock {
            self.set_state(SendState::Unlocking);
            self.say("Signing: GnuPG is asking for your passphrase…", false);
            if let Err(e) = unlock.await {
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
        let status = match delivery::submitting(&draft, sending, g.network.online()) {
            Ok(text) => text,
            Err(error) => { self.edit_again(); return self.say(error, false); }
        };
        self.set_state(SendState::Submitting);
        let destination = self.account_label();
        self.say(status, false);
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
        let weak = Rc::downgrade(self);
        let open = weak.clone();
        g.save_template(self.collect(), move || open.upgrade().is_some(), move |text, error| {
            if let Some(c) = weak.upgrade() { c.say(text, error); }
        });
    }

    // ---- Send Later

    pub(super) fn update_schedule(&self) { self.ui.set_scheduled(self.draft.borrow().send_at.is_some()); }

    pub(super) fn send_later(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        let (Some(g), Ok(ui)) = (self.gui.upgrade(), area::SendLaterDialog::new()) else { return };
        let now = ZonedDateTime::now();
        let presets = presets(&now);
        ui.set_presets(strings(presets.iter().map(|(label, t)| format!("{label}   ({})", fmt_when(*t)))));
        let first = next_send_time(now.timestamp()).to_zoned_datetime(now.time_zone().clone());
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
        self.review(Some(at));
    }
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
