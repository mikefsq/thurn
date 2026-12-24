//! Other messages of the conversation, read on demand.
use super::{links::styled, pane::{Pane, model, on}};
use crate::{Gui, mail::list, ui::mail::Related};
use slint::{Model, StyledText};
use std::{cell::{Cell, RefCell}, rc::Rc, sync::atomic::Ordering};
use thurn_app::{jobs, reader::{Cancellation, conversation, fold_quotes}, runtime};
use thurn_store::store::SEEN;

#[derive(Default)]
pub struct State {
    /// Message the list belongs to.
    id: Cell<i64>,
    members: RefCell<Vec<Rc<Member>>>,
}

struct Member {
    id: i64,
    job: Cancellation,
    ready: Cell<bool>,
}

pub fn connect(pane: &Rc<Pane>) {
    on!(pane, on_related_opened, |p| p.fill_related());
    on!(pane, on_related_toggled, |p, i| p.toggle_related(i as usize));
    on!(pane, on_related_show, |p, i| p.show_related(i as usize));
}

impl Pane {
    pub fn clear_related(&self) {
        self.related.members.take();
        self.ui.set_related_count(0);
        self.ui.set_related_open(false);
        self.ui.set_related(model([]));
        self.ui.set_related_empty(false);
    }

    pub fn set_related(&self, id: i64, count: usize) {
        let open = self.ui.get_related_open() && !self.ui.get_held();
        self.clear_related();
        if count < 2 { return; }
        self.related.id.set(id);
        self.ui.set_related_count(count as i32);
        // A conversation window is itself a request to see all.
        if self.window || open {
            self.ui.set_related_open(true);
            self.fill_related();
        }
    }

    /// The same message stays selected while its thread grew or threading changed.
    pub fn conversation_changed(&self, g: &Gui) {
        let Some(id) = self.id().filter(|_| self.ready()) else { return };
        let count = if g.threaded.get() || self.window { list::thread_summary(g, id).map_or(1, |(_, n)| n) } else { 1 };
        if self.ui.get_related_count().max(1) != count.max(1) as i32 { self.set_related(id, count); }
    }

    fn fill_related(&self) {
        if !self.related.members.borrow().is_empty() { return; }
        let Some(g) = self.gui.upgrade() else { return };
        let id = self.related.id.get();
        let rows: Vec<_> = list::thread_of(&g, id).into_iter().filter(|r| r.id != id).collect();
        self.ui.set_related_empty(rows.is_empty());
        self.ui.set_related(model(rows.iter().map(|r| Related {
            title: format!("{}   ·   {}   ·   {}", r.sender, thurn_app::mailbox::list::short_date(r.date), r.subject).into(),
            unread: r.flags & SEEN == 0, open: false, text: StyledText::default(),
        })));
        self.related.members.replace(rows.iter().map(|r| Rc::new(Member { id: r.id, job: Cancellation::default(), ready: Cell::new(false) })).collect());
    }

    fn toggle_related(&self, index: usize) {
        let rows = self.ui.get_related();
        let (Some(mut row), Some(member), Some(g)) = (rows.row_data(index), self.related.members.borrow().get(index).cloned(), self.gui.upgrade()) else { return };
        row.open = !row.open;
        if !row.open {
            member.job.cancel();
            return rows.set_row_data(index, row);
        }
        if member.ready.get() { return rows.set_row_data(index, row); }
        row.text = StyledText::from_plain_text("Loading message…");
        rows.set_row_data(index, row);
        let (cancel, paths, id) = (member.job.start(), g.paths.clone(), member.id);
        let member = Rc::downgrade(&member);
        runtime::spawn(async move {
            let flag = cancel.clone();
            let result = jobs::work("conversation", move || conversation(&paths, id, &flag)).await;
            if cancel.load(Ordering::Acquire) { return; }
            let Some(mut row) = rows.row_data(index) else { return };
            let Some(member) = member.upgrade() else { return };
            // A locked preview must retry after the user unlocks their key.
            member.ready.set(matches!(&result, Ok(Ok(Some(body)))
                if !(body.lines.len() == 1 && body.lines[0].len() == 1 && body.lines[0][0].0 == "(encrypted)")));
            row.text = match result {
                Ok(Ok(Some(body))) => styled(&fold_quotes(&body)),
                Ok(Ok(None)) => StyledText::from_plain_text("(not downloaded yet)"),
                _ => StyledText::from_plain_text("Couldn’t read this message"),
            };
            rows.set_row_data(index, row);
        });
    }

    /// A cached conversation body must follow new downloads and scan verdicts.
    pub fn invalidate_related(&self, id: Option<i64>) {
        let count = self.related.members.borrow().len();
        for i in 0..count {
            let member = self.related.members.borrow().get(i).cloned();
            let Some(member) = member.filter(|m| id.is_none_or(|id| m.id == id)) else { continue };
            member.ready.set(false);
            member.job.cancel();
            let rows = self.ui.get_related();
            if let Some(mut row) = rows.row_data(i) {
                let open = row.open;
                row.text = StyledText::default();
                row.open = false;
                rows.set_row_data(i, row);
                if open { self.toggle_related(i); }
            }
        }
    }

    fn show_related(&self, index: usize) {
        let (Some(member), Some(g)) = (self.related.members.borrow().get(index).cloned(), self.gui.upgrade()) else { return };
        if !self.window { return list::go_to(&g, member.id); }
        if let Ok(Some(row)) = g.store.row(member.id) { crate::mail::message_window::open_conversation(&g, row); }
    }
}

#[test]
fn reuse_state_does_not_increase_per_member_storage() {
    use std::mem::size_of;
    use thurn_app::reader::Job;
    assert!(size_of::<Rc<Member>>() + size_of::<Member>()
        <= size_of::<(i64, Rc<Job>)>() + size_of::<Job>());
}
