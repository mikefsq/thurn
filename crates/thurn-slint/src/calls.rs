//! Calls from one area into another. The only place areas meet, so each one builds alone.
//! A call into an area left out of the build does nothing.
use crate::{Gui, windows::Frame};
use std::{path::Path, rc::Rc};
use thurn_mail::compose::Draft;
use thurn_store::store::Row;

impl Gui {
    /// Parent for dialogs of the mail window. None before it opens.
    pub fn main_frame(&self) -> Option<Rc<Frame>> {
        #[cfg(feature = "mail")]
        return self.mail.frame.borrow().clone();
        #[cfg(not(feature = "mail"))]
        None
    }

    /// Message the user acts on: selection of the main list.
    pub fn selected_row(&self) -> Option<Row> {
        #[cfg(feature = "mail")]
        return crate::mail::selected_row(self);
        #[cfg(not(feature = "mail"))]
        None
    }

    /// Selected body text of the main reader, for a quote.
    pub fn selected_text(&self) -> Option<String> {
        #[cfg(feature = "mail")]
        return crate::mail::reader::selected_text(self);
        #[cfg(not(feature = "mail"))]
        None
    }

    pub fn show_main(&self) {
        #[cfg(feature = "mail")]
        crate::mail::show(self);
        #[cfg(all(not(feature = "mail"), feature = "tasks"))]
        self.tasks_window();
        #[cfg(all(not(any(feature = "mail", feature = "tasks")), feature = "calendar"))]
        crate::calendar::show(self);
        #[cfg(all(not(any(feature = "mail", feature = "tasks", feature = "calendar")), feature = "contacts"))]
        crate::contacts::show(self);
    }

    /// `id` comes from a notification. Negative means an event.
    pub fn show_notification(&self, id: i64) {
        use thurn_app::reminders::Notification;
        match self.notification(id) {
            Notification::Message(id) => {
                #[cfg(feature = "mail")]
                crate::mail::open_notification(self, id);
            }
            Notification::Task(task) => self.reveal_task(&task),
            Notification::Event(id) => {
                #[cfg(feature = "calendar")]
                crate::calendar::open_event_alert(self, id);
            }
            Notification::Expired => {
                #[cfg(feature = "calendar")]
                crate::calendar::expired_alert(self);
                #[cfg(not(feature = "calendar"))]
                self.status("This reminder has expired.", false);
            }
        }
    }

    /// Own window for a stored message.
    pub fn open_message(&self, row: Row) {
        #[cfg(feature = "mail")]
        crate::mail::open_message(self, row);
    }

    /// Own window that leaves the selection of the main list alone.
    pub fn open_related(&self, row: Row) {
        #[cfg(feature = "mail")]
        crate::mail::open_related(self, row);
    }

    pub fn open_eml(&self, path: &Path) {
        #[cfg(feature = "mail")]
        crate::mail::open_eml(self, path);
    }

    pub fn compose_draft(&self, draft: Draft) {
        #[cfg(feature = "compose")]
        crate::compose::open(self, draft);
    }

    /// `mode` is reply, reply-all, reply-list, forward, forward-attached, edit, template or scheduled.
    /// `quote` replaces the whole body when the user selected text.
    pub fn compose_for(&self, mode: &str, row: Row, quote: Option<String>) {
        #[cfg(feature = "compose")]
        crate::compose::open_for(self, mode, row, quote);
    }

    pub fn open_mailto(&self, uri: &str) {
        #[cfg(feature = "compose")]
        crate::compose::open_mailto(self, uri);
    }

    pub fn calendar_window(&self) {
        #[cfg(feature = "calendar")]
        crate::calendar::show(self);
    }

    pub fn open_calendar_file(&self, path: &Path) {
        #[cfg(feature = "calendar")]
        crate::calendar::open_file(self, path);
    }

    pub fn tasks_window(&self) {
        #[cfg(feature = "tasks")]
        crate::tasks::show(self);
    }

    /// Quick capture above the main window. Quotes the selected text when the reader shows this message.
    pub fn task_from_message(&self, row: &Row) {
        let shown = self.selected_row().is_some_and(|r| r.id == row.id);
        self.capture_message(row, if shown { self.selected_text() } else { None }, None);
    }

    /// `selection` is text for the notes. `parent` is the window of the message, None for the main window.
    pub fn capture_message(&self, row: &Row, selection: Option<String>, parent: Option<Rc<Frame>>) {
        #[cfg(feature = "tasks")]
        crate::tasks::from_message(self, row, selection, parent);
    }

    /// A task was saved, undone or deleted.
    pub fn tasks_changed(&self) {
        #[cfg(all(feature = "tasks", feature = "mail", not(feature = "calendar")))]
        crate::mail::reader::tasks_changed(self);
        #[cfg(feature = "calendar")]
        crate::calendar::reload(self);
        #[cfg(feature = "mail")]
        crate::mail::shell::refresh_side(self, "tasks");
    }

    /// Calendar at this occurrence.
    pub fn show_occurrence(&self, calendar: i64, uid: &str, start: jiff::Timestamp) {
        #[cfg(feature = "calendar")]
        crate::calendar::show_occurrence(self, calendar, uid, start);
    }

    pub fn address_book(&self) {
        #[cfg(feature = "contacts")]
        crate::contacts::show(self);
    }

    pub fn open_contact_file(&self, path: &Path) {
        #[cfg(feature = "contacts")]
        crate::contacts::open_file(self, path);
    }

    /// New contact form with these values filled in.
    pub fn add_contact(&self, name: &str, email: &str) {
        #[cfg(feature = "contacts")]
        crate::contacts::add(self, name, email);
    }

    /// `account` selects its page. "" opens the first page.
    pub fn open_settings(&self, account: &str) {
        #[cfg(feature = "settings")]
        crate::settings::show(self, account);
    }

    /// Form for a new storage account.
    pub fn add_storage(&self) {
        #[cfg(feature = "settings")]
        crate::settings::setup(self, "storage");
    }

    /// Settings page of this storage account.
    pub fn edit_storage(&self, id: &str) {
        #[cfg(feature = "settings")]
        crate::settings::show(self, &format!("{}{id}", crate::settings::accounts::STORAGE_PREFIX));
    }

    /// File Sharing settings of this mail account.
    pub fn file_sharing(&self, mail: &str) {
        #[cfg(feature = "settings")]
        crate::settings::file_sharing(self, mail);
    }

    /// Put a key into the form of one sending identity. The user saves it.
    pub fn review_key(&self, account: &str, index: usize, address: &str, key: thurn_mail::crypto::KeyInfo) {
        #[cfg(feature = "settings")]
        crate::settings::review_key(self, account, index, address, key);
    }

    /// Files stored in this storage account.
    pub fn stored_files(&self, parent: Option<&Rc<Frame>>, id: &str) {
        #[cfg(feature = "tools")]
        crate::tools::manage(self, parent, id);
    }

    pub fn rule_from_message(&self, row: &Row) {
        #[cfg(feature = "settings")]
        crate::settings::rule_from_message(self, row);
    }

    /// Calendar at this day, with a new event when `create`.
    pub fn calendar_date(&self, date: jiff::civil::Date, create: bool) {
        #[cfg(feature = "calendar")]
        crate::calendar::show_date(self, date, create);
    }

    pub fn calendar_event(&self, event: &thurn_pim::calendar::Occurrence) {
        #[cfg(feature = "calendar")]
        crate::calendar::show_event(self, event);
    }

    /// Event listed earlier by calendar, UID and start. It may have changed since.
    pub fn calendar_occurrence(&self, calendar: i64, uid: &str, start: jiff::Timestamp) {
        #[cfg(feature = "calendar")]
        crate::calendar::show_occurrence(self, calendar, uid, start);
    }

    /// Calendar data behind the invitation bars and the calendar side tab changed.
    pub fn invitations_changed(&self) {
        #[cfg(feature = "mail")]
        {
            crate::mail::calendar_synced(self);
            crate::mail::shell::refresh_side(self, "calendar");
        }
    }

    /// Stored event of an invitation. False when it is gone.
    pub fn calendar_invitation(&self, calendar: i64, id: i64, invitation: &thurn_pim::invite::Invite) -> bool {
        #[cfg(feature = "calendar")]
        return crate::calendar::show_invitation(self, calendar, id, invitation);
        #[cfg(not(feature = "calendar"))]
        false
    }

    /// Calendars, events or tasks in the store changed.
    pub fn calendar_reload(&self) {
        #[cfg(feature = "calendar")]
        crate::calendar::reload(self);
    }

    /// Settings changed. `collections` is set when accounts or subscriptions differ.
    pub fn calendar_settings(&self, old: &thurn_app::config::CalendarPrefs, collections: bool) {
        #[cfg(feature = "calendar")]
        crate::calendar::settings_changed(self, old, collections);
    }

    /// True while the user answers about an unsaved event. `again` runs after the answer.
    pub fn calendar_prevents_quit(&self, again: impl FnOnce(&Rc<Gui>) + 'static) -> bool {
        #[cfg(feature = "calendar")]
        return crate::calendar::prevents_quit(self, again);
        #[cfg(not(feature = "calendar"))]
        false
    }

    /// Tasks or their lists changed outside the Tasks window.
    pub fn refresh_tasks(&self) {
        #[cfg(feature = "tasks")]
        crate::tasks::refresh(self);
    }

    pub fn find_person(&self, query: &str) {
        #[cfg(feature = "contacts")]
        crate::contacts::find(self, query);
    }

    /// `card` is the stored contact, None for a message sender in `account`.
    pub fn contact_card(&self, card: Option<i64>, name: &str, email: &str, account: Option<String>) {
        #[cfg(feature = "contacts")]
        crate::contacts::open_card(self, card, name, email, account);
    }

    pub fn search_tasks(&self, query: &str) {
        #[cfg(feature = "tasks")]
        crate::tasks::search(self, query);
    }

    pub fn reveal_task(&self, id: &str) {
        #[cfg(feature = "tasks")]
        crate::tasks::reveal(self, id);
    }

    pub fn repair_account(&self, account: &str, sign_in: bool) {
        #[cfg(feature = "settings")]
        crate::settings::repair(self, account, sign_in);
    }

    /// A window opened, closed or got a new title.
    pub fn windows_changed(&self) {
        #[cfg(feature = "mail")]
        crate::mail::shell::windows_changed(self);
        crate::system::windows_changed(self);
    }

    /// Online state changed. A message without its text can load now.
    pub fn network_changed(&self) {
        #[cfg(feature = "mail")]
        crate::mail::network_changed(self);
    }

    /// Load config.toml again after it changed on disk.
    pub fn reload_config(&self) {
        #[cfg(feature = "settings")]
        crate::settings::reload_config(self);
    }

    /// Selects the first message. None until its text is on screen, false when it cannot be drawn.
    pub fn first_message_drawn(&self) -> Option<bool> {
        #[cfg(feature = "mail")]
        return crate::mail::first_message_drawn(self);
        #[cfg(not(feature = "mail"))]
        Some(false)
    }

    /// After a settings change. `verdicts` means checks of a message can differ, `invitations` its answer buttons.
    pub fn settings_replaced(&self, verdicts: bool, tags: bool, invitations: bool) {
        #[cfg(feature = "mail")]
        {
            if tags { crate::mail::tags_changed(self); }
            if verdicts || tags { crate::mail::message_scanned(self, None); }
            else if invitations { crate::mail::calendar_synced(self); }
        }
    }

    /// Account names in open composer titles.
    pub fn refresh_compose_titles(&self) {
        #[cfg(feature = "compose")]
        crate::compose::refresh_titles(self);
    }

    /// A send, save or file copy runs. `system::resume_exit` follows when it ends.
    pub fn compose_busy(&self) -> bool {
        #[cfg(feature = "compose")]
        return crate::compose::busy(self);
        #[cfg(not(feature = "compose"))]
        false
    }

    /// False while a composer asks about its text.
    pub fn close_composers(&self) -> bool {
        #[cfg(feature = "compose")]
        return crate::compose::close_all(self);
        #[cfg(not(feature = "compose"))]
        true
    }

    /// True while a task edit keeps the program open.
    pub fn tasks_prevent_quit(&self) -> bool {
        #[cfg(feature = "tasks")]
        return crate::tasks::prevents_quit(self);
        #[cfg(not(feature = "tasks"))]
        false
    }

    /// True while the user answers about unsaved settings. `again` runs after the answer.
    pub fn settings_prevent_quit(&self, again: impl FnOnce(&Rc<Gui>) + 'static) -> bool {
        #[cfg(feature = "settings")]
        if crate::settings::dirty(self) {
            crate::settings::leave(self, again);
            return true;
        }
        false
    }

    /// True while the user answers about an unsaved contact. `again` runs after the answer.
    pub fn contacts_prevent_quit(&self, again: impl FnOnce(&Rc<Gui>) + 'static) -> bool {
        #[cfg(feature = "contacts")]
        return crate::contacts::prevents_quit(self, again);
        #[cfg(not(feature = "contacts"))]
        false
    }

    /// List of VIP senders over `parent`.
    pub fn vip_senders(&self, parent: &Rc<Frame>) {
        #[cfg(feature = "mail")]
        crate::mail::folders::manage_vips(self, Some(parent));
    }

    /// Manage Calendars and Lists.
    pub fn manage_collections(&self) {
        #[cfg(feature = "calendar")]
        crate::calendar::manage(self);
    }

    pub fn new_task_list(&self) {
        #[cfg(feature = "calendar")]
        crate::calendar::new_collection(self, false, thurn_pim::calendar::CollectionKind::Tasks);
    }

    /// Update text sizes, colours and view options after a settings change.
    pub fn apply_view(&self) {
        self.commands_changed();
        #[cfg(feature = "mail")]
        crate::mail::apply_view(self);
    }
}
