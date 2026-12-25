//! Per-account IMAP sync uses a background worker for folder discovery, headers, flags,
//! expunges, and body downloads. A separate connection serves interactive requests. IDLE
//! notifications from watched folders and external Maildir changes wake the worker
//! between polls.

mod watch;
use watch::*;
pub use watch::{CalendarWatch, watch_calendar};
mod push;
pub(crate) use push::*;
mod imap_link;
pub(crate) use imap_link::*;
mod imap_sync;
use imap_sync::*;
mod outbox;
use outbox::*;
mod idle;
use idle::*;
mod interactive;
pub(crate) use interactive::*;

pub(crate) mod body_batch;
pub(crate) mod cache;
pub(crate) use thurn_net::transfer;
mod local;
mod moves;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod trim;
pub use thurn_net::network;
pub mod search;
use network::Network;

use crate::config::{Account, Config, LocalDelete, Window};
use crate::imap::{self, Connected, uid_set};
use crate::store::{CapturedTarget, EditDelta, IdentityKind};
use crate::store::{self, FolderState, Header, Store};
use crate::Paths;
use anyhow::{Context, Result};
use async_imap::extensions::idle::IdleResponse;
use async_imap::types::{Fetch, Flag, NameAttribute};
use futures::TryStreamExt;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{Instant, sleep, sleep_until};

#[derive(Debug)]
pub enum MailUpdate {
    Checked(String),
    Failed { detail: String, retry: Duration, needs_sign_in: bool },
    Download { folder: String, processed: usize, total: usize },
}

#[derive(Debug)]
pub enum Event {
    Mail(String, MailUpdate),
    Status(String),
    Error(String),
    Folders,
    /// A JMAP calendar hint. Reconcile with the server before trusting it.
    Calendar(String),
    Changed(i64),
    /// The body of this message is now available locally.
    Body(i64),
    /// `--once` mode: this account finished its sync.
    Done(String),
    /// Server search results (local message ids).
    Found { generation: u64, ids: Vec<i64> },
}

#[derive(Debug)]
pub enum Cmd {
    /// Acknowledge consumption of earlier commands, including reported failures.
    BatchEnd(mpsc::Sender<()>),
    FetchBody(i64),
    /// As FetchBody, with a receipt for the individual reader request.
    Preview(i64, Option<tokio::sync::oneshot::Sender<()>>),
    Complete(i64),
    SetFlag { id: i64, flag: u8, on: bool },
    /// The receipt confirms the local commit, independently of server latency.
    SaveFlag { id: i64, flag: u8, on: bool, saved: tokio::sync::oneshot::Sender<()> },
    /// Tag or untag (an IMAP/JMAP keyword).
    SetKeyword { id: i64, keyword: String, on: bool },
    /// Send through this account (the draft's account).
    Compose {
        draft: Box<crate::compose::Draft>,
        action: crate::send::ComposeAction,
        reply: mpsc::Sender<Result<String, String>>,
    },
    /// Delete / archive / move a message (server first, then locally).
    Act { id: i64, source: i64, target: crate::actions::Target },
    /// Ask the server to search text; answered with Event::Found.
    ServerSearch { generation: u64, words: Vec<String> },
    Folder(crate::actions::FolderOp),
    /// Send a message built elsewhere as it is (Redirect).
    Transmit(Box<crate::compose::Built>),
}

impl Cmd {
    pub fn save_flag(id: i64, flag: u8, on: bool) -> (Self, impl std::future::Future<Output = bool>) {
        let (saved, receipt) = tokio::sync::oneshot::channel();
        (Self::SaveFlag { id, flag, on, saved }, async { receipt.await.is_ok() })
    }

    fn split_receipt(self) -> (Self, Option<tokio::sync::oneshot::Sender<()>>) {
        match self {
            Self::SaveFlag { id, flag, on, saved } => (Self::SetFlag { id, flag, on }, Some(saved)),
            cmd => (cmd, None),
        }
    }

    /// A dropped command (including a disabled account) also ends the wait.
    /// The usual Body event still refreshes every window on success.
    pub fn preview(id: i64) -> (Self, impl std::future::Future<Output = bool>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Self::Preview(id, Some(tx)), async { rx.await.is_ok() })
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Kick {
    /// Everything, including rediscovery after changes to the folder hierarchy.
    All,
    /// Get new mail for the account. Providers may reuse verified folder mappings.
    Mail,
    Folder(String),
    Local,
}

#[derive(Clone)]
struct Handles {
    manual: tokio::sync::watch::Sender<()>,
    cmd: UnboundedSender<Cmd>,
    kick: UnboundedSender<Kick>,
}

/// Notify a sleeping UI only after an event is available to drain.
#[derive(Clone)]
pub struct EventSender {
    tx: mpsc::Sender<Event>,
    wake: fn(),
    reports: bool,
}

impl EventSender {
    pub fn notifying(tx: mpsc::Sender<Event>, wake: fn()) -> Self {
        Self { tx, wake, reports: false }
    }

    /// Ask for structured mail activity instead of terminal status lines.
    pub fn with_reports(mut self) -> Self {
        self.reports = true;
        self
    }

    pub fn send(&self, event: Event) -> Result<(), mpsc::SendError<Event>> {
        self.tx.send(event)?;
        (self.wake)();
        Ok(())
    }
}

impl From<mpsc::Sender<Event>> for EventSender {
    fn from(tx: mpsc::Sender<Event>) -> Self {
        Self::notifying(tx, || {})
    }
}

pub struct Engine {
    incoming: Option<store::Incoming>,
    _outbox_watch: Option<SignalWatcher>,
    outgoing: tokio::sync::watch::Sender<Arc<Config>>,
    rt: Option<tokio::runtime::Runtime>,
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    activity: Option<trim::Activity>,
    profile: Option<std::fs::File>,
    rewatch: tokio::sync::watch::Sender<()>,
    stop: tokio::sync::watch::Sender<()>,
    drain: Vec<tokio::task::JoinHandle<()>>,
    accounts: HashMap<String, Handles>,
}

impl Engine {
    /// Start syncing every account. `once`: sync to completion, then emit `Done`.
    pub fn start(cfg: &Config, paths: &Paths, ev: mpsc::Sender<Event>, once: bool) -> Result<Self> {
        Self::start_with_store(cfg, paths, ev, once, &Store::open(paths)?)
    }

    pub fn start_with_store(cfg: &Config, paths: &Paths, ev: mpsc::Sender<Event>, once: bool, store: &Store) -> Result<Self> {
        Self::start_with_network(cfg, paths, ev, once, store, Network::new(true))
    }

    pub fn start_with_network(cfg: &Config, paths: &Paths, ev: impl Into<EventSender>, once: bool, store: &Store, network: Network) -> Result<Self> {
        let ev = ev.into();
        let profile = store::verify::sync_guard(paths, cfg)?;
        crate::ensure_crypto();
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
        let mut accounts = HashMap::new();
        let (stop, _) = tokio::sync::watch::channel(());
        let mut drain = Vec::new();
        let (changes, outbox) = tokio::sync::watch::channel(());
        let (outgoing, settings) = tokio::sync::watch::channel(Arc::new(cfg.clone()));
        let outbox_watch = if once || cfg.mail_accounts().next().is_none() {
            None
        } else {
            watch_outbox(paths, changes).map_err(|e| log::warn!("Outbox watcher: {e:#}")).ok()
        };
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        let activity = (!once).then(|| trim::Activity::new(rt.handle()));
        let incoming = cfg.filters.scan_incoming().then(|| {
            let (paths, events) = (paths.clone(), ev.clone());
            store::Incoming::start(store, once, move |rx, stop| crate::filters::scan_incoming(&paths, rx, stop, events))
        });
        for acct in cfg.mail_accounts() {
            if let Err(e) = store.check_graph_cache(acct) {
                let _ = ev.send(Event::Error(format!("{e:#}")));
                let _ = ev.send(Event::Done(acct.name.clone()));
                continue;
            }
            let (cmd_tx, cmd_rx) = unbounded_channel();
            let (kick_tx, kick_rx) = unbounded_channel();
            let (manual, check) = tokio::sync::watch::channel(());
            let ctx = Ctx {
                acct: acct.clone(), paths: paths.clone(), ev: ev.clone(), network: network.clone(),
                #[cfg(all(target_os = "linux", target_env = "gnu"))]
                activity: activity.clone(),
            };
            if acct.receives_graph() {
                rt.spawn(supervise::syncer(ctx.clone(), kick_rx, once, check));
                if !once {
                    drain.push(rt.spawn(interactive::<crate::graph_inbox::GraphRemote>(ctx.clone(), cmd_rx, kick_tx.clone(), None)));
                    drain.push(rt.spawn(scheduler(ctx.clone(), settings.clone(), stop.subscribe(), outbox.clone())));
                }
                accounts.insert(acct.name.clone(), Handles { manual, cmd: cmd_tx, kick: kick_tx });
                continue;
            }
            if acct.is_jmap() {
                rt.spawn(supervise::syncer(ctx.clone(), kick_rx, once, check));
                if !once {
                    drain.push(rt.spawn(interactive::<crate::jmap::JmapRemote>(ctx.clone(), cmd_rx, kick_tx.clone(), None)));
                    drain.push(rt.spawn(scheduler(ctx.clone(), settings.clone(), stop.subscribe(), outbox.clone())));
                    rt.spawn(crate::jmap::pusher(ctx.clone(), kick_tx.clone()));
                }
                accounts.insert(acct.name.clone(), Handles { manual, cmd: cmd_tx, kick: kick_tx });
                continue;
            }
            rt.spawn(supervise::syncer(ctx.clone(), kick_rx, once, check));
            if !once {
                drain.push(rt.spawn(interactive::<Link>(ctx.clone(), cmd_rx, kick_tx.clone(), None)));
                drain.push(rt.spawn(scheduler(ctx.clone(), settings.clone(), stop.subscribe(), outbox.clone())));
                for folder in &acct.sync.watch {
                    rt.spawn(supervise::push_worker(ctx.clone(), kick_tx.clone(), Some(folder.clone())));
                }
            }
            accounts.insert(acct.name.clone(), Handles { manual, cmd: cmd_tx, kick: kick_tx });
        }
        let (rewatch, mut changes) = tokio::sync::watch::channel(());
        if !once && !accounts.is_empty() {
            let (cfg, paths, watched, ev) = (cfg.clone(), paths.clone(), accounts.clone(), ev.clone());
            let mut shutdown = stop.subscribe();
            drain.push(rt.spawn(async move {
                loop {
                    let (cfg, paths, watched) = (cfg.clone(), paths.clone(), watched.clone());
                    let result = tokio::task::spawn_blocking(move || {
                        let watcher = watch_maildir(&cfg, &paths, &watched)?;
                        // Catch changes during registration, including after a rename.
                        for h in watched.values() { let _ = h.kick.send(Kick::Local); }
                        Ok::<_, anyhow::Error>(watcher)
                    }).await;
                    let _watcher = match result {
                        Ok(Ok(watcher)) => Some(watcher),
                        Ok(Err(e)) => { let _ = ev.send(Event::Error(format!("Maildir watcher: {e:#}"))); None }
                        Err(e) => { let _ = ev.send(Event::Error(format!("Maildir watcher: {e}"))); None }
                    };
                    tokio::select! {
                        _ = shutdown.changed() => break,
                        changed = changes.changed() => if changed.is_err() { break; },
                    }
                }
            }));
        }
        for mailbox in &cfg.local {
            let (cmd, commands) = unbounded_channel();
            let (kick, kicks) = unbounded_channel();
            drain.push(rt.spawn(local::worker(mailbox.clone(), paths.clone(), ev.clone(), commands, kicks, once)));
            accounts.insert(mailbox.name.clone(), Handles { cmd, kick, manual: tokio::sync::watch::channel(()).0 });
        }
        Ok(Self {
            rt: Some(rt), accounts, rewatch, stop, drain, incoming, profile: Some(profile),
            _outbox_watch: outbox_watch, outgoing,
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            activity,
        })
    }

    /// Called on a blocking worker before replacing a running engine. Stop
    /// scheduling new sends, finish active sends and drain queued commands.
    pub fn stop(&mut self) {
        let _ = self.stop.send(());
        let _kicks: Vec<_> = self.accounts.drain().map(|(_, h)| h.kick).collect();
        if let Some(rt) = self.rt.take() {
            rt.block_on(async {
                for task in self.drain.drain(..) { let _ = task.await; }
            });
            drop(rt);
        }
        self.incoming.take();
        self.profile.take();
    }

    /// Apply sending preferences to open editors and scheduled mail without reconnecting.
    pub fn update_outgoing(&self, cfg: Arc<Config>) {
        self.outgoing.send_replace(cfg);
    }

    pub fn send(&self, account: &str, mut cmd: Cmd) {
        if let Cmd::Compose { draft, .. } = &mut cmd {
            draft.user_agent = self.outgoing.borrow().compose.user_agent();
        }
        if let Some(h) = self.accounts.get(account) {
            let _ = h.cmd.send(cmd);
        } else if let Cmd::Compose { reply, .. } = cmd {
            let _ = reply.send(Err("Choose an enabled sending account.".into()));
        }
    }

    pub fn compose(&self, draft: crate::compose::Draft, action: crate::send::ComposeAction) -> mpsc::Receiver<Result<String, String>> {
        let (reply, result) = mpsc::channel();
        let account = draft.account.clone();
        self.send(&account, Cmd::Compose { draft: Box::new(draft), action, reply });
        result
    }

    pub fn refresh_maildir_watches(&self) {
        let _ = self.rewatch.send(());
    }

    /// Defer returning unused heap pages until message browsing goes quiet.
    pub fn browsed(&self) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if let Some(activity) = &self.activity {
            activity.browsed();
        }
    }

    /// Return freed editor/dictionary pages after the shared quiet period.
    pub fn composer_closed(&self) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if let Some(activity) = &self.activity {
            activity.composer_closed();
        }
    }

    /// Calendar, contact and task jobs have released their temporary responses,
    /// including when a sync failed. Return unused pages after the shared quiet period.
    pub fn pim_sync_finished(&self) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if let Some(activity) = &self.activity {
            activity.pim_sync_finished();
        }
    }

    /// A user request may interrupt backoff. Push, automatic refresh and
    /// post-edit reconciliation share the kick queue but cannot bypass it.
    pub fn check_now(&self, account: Option<&str>, folder: Option<&str>) {
        for (key, h) in &self.accounts {
            if account.is_none_or(|name| name == key) {
                let _ = h.kick.send(folder.map_or(Kick::Mail, |f| Kick::Folder(f.into())));
                let _ = h.manual.send(());
            }
        }
    }

    pub fn sync_now(&self) {
        for h in self.accounts.values() {
            let _ = h.kick.send(Kick::All);
        }
    }

    /// Get new mail for one account.
    pub fn sync_account(&self, account: &str) {
        if let Some(h) = self.accounts.get(account) {
            let _ = h.kick.send(Kick::All);
        }
    }

    /// Get new mail in one folder.
    pub fn sync_folder(&self, account: &str, folder: &str) {
        if let Some(h) = self.accounts.get(account) {
            let _ = h.kick.send(Kick::Folder(folder.to_string()));
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

#[derive(Clone)]
pub struct Ctx {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    activity: Option<trim::Activity>,
    pub(crate) network: Network,
    pub acct: Account,
    pub paths: Paths,
    pub(crate) ev: EventSender,
}

impl Ctx {
    pub(crate) fn downloaded(&self, messages: usize, bytes: usize) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if let Some(activity) = &self.activity {
            activity.downloaded(messages, bytes);
        }
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        let _ = (messages, bytes);
    }

    /// User actions requiring a server response cannot be acknowledged offline.
    pub(crate) fn offline_command(&self, store: &Store, cmd: &Cmd) -> bool {
        if self.network.online() { return false; }
        let message = match cmd {
            Cmd::Act { id, .. } => {
                if let Ok(Some(folder)) = store.folder_of(*id) {
                    self.send(Event::Changed(folder));
                }
                "Offline · The change requires a connection"
            }
            Cmd::Folder(_) => {
                self.send(Event::Folders);
                "Offline · The change requires a connection"
            }
            Cmd::ServerSearch { .. } => "Offline · Server search requires a connection",
            Cmd::Transmit(_) => "Offline · Message was not redirected",
            _ => return false,
        };
        self.status(message);
        true
    }

    pub(crate) fn checked(&self, message: impl Into<String>) {
        if self.ev.reports {
            self.send(Event::Mail(self.acct.name.clone(), MailUpdate::Checked(message.into())));
        } else {
            self.status(message.into());
        }
    }

    /// Only scheduled sync failures have a retry deadline. Interactive commands do not.
    pub(crate) fn retrying(&self, error: &anyhow::Error, once: bool, attempt: u32) -> Duration {
        let retry = backoff(attempt);
        if self.ev.reports && !once && self.network.online() {
            log::warn!(account = self.acct.name.as_str(), detail:% = format_args!("{error:#}"); "Mail sync failed ({:?}). Retry in {}s", retry::classify(error), retry.as_secs());
            let detail = crate::logging::diagnostic(&format!("{error:#}"));
            let needs_sign_in = retry::needs_sign_in(error);
            self.send(Event::Mail(self.acct.name.clone(), MailUpdate::Failed { detail, retry, needs_sign_in }));
        } else {
            self.sync_failure(error, once, attempt);
        }
        retry
    }

    pub(crate) fn sync_failure(&self, error: &anyhow::Error, once: bool, attempt: u32) {
        if !once && !self.network.online() { return; }
        if !once && network::interrupted(error) {
            if attempt == 0 {
                log::info!(account = self.acct.name.as_str(), detail:% = format_args!("{error:#}"); "Sync interrupted");
                self.status("Connection interrupted. Sync will retry.");
            }
        } else {
            self.error(format!("{error:#}"));
        }
    }

    pub(crate) fn status(&self, msg: impl std::fmt::Display) {
        let msg = msg.to_string();
        log::info!(account = self.acct.name.as_str(); "{msg}");
        self.show_status(&msg);
    }

    // A user needs real folder names in progress messages. Only the file log
    // receives a structured field, so no parsing of folder delimiters is needed.
    pub(crate) fn folder_status(&self, folder: &str, progress: impl std::fmt::Display) {
        log::info!(account = self.acct.name.as_str(), folder; "{progress}");
        self.show_status(&format!("{folder}: {progress}"));
    }

    fn show_status(&self, msg: &str) {
        let _ = self.ev.send(Event::Status(format!("{}: {}", self.acct.label(), crate::logging::diagnostic(msg))));
    }

    pub(crate) fn status_detail(&self, operation: &'static str, msg: impl std::fmt::Display) {
        log::info!(account = self.acct.name.as_str(), detail:% = msg; "{operation}");
        self.show_status(&msg.to_string());
    }

    pub(crate) fn error(&self, msg: impl std::fmt::Display) {
        self.error_detail("Mail operation failed", msg);
    }

    pub(crate) fn error_detail(&self, operation: &'static str, msg: impl std::fmt::Display) {
        let msg = msg.to_string();
        log::error!(account = self.acct.name.as_str(), detail = msg.as_str(); "{operation}");
        let _ = self.ev.send(Event::Error(format!("{}: {}", self.acct.label(), crate::logging::diagnostic(&msg))));
    }
    pub(crate) fn send(&self, e: Event) {
        let _ = self.ev.send(e);
    }
}

/// Progress for the active folder's offline download pass. Recount periodically to
/// pick up interactive downloads and changes made by other clients.
#[derive(Default)]
pub(crate) struct OfflineProgress {
    folder: Option<i64>,
    processed: usize,
    remaining: usize,
    counted: Option<Instant>,
    reported: Option<Instant>,
}

impl OfflineProgress {
    pub(crate) fn begin(&mut self, ctx: &Ctx, store: &Store, fid: i64, name: &str, batch: usize, limit: usize) -> Result<()> {
        let new_pass = self.folder != Some(fid) || self.remaining == 0;
        // Recheck the last page too. A user may have opened or moved messages
        // since the pass began, and JMAP can have additional downloads on hold.
        if new_pass || batch < limit || self.remaining < batch || self.counted.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
            let policy = &ctx.acct.sync;
            let mut remaining = store.body_count(fid, policy.bodies.since(), policy.max_body_size, false)?;
            if policy.attachments == crate::config::Attachments::All {
                remaining += store.body_count(fid, policy.bodies.since(), policy.max_body_size, true)?;
            }
            if ctx.acct.receives_graph() {
                let (_, deferred) = store.body_retry_status(fid, policy.bodies.since(), policy.max_body_size, false)?;
                remaining = remaining.saturating_sub(deferred as usize);
            }
            self.remaining = remaining.max(batch);
            if new_pass {
                self.processed = 0;
                self.reported = None;
            }
            self.folder = Some(fid);
            self.counted = Some(Instant::now());
        }
        self.report(ctx, name);
        Ok(())
    }

    pub(crate) fn skipped(&mut self, ctx: &Ctx, name: &str) {
        self.remaining = self.remaining.saturating_sub(1);
        self.report(ctx, name);
    }

    pub(crate) fn advance(&mut self, ctx: &Ctx, name: &str, n: usize) {
        self.processed += n;
        self.remaining = self.remaining.saturating_sub(n);
        self.report(ctx, name);
    }

    fn report(&mut self, ctx: &Ctx, name: &str) {
        if self.remaining == 0 || self.reported.is_none_or(|t| t.elapsed() >= Duration::from_secs(3)) {
            let total = self.processed + self.remaining;
            if ctx.ev.reports {
                ctx.send(Event::Mail(ctx.acct.name.clone(), MailUpdate::Download {
                    folder: name.into(), processed: self.processed, total,
                }));
            } else {
                ctx.folder_status(name, format!("offline downloads · {} of {total} messages processed ({} remaining)", self.processed, self.remaining));
            }
            self.reported = Some(Instant::now());
        }
    }
}

pub(crate) trait IndexedRemote: Remote + Sized {
    fn bearer(&self) -> Option<&str> { None }
    fn connect(acct: &Account, paths: &Paths) -> impl Future<Output = Result<Self>> + Send;
}

/// Remote operations address messages by folder and folder-local UID across mail protocols.
pub(crate) trait Remote: Send {
    /// IMAP UIDs are valid only in the epoch in which the file was downloaded.
    fn matches_uidvalidity(&mut self, _folder: &str, _epoch: u32) -> impl Future<Output = Result<bool>> + Send { async { Ok(true) } }
    const KIND: IdentityKind = IdentityKind::Imap;
    /// Commit each confirmed command before issuing another. No lock spans a network await.
    fn edit(&mut self, store: &mut Store, targets: &[CapturedTarget], delta: &EditDelta) -> impl Future<Output = Result<()>> + Send;
    fn move_msg(&mut self, t: &CapturedTarget, to: &str, explicit: bool) -> impl Future<Output = Result<()>> + Send;
    fn delete_msg(&mut self, t: &CapturedTarget) -> impl Future<Output = Result<()>> + Send;
    fn append(&mut self, folder: &str, raw: &[u8], flags: u8, date: i64) -> impl Future<Output = Result<()>> + Send;
    /// Permanently delete the messages when emptying a folder.
    fn delete_msgs(&mut self, targets: &[CapturedTarget]) -> impl Future<Output = Result<()>> + Send;
    /// `full`: the new folder's whole name; `parent` + `name`: its parts.
    fn create_folder(&mut self, parent: Option<&str>, name: &str, full: &str) -> impl Future<Output = Result<()>> + Send;
    /// `name`: the new last part; `full`: the new whole name.
    fn rename_folder(&mut self, folder: &str, name: &str, full: &str) -> impl Future<Output = Result<()>> + Send;
    fn delete_folder(&mut self, folder: &str) -> impl Future<Output = Result<()>> + Send;
    fn fetch_message(&mut self, target: &CapturedTarget) -> impl Future<Output = Result<Vec<u8>>> + Send;
}

pub use thurn_net::retry;
use retry::backoff;


pub(crate) mod supervise;

/// Mirror a complete listing. Keep excluded positions so callers can pair
/// each ID with its protocol-specific state without another remote lookup.
pub(crate) fn mirror_folders<'a>(
    acct: &Account, store: &Store, folders: impl Iterator<Item=(&'a str, &'a str, Option<&'a str>)>,
    skip: &std::collections::HashSet<&str>,
) -> Result<Vec<Option<i64>>> {
    use std::collections::HashSet;
    let account = &acct.name;
    let folders: Vec<_> = folders.collect();
    let names: HashMap<_, _> = folders.iter().map(|&(id, name, _)| (id, name)).collect();
    anyhow::ensure!(names.len() == folders.len(), "Duplicate remote folder ID");
    let dirs: HashSet<_> = names.values().map(|name| crate::maildir::folder_dir(account, name, Some("/"))).collect();
    anyhow::ensure!(dirs.len() == folders.len(), "Multiple remote folders map to the same Maildir");
    // Retire vanished IDs before a new folder can reuse the same path.
    let retired: HashSet<_> = store.remote_folders(account)?.into_iter()
        .filter(|(_, _, rid)| !names.contains_key(rid.as_str())).map(|(fid, _, _)| fid).collect();
    if !retired.is_empty() {
        let remaining: Vec<_> = store.folders()?.into_iter()
            .filter(|f| f.account == *account && !retired.contains(&f.id)).map(|f| f.id).collect();
        store.retain_folders(account, &remaining, &HashSet::new())?;
    }
    store.rename_remote_folders(account, &names)?;
    let mut ids = Vec::with_capacity(folders.len());
    for (id, name, role) in folders {
        ids.push(if acct.sync.exclude.iter().any(|n| n == name) || skip.contains(name) { None } else {
            let fid = store.upsert_folder(account, name, Some("/"), role, true)?;
            store.set_folder_remote(fid, id)?;
            Some(fid)
        });
    }
    store.retain_folders(account, &ids.iter().flatten().copied().collect::<Vec<_>>(), skip)?;
    Ok(ids)
}

pub(crate) struct RemoteIndex { store: Store, account: String }
impl RemoteIndex {
    pub(crate) fn release_idle_memory(&mut self) { self.store.release_idle_memory(); }
    pub(crate) fn new(store: Store, acct: &Account) -> Self { Self { store, account: acct.name.clone() } }
    pub(crate) fn mailbox(&self, folder: &str) -> Result<(i64, String)> {
        self.store
            .remote_folders(&self.account)?
            .into_iter()
            .find(|(_, n, _)| n == folder)
            .map(|(f, _, m)| (f, m))
            .with_context(|| format!("unknown mailbox {folder}"))
    }
}

/// Paused Tokio time can jump straight to a timeout before the kernel delivers
/// pending loopback events. Give the kernel a turn before each idle poll.
/// shortcut: heuristic for async fake servers, use a blocking peer (spawn_blocking
/// stops auto-advance) where the test can.
#[cfg(test)]
pub(crate) fn loopback_test(test: impl Future<Output = Result<()>>) -> Result<()> {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    runtime.enable_all().start_paused(true);
    runtime.on_thread_park(|| std::thread::sleep(Duration::from_millis(5)));
    runtime.build()?.block_on(test)
}

#[cfg(any(test, feature = "test-support"))]
pub mod testing;
#[cfg(test)]
mod maildir_tests;

#[test]
fn account_backoff_is_bounded() {
    assert_eq!([0, 1, 5, 6, u32::MAX].map(|n| backoff(n).as_secs()), [15, 30, 480, 480, 480]);
}

#[test]
fn a_manual_check_reaches_a_graph_account_in_backoff() -> Result<()> {
    let (_dir, ctx, store, ..) = testing::fixture();
    let cfg: Config = toml::from_str(r#"
        [[account]]
        name = "g"
        graph = { receive = true }
        [[account.identity]]
        address = "me@example.org"
        [account.auth]
        method = "oauth2"
        provider = "microsoft"
    "#)?;
    // A file in place of the lock directory fails each pass before any network use.
    std::fs::write(ctx.paths.data_dir.join("graph-mail-sync"), "")?;
    let (tx, events) = mpsc::channel();
    let engine = Engine::start_with_store(&cfg, &ctx.paths, tx, false, &store)?;
    let failed = || loop {
        if let Event::Error(e) = events.recv_timeout(backoff(0) / 2)? { return anyhow::Ok(e); }
    };
    let first = failed()?;
    // Without a kick, only the manual signal can end the wait.
    engine.accounts["g"].manual.send(())?;
    assert_eq!(failed()?, first);
    Ok(())
}
