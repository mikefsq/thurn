//! Recovery copies of open composers. Only the composer that owns a copy removes it.
use super::window::{Compose, SendState};
use crate::Gui;
use std::{cell::{Cell, RefCell}, rc::Rc, time::Duration};
use thurn_app::{jobs, runtime};
use thurn_mail::send::EditorCopy;

#[derive(Default)]
pub(super) struct Autosave {
    pub changed: Cell<bool>,
    pub copy: RefCell<Option<EditorCopy>>,
    writing: Cell<bool>,
    closed: Cell<bool>,
}

impl Compose {
    pub(super) fn start_autosave(self: &Rc<Self>) {
        self.recovery.changed.set(false);
        let weak = Rc::downgrade(self);
        runtime::spawn(async move {
            loop {
                runtime::sleep(Duration::from_secs(5)).await;
                let Some(c) = weak.upgrade().filter(|c| !c.recovery.closed.get()) else { return };
                if c.state.get() == SendState::Editing && c.recovery.changed.get() { c.checkpoint(false); }
            }
        });
    }

    pub(super) fn checkpoint(self: &Rc<Self>, force: bool) {
        let Some(g) = self.gui.upgrade() else { return };
        let state = &self.recovery;
        if state.writing.get() { return state.changed.set(true); }
        state.changed.set(false);
        if !force && state.copy.borrow().is_none() && !self.modified() { return; }
        let (draft, fields, paths) = (self.collect(), self.fields(), g.paths.clone());
        let mut copy = state.copy.take().unwrap_or_default();
        state.writing.set(true);
        let c = self.clone();
        runtime::spawn(async move {
            let saved = jobs::work("recovery", move || {
                let result = copy.save(&paths, draft, fields);
                (copy, result)
            }).await;
            let state = &c.recovery;
            state.writing.set(false);
            let Ok((copy, result)) = saved else { return c.say("Could not save a recovery copy.", true) };
            state.copy.replace(Some(copy));
            if state.closed.get() { return c.clear_recovery(); }
            if let Err(e) = result {
                state.changed.set(true);
                c.say(&format!("Could not save a recovery copy. {e}"), true);
            } else if state.changed.get() && c.state.get() == SendState::Queued {
                c.checkpoint(true);
            }
        });
    }

    pub(super) fn clear_recovery(&self) {
        self.recovery.closed.set(true);
        if let Some(mut copy) = self.recovery.copy.take() && let Some(g) = self.gui.upgrade() && let Err(e) = copy.clear(&g.paths) {
            g.status(&format!("Could not remove the recovery copy. {e}"), true);
        }
    }
}

/// Copies left by a run that did not end well.
pub async fn offer(g: &Rc<Gui>) {
    let copies = match EditorCopy::pending(&g.paths) {
        Ok(copies) if copies.is_empty() => return,
        Ok(copies) => copies,
        Err(e) => return g.status(&format!("Cannot check for unsaved messages. {e}"), true),
    };
    let main = g.main_frame();
    if g.choose(main.as_ref(), "Recover unsaved messages?",
        "Thurn closed with messages still open. Review each one and check Sent before sending again. Nothing will be sent automatically.",
        &["Later", "Review Messages"], Some(1)).await != 1 { return; }
    for mut copy in copies {
        let (paths, cfg) = (g.paths.clone(), g.cfg());
        let Ok((mut copy, loaded)) = jobs::work("recovery", move || {
            let result = copy.open(&paths, &cfg);
            (copy, result)
        }).await else {
            g.status("Could not open the recovery copy. It has been kept.", true);
            continue;
        };
        match loaded {
            Ok((draft, fields)) => {
                let Some(c) = Compose::open(g, draft, None, None) else { continue };
                if let Some(fields) = fields { c.set_fields(fields); }
                c.recovery.copy.replace(Some(copy));
                c.mark_modified();
                c.say("Recovered locally. Check Sent before sending another copy.", false);
            }
            Err(e) => {
                let detail = format!("{e:#}\n\nKeep this copy to try again at the next launch.");
                if g.choose(main.as_ref(), "Unable to recover a message", &detail, &["Keep Copy", "Discard Copy…"], None).await == 1
                    && g.choose(main.as_ref(), "Permanently discard this recovery copy?",
                        "This removes the local unsaved message and its attachments. Saved drafts and sent mail stay in place.",
                        &["Cancel", "Discard Copy"], None).await == 1
                {
                    let paths = g.paths.clone();
                    if !matches!(jobs::work("recovery", move || copy.clear(&paths)).await, Ok(Ok(()))) {
                        g.status("Could not remove the recovery copy.", true);
                    }
                }
            }
        }
    }
}
