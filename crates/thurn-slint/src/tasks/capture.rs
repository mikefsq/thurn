//! New tasks and tasks from mail. Quick capture shows the same form as the details pane.
use super::*;
use crate::ui::tasks::{CaptureWindow, TaskEditor, TaskPicker};
use slint::ComponentHandle;
use thurn_pim::calendar::MailSource;

crate::screen!(crate::ui::tasks => CaptureWindow);

/// Open capture window.
pub struct Quick {
    pub window: CaptureWindow,
    pub frame: Rc<Frame>,
}

pub struct FromMail {
    pub(super) title: String,
    pub(super) link: MailSource,
    pub(super) selection: Option<String>,
}

/// Opens above `parent`, or above the main window. `selection` is the marked text of the message.
pub fn from_message(g: &Gui, row: &Row, selection: Option<String>, parent: Option<Rc<Frame>>) {
    let link = match MailSource::capture(&g.store, row) {
        Ok(v) => v,
        Err(e) => return g.status(&e.to_string(), true),
    };
    let Some(w) = host(g, false) else { return };
    if !w.ready() { return g.status("Finish the current task edit before capturing mail.", true); }
    // Set even without a window, it marks a capture from mail.
    w.mail_origin.replace(Some(parent.or_else(|| g.main_frame()).as_ref().map_or_else(Weak::new, Rc::downgrade)));
    w.capture(false, None, Some(FromMail { title: row.subject.clone(), link, selection }));
}

impl TaskWindow {
    pub(super) fn capture_status(&self, text: &str) {
        let quick = self.quick.borrow().as_ref().map(|q| q.window.clone_strong());
        if let Some(q) = quick { q.global::<TaskEditor>().set_status(text.into()); }
    }

    /// Not shown yet, so the form is complete before the first frame.
    pub(super) fn begin_capture(self: &Rc<Self>, project: bool) -> Option<Rc<Frame>> {
        let g = self.gui.upgrade()?;
        let window = CaptureWindow::new().map_err(|e| self.say(&e.to_string())).ok()?;
        let origin = self.mail_origin.borrow().clone();
        window.set_heading(if origin.is_some() { "Quick Capture" } else if project { "New Project" } else { "New Task" }.into());
        editor::wire(self, window.global::<TaskEditor>());
        picker::wire(self, window.global::<TaskPicker>());
        controls::connect(self, window.global::<DatePick>());
        let parent = match &origin { Some(mail) => mail.upgrade(), None => self.frame.borrow().clone() };
        let frame = g.adopt(&window, parent.as_ref(), true);
        let weak = Rc::downgrade(self);
        // Closing discards the draft. `cancel` closes the frame itself.
        *frame.may_close.borrow_mut() = Some(Rc::new(move || {
            if let Some(w) = weak.upgrade() { w.cancel(); }
            false
        }));
        self.quick.replace(Some(Quick { window, frame: frame.clone() }));
        Some(frame)
    }

    pub(super) fn end_capture(&self) {
        let quick = self.quick.take();
        self.mail_origin.take();
        if let Some(q) = quick {
            self.picking.set(false);
            self.picks.take();
            q.frame.close();
            self.layout();
        }
    }
}
