//! Recovery copies of open composers. Only the composer that owns a copy removes it.
use super::window::{Compose, SendState};
use crate::Gui;
use std::rc::Rc;

pub(super) use thurn_app::outgoing::recovery::{self, Autosave};

impl Compose {
    pub(super) fn start_autosave(self: &Rc<Self>) {
        self.recovery.changed.set(false);
        recovery::schedule(Rc::downgrade(self), |c| &c.recovery,
            |c| c.state.get() == SendState::Editing, Self::checkpoint);
    }

    pub(super) fn checkpoint(self: &Rc<Self>, force: bool) {
        let Some(g) = self.gui.upgrade() else { return };
        let c = self.clone();
        self.recovery.checkpoint(g.paths.clone(), force, || self.modified(),
            || (self.collect(), self.fields()),
            move |result| match result {
                Ok(true) if c.state.get() == SendState::Queued => c.checkpoint(true),
                Err(error) => c.say(&error, true),
                Ok(_) => {}
            });
    }

    pub(super) fn clear_recovery(&self) {
        if let Some(g) = self.gui.upgrade() && let Err(error) = self.recovery.close(&g.paths) {
            g.status(&error, true);
        }
    }
}

/// Copies left by a run that did not end well.
pub async fn offer(g: &Rc<Gui>) {
    let main = g.main_frame();
    recovery::review(g, || !g.quitting.get(), async |q| {
        g.choose(main.as_ref(), q.title, &q.detail, &q.buttons, Some(q.default)).await == 1
    }, |copy, draft, fields| {
        let Some(c) = Compose::open(g, draft, None, None) else { return };
        if let Some(fields) = fields { c.set_fields(fields); }
        c.recovery.restore(copy);
        c.mark_modified();
        c.say("Recovered locally. Check Sent before sending another copy.", false);
    }).await;
}
