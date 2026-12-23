use super::*;

impl Gui {
    /// Navigate by each thread's first message.
    pub(super) fn go_thread(&self, forward: bool) {
        if !self.whole_list_ready() { return; }
        let Some(here) = self.list.selected() else { return self.go(forward, false) };
        if let Some(next) = self.list.paged_neighbor(Some(here.id), forward, false, true) {
            return match next { Some(id) => self.list.go_to(id), None => self.set_status("no more threads", false) };
        }
        let rows = self.list.ordered();
        let mine: Vec<i64> = self.list.thread_of(here.id).iter().map(|r| r.id).collect();
        let pos = rows.iter().position(|r| r.id == here.id).unwrap_or(0);
        let found = if forward {
            rows[pos..].iter().find(|r| !mine.contains(&r.id)).map(|r| r.id)
        } else {
            let before = rows[..pos].iter().rev().find(|r| !mine.contains(&r.id));
            before.and_then(|b| self.list.thread_of(b.id).first().map(|r| r.id)).or(before.map(|r| r.id))
        };
        match found {
            Some(id) => self.list.go_to(id),
            None => self.set_status("no more threads", false),
        }
    }

    pub(super) fn go_history(&self, back: bool) {
        if !self.whole_list_ready() { return; }
        let st = &self.menu_state;
        let (from, to) = if back { (&st.back, &st.forward) } else { (&st.forward, &st.back) };
        let Some(id) = from.borrow_mut().pop() else {
            return self.set_status(if back { "nothing to go back to" } else { "nothing to go forward to" }, false);
        };
        if let Some(cur) = st.current.get() {
            to.borrow_mut().push(cur);
        }
        if !self.list.contains_id(id) {
            return self.set_status("Message not found in this list", false);
        }
        st.stepping.set(true);
        self.list.go_to(id);
        st.current.set(Some(id));
        st.stepping.set(false);
    }
}
