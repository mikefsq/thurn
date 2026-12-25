//! Show what thurn-app reports.
use super::*;
use thurn_app::{Ui, activity::Entry, runtime::{self, Runtime}};

pub(super) fn install_runtime() {
    runtime::install(Runtime {
        spawn: |task| { glib::spawn_future_local(task); },
        sleep: |delay| Box::pin(glib::timeout_future(delay)),
        wake: dispatch::wake,
    });
}

impl Gui {
    fn message_windows(&self, ids: &[i64]) -> Vec<Rc<msgwin::MessageWindow>> {
        self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade).filter(|w| ids.contains(&w.id())).collect()
    }
}

impl Ui for Gui {
    fn status(&self, text: &str, error: bool) { self.set_status(text, error); }
    fn background_status(&self, text: &str, error: bool) { Gui::background_status(self, text, error); }
    fn alert(&self, title: &str, detail: &str) {
        gtk::AlertDialog::builder().message(title).detail(detail).build().show(Some(&self.window));
    }
    fn confirm(&self, title: &str, detail: &str, action: &str, then: Box<dyn FnOnce()>) {
        dialogs::confirm(self.window.upcast_ref(), title, detail, action, then);
    }
    fn wake_at(&self, at: Instant) { Gui::wake_at(self, at); }
    fn mail_alert(&self, id: i64, title: &str, body: &str) {
        if let Some(app) = self.window.application() { notify(&app, &format!("mail-{id}"), title, body, Some(id)); }
    }
    fn event_alert(&self, id: i64, title: &str, body: &str) {
        if let Some(app) = self.window.application() { notify(&app, &format!("event-{id}"), title, body, Some(id)); }
    }
    fn sign_in_needed(&self, account: &str, needed: bool) { self.mail_sign_in_needed(account, needed); }
    fn activity(&self, entry: &Entry, replaced: Option<usize>) { self.show_activity(entry, replaced); }
    fn undo_changed(&self, messages: usize) {
        if messages > 0 { self.undo_act.set_label(&format!("Undo move ({messages})")); }
        self.undo_act.set_visible(messages > 0);
    }

    fn sends_changed(&self) { self.show_sends(); }

    fn folders_loaded(&self, folders: Vec<Folder>) { self.apply_folders(folders); }
    fn row_changed(&self, row: Row) { self.list.update(row); }
    fn tags_changed(&self) {
        let Some(r) = self.list.selected() else { return };
        let mine: Vec<_> = r.keywords.split_whitespace().collect();
        self.preview.set_tags(&self.cfg().tags().into_iter().filter(|t| mine.contains(&t.keyword().as_str()))
            .map(|t| (t.name, t.color)).collect::<Vec<_>>());
    }
    fn priorities_changed(&self) {
        if !self.list.is_paged() && matches!(self.list.sort_order(), Some((store::browse::SortKey::Priority, _))) {
            self.reload_rows();
        } else {
            self.refresh_rows();
        }
    }
    fn hide_rows(&self, ids: &[i64]) { self.hide_moving(ids); }
    fn moves_finished(&self) {
        if !self.rows.pending_removals.borrow().is_empty() { self.refresh_rows(); }
    }
    fn rows_stale(&self, folder: Option<i64>) {
        let stale = thurn_app::mailbox::loading::stale(&self.store, folder, self.rows.seq.get(),
            |id| self.view_folders().contains(&id) || self.list.sent_folders.borrow().contains(&id), !self.query().is_empty());
        if stale {
            self.rows.dirty.set(true);
            if folder.is_none() { self.checks.notify(); }
        }
    }
    fn refresh_rows(&self) { Gui::refresh_rows(self); }
    fn reload_rows(&self) { Gui::reload_rows(self); }

    fn close_messages(&self, ids: &[i64]) {
        for w in self.message_windows(ids) { w.window.close(); }
    }
    fn read_state_set(&self, ids: &[i64], changed: bool) {
        for w in self.message_windows(ids) { w.pane().p.arm_read.set(false); }
        if changed && self.shown.get().is_some_and(|(id, _)| ids.contains(&id)) {
            self.preview.arm_read.set(false);
            self.shown_at.set(None);  // Suppress the preview's automatic read after an explicit mark-unread action.
        }
    }
    fn flags_saved(&self, failed: &HashSet<i64>) {
        if !failed.is_empty() {
            // Cancel only exit that wait on flags. Exit parked for send or composer stay.
            if self.flags_exit.take() { self.pending_exit.take(); }
            // A failed write has no change-log entry to invalidate a
            // speculative row if the user switched folders meanwhile.
            self.rows.cache.borrow_mut().remove_if(|k| k.folders.iter().any(|f| failed.contains(f)));
            self.rows.active.take();
            self.reload_rows();
        } else if self.pending_flags.get() == 0 && self.flags_exit.take() {
            self.resume_exit();
        }
    }
    fn body_ready(&self, id: i64) {
        if self.shown.get().is_some_and(|(s, _)| s == id) { self.show_selected(true); }
        for w in self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) { w.body_ready(self, id); }
    }
    fn refresh_message(&self) { self.show_selected_again(); }
    fn message_scanned(&self, id: Option<i64>) {
        match id {
            Some(id) => self.rc().refresh_scanned_message(id),
            None => self.refresh_scan_views(),
        }
    }

    fn calendar_synced(&self, status: &str, elsewhere: Vec<thurn_pim::invite::Elsewhere>) {
        let g = self.rc();
        let win = g.windows.calendar.borrow().clone();
        if win.is_none() { g.refresh_tasks(); }
        if let Some(tasks) = g.windows.tasks.borrow().as_ref() { tasks.sync_status(status); }
        if let Some(win) = win {
            win.reload();
            win.status.set_text(status);
        }
        g.refresh_invitations();
        g.refresh_sidebar(sidebar::Tab::Calendar);
        g.ask_elsewhere(elsewhere);
    }
    fn linked_deadlines_changed(&self) { self.refresh_tasks(); }
    fn contacts_synced(&self, status: &str) {
        if let Some(book) = self.windows.address_book.borrow().as_ref() {
            book.reload();
            book.status.set_text(status);
        }
    }
    fn contacts_loaded(&self, address_books: bool) {
        self.refresh_sidebar(sidebar::Tab::Contacts);
        if let Some(w) = self.windows.address_book.borrow().as_ref() {
            if address_books { w.reload(); } else { w.reload_collected(); }
        }
    }

    fn mail_preferences_changed(&self, prefs: thurn_app::ui_state::MailPreferences) {
        self.compose_headers.replace(prefs.compose_headers);
        if self.threaded.replace(prefs.threads) != prefs.threads {
            if let Some(action) = self.window.lookup_action("threads").and_downcast::<gio::SimpleAction>() {
                action.set_state(&prefs.threads.to_variant());
            }
            self.plan_folder_warmup();
            self.reload_rows();
        }
    }
    fn settings_applying(&self) {
        if let Some(s) = self.windows.settings.borrow().as_ref() { s.applying(); }
    }
    fn settings_applied(&self, result: anyhow::Result<()>, edit: anyhow::Result<Option<&'static str>>) {
        let settings = self.windows.settings.borrow().clone();
        if let Some(s) = settings { s.applied(result, edit); }
    }
    fn refresh_settings(&self, cfg: Config, reconnect: bool) { Gui::refresh_settings(&self.rc(), cfg, reconnect); }
    fn import_complete(&self, notes: Vec<String>) { Gui::import_complete(&self.rc(), notes); }
}
