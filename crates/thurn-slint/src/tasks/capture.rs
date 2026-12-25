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

/// Quick capture outside Tasks does not inherit the last task view.
pub(super) enum Origin {
    Inbox(Option<cal::TaskListId>),
    Mail(Box<FromMail>),
}

pub struct FromMail {
    pub(super) title: String,
    pub(super) link: MailSource,
    pub(super) selection: Option<String>,
    pub(super) hints: Hints,
}

/// Local evidence for optional filing suggestions. Never copy the sender or
/// message identifiers into the task's shared fields.
#[derive(Default)]
pub(super) struct Hints {
    pub sender: String,
    pub deadline: Option<Date>,
    pub existing: Option<usize>,
    pub projects: Vec<usize>,
    pub tags: Vec<(i64, String)>,
}

impl Hints {
    pub fn for_message(g: &Gui, m: &Model, row: &Row, link: &MailSource, current: Option<usize>) -> Self {
        let name = row.sender.split_whitespace().collect::<Vec<_>>().join(" ");
        let sender = match g.store.sender_addr(row.id).ok().flatten() {
            Some(email) if !email.is_empty() && !name.eq_ignore_ascii_case(&email) => {
                thurn_store::model::mail::Addr { name: Some(name), email }.to_string()
            }
            _ => name,
        };
        let mut hints = Self { sender, ..Self::default() };
        let today = cal::Tz::LOCAL.now().date();
        let received = Timestamp::from_second(row.date).ok().map(|t| cal::Tz::LOCAL.display(t).date()).unwrap_or(today);
        #[cfg(feature = "mail")]
        let body = crate::mail::reader::task_text(g, row.id);
        #[cfg(not(feature = "mail"))]
        let body = String::new();
        hints.deadline = deadline::suggest(&row.subject, &body, received, today);
        let mut seen_tags = HashSet::new();
        let mut add_tag = |list: i64, tag: &String| {
            if !tag.contains(',') && seen_tags.insert((list, tag.to_lowercase())) {
                hints.tags.push((list, tag.clone()));
            }
        };
        let mut history = Vec::new();
        for (i, item) in m.items.iter().enumerate() {
            if current == Some(i) { continue; }
            let Some(source) = &item.workflow.source else { continue };
            if source.same_message(link) {
                if !item.finished() { hints.existing.get_or_insert(i); }
            } else if !source.referenced_by(link, &row.refs) {
                if source.same_sender(link) { history.push(i); }
                continue;
            }
            if let Some(p) = m.project_of(i)
                && !m.items[p].finished() && !m.context[p].unresolved
                && !hints.projects.contains(&p)
            {
                hints.projects.push(p);
            }
            for tag in &item.task.categories {
                add_tag(item.task.calendar, tag);
            }
        }
        // A conversation wins over sender history. Never guess between projects.
        let direct: HashSet<_> = hints.projects.iter().map(|&i| m.items[i].task.calendar).collect();
        for i in history {
            let item = &m.items[i];
            if !direct.contains(&item.task.calendar) && let Some(p) = m.project_of(i)
                && !m.items[p].finished() && !m.context[p].unresolved && !hints.projects.contains(&p) {
                hints.projects.push(p);
            }
            for tag in &item.task.categories { add_tag(item.task.calendar, tag); }
        }
        // Only recognize mail keywords already used as tags in this task list.
        if !row.keywords.is_empty() {
            for item in &m.items {
                for tag in &item.task.categories {
                    if row.keywords.split_whitespace().any(|word| word.eq_ignore_ascii_case(tag)) {
                        add_tag(item.task.calendar, tag);
                    }
                }
            }
        }
        hints
    }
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
    let title = thurn_store::threads::subject_without_prefix(&row.subject).to_owned();
    let mut hints = Hints::for_message(g, &w.model(), row, &link, None);
    if let Some(text) = &selection {
        let today = cal::Tz::LOCAL.now().date();
        let received = Timestamp::from_second(row.date).ok().map(|t| cal::Tz::LOCAL.display(t).date()).unwrap_or(today);
        hints.deadline = deadline::suggest("", text, received, today).or(hints.deadline);
    }
    let source = FromMail { title, link, selection, hints };
    w.capture(false, None, Some(Origin::Mail(Box::new(source))));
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
