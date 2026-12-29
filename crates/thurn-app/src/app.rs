//! Shared state behind every front end, and the calls it makes back to one.
use crate::{
    activity::Entry, checks, config::Config, contacts, engine::LiveSync, mailbox::{View, changes::{UNDO_TIME, UndoMove}, folders::FolderState, unified::INBOX},
    outgoing::Outbox, refresh::Refresh, reminders::Reminders, runtime, store::{Folder, Row, Store}, sync::{Engine, Event, EventSender, network::Network}, Paths,
};
use std::{
    cell::{Cell, OnceCell, RefCell}, collections::{HashMap, HashSet, VecDeque}, rc::{Rc, Weak},
    sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc}, time::{Duration, Instant},
};

use thurn_pim::invite::Elsewhere;

/// What a front end must show. All calls arrive on the main thread.
pub trait Ui {
    fn status(&self, text: &str, error: bool);
    /// Must not replace a status from a user action, or an error.
    fn background_status(&self, text: &str, error: bool);
    fn private_sync_finished(&self, _failed: bool) {}
    fn alert(&self, title: &str, detail: &str);
    /// Call `then` only after the user picks `action`.
    fn confirm(&self, title: &str, detail: &str, action: &str, then: Box<dyn FnOnce()>);
    fn wake_at(&self, at: Instant);
    fn mail_alert(&self, id: i64, title: &str, body: &str);
    /// `id` is negative. Give it back to `Reminders::target` when the user opens the alert.
    fn event_alert(&self, id: i64, title: &str, body: &str);
    fn sign_in_needed(&self, account: &str, needed: bool);
    /// New history entry. `replaced` is the old one's position, newest first.
    fn activity(&self, entry: &Entry, replaced: Option<usize>);
    fn undo_changed(&self, messages: usize);
    /// The outbox changed, or a countdown moved on.
    fn sends_changed(&self);

    fn folders_loaded(&self, folders: Vec<Folder>);
    fn row_changed(&self, row: Row);
    fn tags_changed(&self);
    fn priorities_changed(&self);
    /// Rows left the list before the worker confirmed it.
    fn hide_rows(&self, ids: &[i64]);
    /// Every queued move ended, successful or not.
    fn moves_finished(&self);
    /// Reload soon. None means any folder.
    fn rows_stale(&self, folder: Option<i64>);
    fn refresh_rows(&self);
    fn reload_rows(&self);

    fn close_messages(&self, ids: &[i64]);
    /// Explicit read or unread. `changed` is false when messages already had that state.
    fn read_state_set(&self, ids: &[i64], changed: bool);
    fn flags_saved(&self, failed_folders: &HashSet<i64>);
    fn body_ready(&self, id: i64);
    fn refresh_message(&self);
    /// None after a folder or account scan.
    fn message_scanned(&self, id: Option<i64>);

    /// `elsewhere` holds answers to invitations given on another device.
    fn calendar_synced(&self, status: &str, elsewhere: Vec<Elsewhere>);
    fn linked_deadlines_changed(&self) {}
    fn contacts_synced(&self, status: &str);
    fn contacts_loaded(&self, address_books: bool);

    fn mail_preferences_changed(&self, _prefs: crate::ui_state::MailPreferences) {}
    fn settings_applying(&self);
    fn settings_applied(&self, result: anyhow::Result<()>, edit: anyhow::Result<Option<&'static str>>);
    fn refresh_settings(&self, cfg: Config, reconnect: bool);
    fn import_complete(&self, notes: Vec<String>);
}

pub struct App {
    pub(crate) weak: Weak<App>,
    ui: OnceCell<Weak<dyn Ui>>,
    pub cfg: RefCell<Arc<Config>>,
    pub paths: Paths,
    pub store: Store,
    pub engine: LiveSync,
    pub services: crate::pim::Services,
    pub(crate) coordination: crate::coordination::Coordination,
    _mail_owner: Option<crate::store::AccountLock>,
    pub network: Network,
    rx: mpsc::Receiver<Event>,
    pub folder_state: FolderState,
    pub view: Cell<View>,
    pub threaded: Cell<bool>,
    pub(crate) mail_snapshot: RefCell<Option<crate::ui_state::MailPreferences>>,
    /// Messages in spam training. A second request must not train them again.
    pub spam_pending: RefCell<HashSet<i64>>,
    /// Original folder of each moved message until Undo expires.
    pub last_act: RefCell<Option<(Vec<UndoMove>, Instant)>>,
    pub pending_flags: Cell<usize>,
    /// Notify only for messages above this inbox ID watermark.
    pub(crate) notified_upto: Cell<i64>,
    pub(crate) notification_pending: Cell<bool>,
    pub(crate) launched: i64,
    pub(crate) synced_inboxes: Vec<i64>,
    /// Contents of .eml files opened outside the store, by negative ID.
    pub files: RefCell<HashMap<i64, Arc<Vec<u8>>>>,
    pub manual_scan: RefCell<Option<Arc<AtomicBool>>>,
    /// Account and folder, for Move Again.
    pub last_move: RefCell<Option<(String, String)>>,
    pub outbox: Outbox,
    pub activity: RefCell<VecDeque<Entry>>,
    pub contact_sync: Refresh,
    pub calendar_sync: Refresh,
    pub(crate) checking_deadlines: Cell<bool>,
    pub(crate) deadlines_again: Cell<bool>,
    pub(crate) calendar_timer: RefCell<Option<runtime::Timer>>,
    /// Event, occurrence and answer, so "Later" stays quiet until the next start.
    pub(crate) asked_elsewhere: RefCell<HashSet<(String, i64, String)>>,
    pub invite_check_due: Cell<bool>,
    pub reminders: Reminders,
    pub contacts: contacts::Book,
    pub contacts_generation: Cell<u64>,
    /// The last reload whose outcome has reached the UI.
    pub(crate) contacts_settled: Cell<u64>,
    pub checks: checks::Background,
    pub checks_dirty: Arc<AtomicBool>,
}

impl App {
    /// Open the store and start sync. Attach a front end before the first event.
    pub fn start(paths: Paths, cfg: Config, network: Network) -> anyhow::Result<Rc<Self>> {
        Self::start_with_services(paths, cfg, network, crate::pim::Services::ALL)
    }

    pub fn start_with_services(paths: Paths, cfg: Config, network: Network, services: crate::pim::Services) -> anyhow::Result<Rc<Self>> {
        crate::ensure_crypto();
        crate::events::text::set_twelve_hour(cfg.calendar.twelve_hour());
        let (tx, rx) = mpsc::channel();
        let tx = EventSender::notifying(tx, runtime::wake).with_reports();
        let store = Store::open(&paths)?;
        #[cfg(unix)]
        crate::store::privacy::upgrade_in_background(&paths);
        if services.mail {
            let tmp = paths.tmp();
            std::thread::spawn(move || crate::attachments::remove_old_copies(&tmp, std::time::Duration::from_secs(24 * 60 * 60)));
        }
        let launched = jiff::Timestamp::now().as_second();
        // Hold ownership across engine restarts, including the gap during storage edits.
        let (owner, engine, notified_upto, synced_inboxes) = if services.mail {
            let lock = crate::coordination::claim(&paths, "mail")?
                .ok_or_else(|| anyhow::anyhow!("Another Thurn mail window is using this profile. Close it before starting another mail client."))?;
            let upto = store.max_message_id()?;
            let inboxes = store.synced_inbox_ids()?;
            let engine = Engine::start_with_network(&cfg, &paths, tx.clone(), false, &store, network.clone())?;
            (Some(lock), Some(engine), upto, inboxes)
        } else { (None, None, 0, vec![]) };
        let checks_dirty: Arc<AtomicBool> = Default::default();
        let mark_dirty = {
            let dirty = checks_dirty.clone();
            move || if !dirty.swap(true, Ordering::AcqRel) { runtime::wake(); }
        };
        let contacts = contacts::Book::default();
        let checks = if services.mail {
            Store::start_header_backfill(cfg.mail_accounts().map(|a| a.name.clone()).collect(), paths.clone(), mark_dirty.clone());
            checks::start_background(contacts.clone(), &paths, mark_dirty)
        } else { checks::Background::disabled() };
        Ok(Rc::new_cyclic(|weak| Self {
            weak: weak.clone(),
            ui: OnceCell::new(),
            cfg: RefCell::new(Arc::new(cfg)),
            paths, store,
            engine: LiveSync::new(engine, tx),
            services, _mail_owner: owner, coordination: Default::default(),
            network, rx,
            folder_state: Default::default(),
            view: Cell::new(View::Unified(INBOX)),
            threaded: Cell::new(true),
            mail_snapshot: Default::default(),
            spam_pending: Default::default(),
            last_act: Default::default(),
            pending_flags: Default::default(),
            notified_upto: Cell::new(notified_upto),
            notification_pending: Default::default(),
            launched, synced_inboxes,
            files: Default::default(),
            manual_scan: Default::default(),
            last_move: Default::default(),
            outbox: Default::default(),
            activity: Default::default(),
            contact_sync: Default::default(),
            calendar_sync: Default::default(),
            checking_deadlines: Cell::new(false),
            deadlines_again: Cell::new(false),
            calendar_timer: Default::default(),
            asked_elsewhere: Default::default(),
            invite_check_due: Default::default(),
            reminders: Default::default(),
            contacts,
            contacts_generation: Default::default(),
            contacts_settled: Default::default(),
            checks, checks_dirty,
        }))
    }

    /// Call once.
    pub fn attach(&self, ui: Weak<dyn Ui>) {
        assert!(self.ui.set(ui).is_ok(), "front end already attached");
    }

    pub fn cfg(&self) -> Arc<Config> { self.cfg.borrow().clone() }

    pub fn rc(&self) -> Rc<Self> {
        self.weak.upgrade().expect("live app")
    }

    /// No-op while the window is being created or destroyed.
    pub fn ui(&self, call: impl FnOnce(&dyn Ui)) {
        if let Some(ui) = self.ui.get().and_then(Weak::upgrade) { call(&*ui); }
    }

    pub fn set_status(&self, text: &str, error: bool) {
        self.ui(|ui| ui.status(text, error));
    }

    pub fn background_status(&self, text: &str, error: bool) {
        self.ui(|ui| ui.background_status(text, error));
    }

    /// Handle worker events for at most `budget`, so input stays responsive.
    pub fn handle_events(&self, budget: Duration) {
        let started = Instant::now();
        while started.elapsed() < budget && let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Mail(key, update) => self.mail_activity(key, update),
                Event::Status(s) => {
                    self.record_activity(&s, false);
                    self.background_status(&s, false);
                }
                Event::Error(e) => {
                    self.record_activity(&e, true);
                    self.background_status(&e, true);
                }
                Event::Calendar(account) => if self.services.calendar { self.calendar_sync.request_for(account); },
                Event::Folders => {
                    self.folder_state.dirty.set(true);
                    self.ui(|ui| ui.rows_stale(None));
                }
                Event::Changed(folder) => {
                    self.checks.notify();
                    self.folder_state.dirty.set(true);
                    self.ui(|ui| ui.rows_stale(Some(folder)));
                }
                Event::Body(id) => {
                    if self.folder_state.vip_pending.borrow().contains(&id) { self.notify_new_mail(); }
                    self.checks.notify();
                    self.ui(|ui| ui.body_ready(id));
                }
                Event::Done(_) | Event::Found { .. } => {}
            }
        }
        if started.elapsed() >= budget { runtime::wake(); }
    }

    /// Reload folders after a short pause, so a burst of changes costs one load.
    pub fn reload_stale_folders(&self) {
        if self.folder_state.last_load.get().elapsed() > FOLDER_DEBOUNCE
            && !self.folder_state.loading.get() && self.folder_state.dirty.replace(false) {
            self.reload_folders();
        }
    }

    pub fn expire_undo(&self) {
        if self.last_act.borrow().as_ref().is_some_and(|(_, at)| at.elapsed() > UNDO_TIME) {
            self.last_act.borrow_mut().take();
            self.ui(|ui| ui.undo_changed(0));
        }
    }

    /// Clients report whether a service is enabled and free of editor writes.
    /// The application owns the online, engine and reconfiguration checks.
    pub fn poll_pim(&self, contacts_ready: bool, calendar_ready: bool) {
        if !self.engine.available() || self.engine.applying.get() || !self.network.online() { return; }
        if self.services.contacts && contacts_ready { self.refresh_contacts_if_due(); }
        if self.services.calendar && calendar_ready { self.refresh_calendar_if_due(); }
    }

    pub fn process_pending(&self, contacts_ready: bool, calendar_ready: bool) {
        self.poll_pim(contacts_ready, calendar_ready);
        if !self.services.mail { return; }
        self.flush_sends(Instant::now());
        self.handle_events(Duration::from_millis(6));
        self.reload_stale_folders();
        self.expire_undo();
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.services.mail { return None; }
        let folders = (self.folder_state.dirty.get() && !self.folder_state.loading.get())
            .then(|| self.folder_state.last_load.get() + FOLDER_DEBOUNCE);
        let undo = self.last_act.borrow().as_ref().map(|(_, at)| *at + UNDO_TIME);
        let sends = self.outbox.pending.borrow().iter().map(|p| p.due).min()
            .map(|due| due.min(Instant::now() + Duration::from_secs(1)));
        folders.into_iter().chain(undo).chain(sends).min()
    }
}

const FOLDER_DEBOUNCE: Duration = Duration::from_millis(700);
