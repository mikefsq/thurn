//! Per-account IMAP sync uses a background worker for folder discovery, headers, flags,
//! expunges, and body downloads. A separate connection serves interactive requests. IDLE
//! notifications from watched folders and external Maildir changes wake the worker
//! between polls.

pub(crate) mod body_batch;
pub(crate) mod transfer;
mod local;
mod moves;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod trim;
pub mod network;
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

const HEADER_QUERY: &str = "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE \
     BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES X-PRIORITY IMPORTANCE PRIORITY)])";
/// Retry without BODYSTRUCTURE when the server returns an unreadable structure. These messages
/// require a complete body download.
const HEADER_QUERY_PLAIN: &str = "(UID FLAGS INTERNALDATE RFC822.SIZE \
     BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES X-PRIORITY IMPORTANCE PRIORITY)])";
const HEADER_CHUNK: usize = 500;
/// After a failed chunk: retry in pieces this small.
const HEADER_RETRY_CHUNK: usize = 50;
const BODY_BATCH_BYTES: u64 = 20 << 20;
/// Messages per body FETCH (fewer round trips for small mail).
const BODY_BATCH_MAX: usize = 1000;
/// Batches per fetch_bodies call; push wakeups are checked between calls.
const BODY_BATCHES_PER_CALL: usize = 8;
/// On push wakeups only this many recent messages get their flags rechecked
/// (servers without CONDSTORE, e.g. Exchange, would otherwise resend all flags).
const RECENT_FLAG_WINDOW: u32 = 2000;

#[derive(Debug)]
pub enum Event {
    Status(String),
    Error(String),
    Folders,
    Changed(i64),
    /// The body of this message is now available locally.
    Body(i64),
    /// `--once` mode: this account finished its sync.
    Done(String),
    /// Server search results (local message ids).
    Found(Vec<i64>),
}

#[derive(Debug)]
pub enum Cmd {
    /// Acknowledge consumption of earlier commands, including reported failures.
    BatchEnd(mpsc::Sender<()>),
    FetchBody(i64),
    Complete(i64),
    SetFlag { id: i64, flag: u8, on: bool },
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
    ServerSearch(Vec<String>),
    Folder(crate::actions::FolderOp),
    /// Send a message built elsewhere as it is (Redirect).
    Transmit(Box<crate::compose::Built>),
}

#[derive(Debug, PartialEq)]
pub(crate) enum Kick {
    /// Everything: folder list, all folders.
    All,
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
}

impl EventSender {
    pub fn notifying(tx: mpsc::Sender<Event>, wake: fn()) -> Self {
        Self { tx, wake }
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
        let incoming = cfg.filters.scan_incoming().then(|| store::Incoming::start(store, paths, once, ev.clone()));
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
                rt.spawn(crate::graph_inbox::syncer(ctx.clone(), kick_rx, once));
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

    /// A user request may interrupt backoff. Push, automatic refresh and
    /// post-edit reconciliation share the kick queue but cannot bypass it.
    pub fn check_now(&self, account: Option<&str>, folder: Option<&str>) {
        for (key, h) in &self.accounts {
            if account.is_none_or(|name| name == key) {
                let _ = h.kick.send(folder.map_or(Kick::All, |f| Kick::Folder(f.into())));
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
pub(crate) struct Ctx {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    activity: Option<trim::Activity>,
    pub(crate) network: Network,
    pub(crate) acct: Account,
    pub(crate) paths: Paths,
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
            Cmd::ServerSearch(_) => "Offline · Server search requires a connection",
            Cmd::Transmit(_) => "Offline · Message was not redirected",
            _ => return false,
        };
        self.status(message);
        true
    }

    pub(crate) fn sync_failure(&self, error: &anyhow::Error, once: bool, attempt: u32) {
        if !once && !self.network.online() { return; }
        if !once && network::interrupted(error) {
            if attempt == 0 {
                log::info!(account = self.acct.name.as_str(); "Sync interrupted: {error:#}");
                self.status("Connection interrupted. Sync will retry.");
            }
        } else {
            self.error(format!("{error:#}"));
        }
    }

    pub(crate) fn status(&self, msg: impl std::fmt::Display) {
        let msg = msg.to_string();
        log::info!(account = self.acct.name.as_str(); "{msg}");
        let _ = self.ev.send(Event::Status(format!("{}: {}", self.acct.label(), crate::logging::diagnostic(&msg))));
    }
    pub(crate) fn error(&self, msg: impl std::fmt::Display) {
        let msg = msg.to_string();
        log::error!(account = self.acct.name.as_str(); "{msg}");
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
                let (_, deferred) = store.body_retry_status(fid, policy.bodies.since(), policy.max_body_size)?;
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
            ctx.status(format!("{name}: offline downloads · {} of {total} messages processed ({} remaining)", self.processed, self.remaining));
            self.reported = Some(Instant::now());
        }
    }
}

/// A connection that remembers which folder is selected.
pub(crate) struct Link {
    c: Connected,
    selected: Option<String>,
    epoch: Option<u32>,
    object_mailbox: Option<(u32, String)>,
    acct: Account,
    paths: Paths,
}

impl Link {
    async fn open(ctx: &Ctx) -> Result<Self> {
        Self::connect(&ctx.acct, &ctx.paths).await
    }

    /// The IMAP session itself (subscriptions).
    pub(crate) fn session(&mut self) -> &mut crate::imap::Conn {
        &mut self.c.session
    }

    pub(crate) async fn connect(acct: &Account, paths: &Paths) -> Result<Self> {
        let server = acct.server();
        log::info!(account = acct.name.as_str(); "connecting to {server}");
        let c = imap::connect(acct, paths).await.with_context(|| format!("connecting to {server}"))?;
        log::info!(account = acct.name.as_str(); "connected (CONDSTORE {})", if c.condstore { "yes" } else { "no" });
        Ok(Self { c, selected: None, epoch: None, object_mailbox: None, acct: acct.clone(), paths: paths.clone() })
    }

    /// Reconnect and reselect the folder after a parse error leaves the IMAP session state
    /// unknown.
    async fn reconnect(&mut self) -> Result<()> {
        let folder = self.selected.take();
        let epoch = self.epoch.take();
        log::info!(account = self.acct.name.as_str(); "reconnecting");
        self.c = imap::connect(&self.acct, &self.paths).await.context("reconnecting")?;
        if let Some(f) = folder {
            self.select(&f).await?;
            anyhow::ensure!(self.epoch == epoch && epoch.is_some(), "Mailbox changed during reconnect");
        }
        Ok(())
    }

    /// BODYSTRUCTUREs for a batch; UIDs whose structure can't be read (after
    /// narrowing down in pieces) are returned separately.
    async fn fetch_structures(&mut self, batch: &[u32]) -> Result<(Vec<(u32, crate::partial::Node)>, Vec<u32>)> {
        let read = |f: Vec<Fetch>| -> Vec<(u32, crate::partial::Node)> {
            f.iter().filter_map(|f| Some((f.uid?, to_node(f.bodystructure()?)))).collect()
        };
        let first = match self.uid_fetch(&uid_set(batch), "(UID BODYSTRUCTURE)").await {
            Ok(f) => return Ok((read(f), vec![])),
            Err(e) if network::interrupted(&e) => return Err(e),
            Err(e) => e,
        };
        log::warn!(account = self.acct.name.as_str(); "structure of {} messages failed ({}); narrowing down", batch.len(), brief(&first));
        let (mut ok, mut bad) = (vec![], vec![]);
        for piece in batch.chunks(HEADER_RETRY_CHUNK) {
            self.reconnect().await?;
            match self.uid_fetch(&uid_set(piece), "(UID BODYSTRUCTURE)").await {
                Ok(f) => ok.extend(read(f)),
                Err(e) if network::interrupted(&e) => return Err(e),
                Err(_) => {
                    // Fall back to a full download only for the individual messages that fail to
                    // parse.
                    self.reconnect().await?;
                    for &uid in piece {
                        match self.uid_fetch(&uid.to_string(), "(UID BODYSTRUCTURE)").await {
                            Ok(f) => ok.extend(read(f)),
                            Err(e) if network::interrupted(&e) => return Err(e),
                            Err(e) => {
                                log::warn!(account = self.acct.name.as_str(); "UID {uid}: structure unreadable ({}); downloading it whole", brief(&e));
                                bad.push(uid);
                                self.reconnect().await?;
                            }
                        }
                    }
                }
            }
        }
        Ok((ok, bad))
    }

    /// Retry failed header batches in smaller groups, then omit BODYSTRUCTURE if the response
    /// remains unreadable.
    async fn fetch_headers(&mut self, name: &str, chunk: &[u32]) -> Result<Vec<Fetch>> {
        let first = match self.uid_fetch(&uid_set(chunk), HEADER_QUERY).await {
            Ok(f) => return Ok(f),
            Err(e) if network::interrupted(&e) => return Err(e),
            Err(e) => e,
        };
        log::warn!(
            account = self.acct.name.as_str(); "{name}: headers of UIDs {}-{} failed ({}); retrying in pieces",
            chunk[0],
            chunk[chunk.len() - 1],
            brief(&first)
        );
        let mut out = vec![];
        for piece in chunk.chunks(HEADER_RETRY_CHUNK) {
            self.reconnect().await?;
            match self.uid_fetch(&uid_set(piece), HEADER_QUERY).await {
                Ok(f) => out.extend(f),
                Err(e) if network::interrupted(&e) => return Err(e),
                Err(e) => {
                    log::warn!(
                        account = self.acct.name.as_str(); "{name}: UIDs {}-{} again ({}); fetching them without their structure",
                        piece[0],
                        piece[piece.len() - 1],
                        brief(&e)
                    );
                    self.reconnect().await?;
                    out.extend(self.uid_fetch(&uid_set(piece), HEADER_QUERY_PLAIN).await.with_context(|| {
                        format!("fetching headers of UIDs {}-{}", piece[0], piece[piece.len() - 1])
                    })?);
                }
            }
        }
        Ok(out)
    }

    async fn select(&mut self, name: &str) -> Result<imap::object_ids::Selection> {
        self.selected = None;
        self.epoch = None;
        self.object_mailbox = None;
        let mb = if self.c.objectid {
            imap::object_ids::select(&mut self.c.session, name, self.c.condstore).await
                .with_context(|| format!("selecting {name}"))?
        } else {
            let m = if self.c.condstore {
                self.c.session.select_condstore(name).await
            } else {
                self.c.session.select(name).await
            }.with_context(|| format!("selecting {name}"))?;
            imap::object_ids::Selection {
                exists: m.exists, uid_validity: m.uid_validity, highest_modseq: m.highest_modseq, mailbox_id: None,
            }
        };
        self.object_mailbox = mb.uid_validity.zip(mb.mailbox_id.clone());
        self.epoch = mb.uid_validity;
        self.selected = Some(name.to_string());
        Ok(mb)
    }

    async fn ensure_selected(&mut self, name: &str) -> Result<()> {
        if self.selected.as_deref() != Some(name) {
            self.select(name).await?;
        }
        Ok(())
    }

    async fn check_epoch(&mut self, folder: &str, epoch: u32) -> Result<()> {
        self.ensure_selected(folder).await?;
        if epoch == 0 || self.epoch != Some(epoch) {
            self.selected = None;
            self.epoch = None;
            anyhow::bail!(FolderChanged(folder.to_owned()));
        }
        Ok(())
    }

    /// UIDs in a folder whose text contains all the words (server-side).
    pub(crate) async fn search_text(&mut self, folder: &str, words: &[String]) -> Result<Vec<u32>> {
        self.ensure_selected(folder).await?;
        let terms: Vec<String> = words.iter().map(|w| format!("TEXT \"{}\"", w.replace(['\\', '"'], ""))).collect();
        let found = self.c.session.uid_search(format!("CHARSET UTF-8 {}", terms.join(" "))).await?;
        Ok(found.into_iter().collect())
    }

    /// The whole message, exactly as the server has it.
    pub(crate) async fn fetch_full(&mut self, folder: &str, uid: u32) -> Result<Vec<u8>> {
        self.ensure_selected(folder).await?;
        let fetches = self.uid_fetch(&uid.to_string(), "(UID BODY.PEEK[])").await?;
        Ok(fetches.iter().filter(|f| f.uid == Some(uid)).find_map(|f| f.body()).context("message is gone on the server")?.to_vec())
    }

    async fn uid_fetch(&mut self, set: &str, query: &str) -> Result<Vec<Fetch>> {
        Ok(self.c.session.uid_fetch(set, query).await?.try_collect().await?)
    }

    // The streaming uid_store/uid_expunge adapters discard tagged NO and BAD.
    // A drained stream therefore cannot acknowledge an edit.
    async fn store_op(&mut self, set: &str, op: &str, flags: &str) -> Result<()> {
        self.c.session.run_command_and_check_ok(format!("UID STORE {set} {op}FLAGS.SILENT ({flags})")).await?;
        Ok(())
    }

}

#[derive(Debug)]
struct FolderChanged(String);
impl std::fmt::Display for FolderChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} changed on the server. Sync it before trying again.", self.0)
    }
}
impl std::error::Error for FolderChanged {}

impl IndexedRemote for Link {
    async fn connect(acct: &Account, paths: &Paths) -> Result<Self> { Self::connect(acct, paths).await }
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

/// A folder name as IMAP wants it (modified UTF-7, RFC 3501 5.1.3).
fn imap_utf7(name: &str) -> String {
    use base64::Engine;
    let mut out = String::new();
    let mut wide: Vec<u16> = vec![];
    let flush = |wide: &mut Vec<u16>, out: &mut String| {
        if !wide.is_empty() {
            let bytes: Vec<u8> = wide.iter().flat_map(|u| u.to_be_bytes()).collect();
            let b = base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes).replace('/', ",");
            out.push('&');
            out.push_str(&b);
            out.push('-');
            wide.clear();
        }
    };
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut wide, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            wide.extend(c.encode_utf16(&mut [0; 2]).iter());
        }
    }
    flush(&mut wide, &mut out);
    out
}

fn imap_folder_path(full: &str, name: &str) -> Result<String> {
    let parent = full.strip_suffix(name).context("folder path does not end with the new name")?;
    Ok(format!("{parent}{}", imap_utf7(name)))
}

impl Remote for Link {
    async fn matches_uidvalidity(&mut self, folder: &str, epoch: u32) -> Result<bool> {
        Ok(self.select(folder).await?.uid_validity == Some(epoch))
    }

    async fn fetch_message(&mut self, t: &CapturedTarget) -> Result<Vec<u8>> {
        self.check_epoch(&t.name, t.epoch()?).await?;
        self.fetch_full(&t.name, t.uid).await
    }

    async fn edit(&mut self, store: &mut Store, targets: &[CapturedTarget], delta: &EditDelta) -> Result<()> {
        let Some(first) = targets.first() else { return Ok(()) };
        anyhow::ensure!(targets.iter().all(|t| t.folder == first.folder && t.identity == first.identity), "Mixed IMAP generations");
        self.check_epoch(&first.name, first.epoch()?).await?;
        let set = uid_set(&targets.iter().map(|t| t.uid).collect::<Vec<_>>());
        for (op, adding) in [("+", true), ("-", false)] {
            let applied = match delta {
                EditDelta::Flags(add, rem) => {
                    let bits = if adding { *add } else { *rem };
                    if bits == 0 { continue; }
                    self.store_op(&set, op, &flag_names(bits)).await?;
                    if adding { EditDelta::Flags(bits, 0) } else { EditDelta::Flags(0, bits) }
                }
                EditDelta::Keywords(add, rem) => {
                    let keys: Vec<_> = (if adding { add } else { rem }).iter()
                        .filter(|k| self.acct.validate_keyword(k).is_ok()).cloned().collect();
                    if keys.is_empty() { continue; }
                    self.store_op(&set, op, &keys.join(" ")).await?;
                    if adding { EditDelta::Keywords(keys, vec![]) } else { EditDelta::Keywords(vec![], keys) }
                }
            };
            store.ack(targets, &applied)?;
        }
        Ok(())
    }

    async fn move_msg(&mut self, t: &CapturedTarget, to: &str, explicit: bool) -> Result<()> {
        self.move_to(t, to, explicit).await
    }

    async fn delete_msg(&mut self, t: &CapturedTarget) -> Result<()> {
        self.expunge_uid(t).await
    }

    async fn append(&mut self, folder: &str, raw: &[u8], flags: u8, date: i64) -> Result<()> {
        let date = append_date(date);
        let flags = format!("({})", flag_names(flags));
        Ok(self.c.session.append(folder, Some(&flags), date.as_deref(), raw).await?)
    }

    async fn delete_msgs(&mut self, targets: &[CapturedTarget]) -> Result<()> {
        let Some(first) = targets.first() else { return Ok(()) };
        self.check_epoch(&first.name, first.epoch()?).await?;
        let uids: Vec<_> = targets.iter().map(|t| t.uid).collect();
        for chunk in uids.chunks(500) {
            let set = uid_set(chunk);
            self.store_op(&set, "+", &flag_names(store::DELETED)).await?;
            if self.c.uidplus {
                self.c.session.run_command_and_check_ok(format!("UID EXPUNGE {set}")).await?;
            }
        }
        if !self.c.uidplus {
            // EXPUNGE includes messages marked deleted by other clients.
            self.c.session.run_command_and_check_ok("EXPUNGE").await?;
        }
        Ok(())
    }

    async fn create_folder(&mut self, _parent: Option<&str>, name: &str, full: &str) -> Result<()> {
        let wire_name = imap_folder_path(full, name)?;
        self.c.session.create(&wire_name).await?;
        let _ = self.c.session.subscribe(&wire_name).await;
        Ok(())
    }

    async fn rename_folder(&mut self, folder: &str, name: &str, full: &str) -> Result<()> {
        let wire_name = imap_folder_path(full, name)?;
        if self.selected.as_deref() == Some(folder) {
            self.c.session.close().await?;
            self.selected = None;
            self.epoch = None;
        }
        self.c.session.rename(folder, &wire_name).await?;
        let _ = self.c.session.unsubscribe(folder).await;
        let _ = self.c.session.subscribe(&wire_name).await;
        Ok(())
    }

    async fn delete_folder(&mut self, folder: &str) -> Result<()> {
        if self.selected.as_deref() == Some(folder) {
            self.c.session.close().await?;
            self.selected = None;
            self.epoch = None;
        }
        self.c.session.delete(folder).await?;
        let _ = self.c.session.unsubscribe(folder).await;
        Ok(())
    }
}

fn flag_names(flags: u8) -> String {
    [(store::SEEN, "\\Seen"), (store::ANSWERED, "\\Answered"), (store::FLAGGED, "\\Flagged"), (store::DELETED, "\\Deleted"), (store::DRAFT, "\\Draft"), (store::FORWARDED, "$Forwarded")]
        .iter()
        .filter(|(f, _)| flags & f != 0)
        .map(|(_, n)| *n)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Wake each account's syncer when its part of the Maildir changes (each
/// account's mail folder, wherever its `mail_dir` puts it).
fn watch_maildir(cfg: &Config, paths: &Paths, accounts: &HashMap<String, Handles>) -> Result<impl Send + use<>> {
    let _location = store::rename::location_lock(paths, false)?;
    let dirs = if paths.config_file.try_exists()? { Some(paths.mail_locations()?.0) } else { None };
    // Route each filesystem event to the account owning the first path component.
    let own: Vec<(std::path::PathBuf, UnboundedSender<Kick>)> = cfg
        .accounts
        .iter()
        .filter_map(|a| {
            let dir = match &dirs {
                Some(dirs) => dirs.get(&a.name)?.clone(),
                None => paths.mail().join(a.maildir_leaf()),
            };
            Some((dir, accounts.get(&a.name)?.kick.clone()))
        })
        .collect();
    for (dir, _) in &own {
        crate::platform::permissions::private_dir().recursive(true).create(dir)?;
    }
    #[cfg(target_os = "macos")]
    let fallback = macos::watch(&own)?;
    let events = watch_events(own);
    #[cfg(target_os = "macos")]
    return Ok((fallback, events.map_err(|e| log::warn!("Maildir FSEvents unavailable: {e}")).ok()));
    #[cfg(not(target_os = "macos"))]
    events
}

fn watch_events(own: Vec<(std::path::PathBuf, UnboundedSender<Kick>)>) -> Result<notify::RecommendedWatcher> {
    use notify::{EventKind, Watcher, event::{CreateKind, ModifyKind, RenameMode}};
    let watched: Vec<_> = own.iter().map(|(d, _)| d.clone()).collect();
    // Ignore read events so scanning the Maildir cannot wake the syncer again.
    let config = notify::Config::default().with_event_kinds(notify::EventKindMask::CORE);
    let mut w = notify::RecommendedWatcher::new(move |res: notify::Result<notify::Event>| {
        let ev = match res {
            Ok(ev) if !ev.need_rescan() => ev,
            // An overflow can omit both paths and individual events. Wake
            // each account once and let the normal scan skip unchanged folders.
            _ => {
                for (_, tx) in &own { let _ = tx.send(Kick::Local); }
                return;
            }
        };
        if matches!(ev.kind, notify::EventKind::Access(_)) {
            return;
        }
        for (i, p) in ev.paths.iter().enumerate() {
            let Some((relative, tx)) = own.iter().find_map(|(root, tx)| {
                p.strip_prefix(root).ok().map(|relative| (relative, tx))
            }) else { continue };
            // Only directory names within this account identify Maildir staging.
            // After cur/ or new/ the remaining component is a message filename.
            let staged = relative.iter().take_while(|c| *c != "cur" && *c != "new").any(|c| c == "tmp");
            if staged { continue; }
            // Windows reports FILE_ACTION_MODIFIED on cur/new and their
            // ancestors during delivery. Keep in-place message edits and
            // let the create, rename and remove events track membership.
            if cfg!(windows)
                && matches!(ev.kind, EventKind::Modify(ModifyKind::Any))
                && !relative.parent().is_some_and(|d| d.ends_with("cur") || d.ends_with("new"))
            {
                continue;
            }
            // Ignore only the destination of our own publication. A move out
            // of cur/new, flag rename or deletion must still trigger a scan.
            let published = match ev.kind {
                EventKind::Create(CreateKind::File) | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => true,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => i == 1,
                _ => false,
            };
            if published && crate::maildir::just_downloaded(p) { continue; }
            let _ = tx.send(Kick::Local);
        }
    }, config)?;
    for d in watched {
        w.watch(&d, notify::RecursiveMode::Recursive)?;
    }
    Ok(w)
}

/// Parser input may contain entire messages. Keep only a private reference.
pub(crate) fn brief(e: &anyhow::Error) -> String {
    let full = format!("{e:#}");
    let Some((_, input)) = full.split_once("input: [") else { return full };
    format!("Unreadable IMAP response [reference {}]", crate::logging::request_ref(input))
}

pub(crate) mod retry;
use retry::backoff;


pub(crate) mod supervise;

async fn run_syncer(
    ctx: &Ctx,
    kicks: &mut UnboundedReceiver<Kick>,
    once: bool,
    attempt: &mut u32,
    connection: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    if ctx.acct.sync.headers == Window::None {
        ctx.status("sync disabled (headers = none)");
        return if once { Ok(()) } else { std::future::pending().await };
    }
    ctx.status("connecting");
    let mut link = ctx.network.read(Link::open(ctx)).await?;
    let mut store = Store::open(&ctx.paths)?;

    let (mut folders, mut complete) = list_folders(&mut link, &mut store, &ctx.acct).await?;
    ctx.send(Event::Folders);
    link.recover_moves(ctx, &mut store).await?;
    push_local(ctx, &mut link, &mut store).await?;
    for (id, name) in &folders {
        complete &= sync_folder_isolated(ctx, &mut link, &mut store, *id, name, true).await?;
    }
    store.record_inventory(&ctx.acct, complete, folders.iter().map(|(id, _)| *id))?;
    // The cursor bounds each pass even if a requested UID has just been expunged.
    let mut backfill: VecDeque<_> = folders.iter().cloned().map(|(id, name)| (id, name, i64::MAX)).collect();
    let mut next_poll = Instant::now() + ctx.acct.sync.poll_interval;

    let mut progress = OfflineProgress::default();
    let mut pending: Vec<Kick> = Vec::new();
    loop {
        ctx.network.check()?;
        // Push wakeups first: new mail beats backfill.
        let mut wanted: Vec<Kick> = Vec::new();
        for k in pending.drain(..).chain(std::iter::from_fn(|| kicks.try_recv().ok())) {
            if !wanted.contains(&k) {
                wanted.push(k);
            }
        }
        let full = Instant::now() >= next_poll || wanted.contains(&Kick::All);
        if full || wanted.contains(&Kick::Local) {
            for fid in push_local(ctx, &mut link, &mut store).await? {
                if let Some(name) = folders.iter().find(|(i, _)| *i == fid).map(|(_, n)| n.clone())
                    && !wanted.contains(&Kick::Folder(name.clone()))
                {
                    wanted.push(Kick::Folder(name));
                }
            }
        }
        if full {
            (folders, complete) = list_folders(&mut link, &mut store, &ctx.acct).await?;
            ctx.send(Event::Folders);
            for (id, name) in &folders {
                complete &= sync_folder_isolated(ctx, &mut link, &mut store, *id, name, true).await?;
                if !backfill.iter().any(|(i, _, _)| i == id) {
                    backfill.push_back((*id, name.clone(), i64::MAX));
                }
            }
            store.record_inventory(&ctx.acct, complete, folders.iter().map(|(id, _)| *id))?;
            next_poll = Instant::now() + ctx.acct.sync.poll_interval;
        } else {
            for name in wanted.into_iter().filter_map(|k| if let Kick::Folder(n) = k { Some(n) } else { None }) {
                if let Some((id, name)) = folders.iter().find(|(_, n)| *n == name) {
                    sync_folder_isolated(ctx, &mut link, &mut store, *id, name, false).await?;
                    if !backfill.iter().any(|(i, _, _)| i == id) {
                        backfill.push_front((*id, name.clone(), i64::MAX));
                    }
                }
            }
        }

        if let Some((id, name, before)) = backfill.pop_front() {
            let next = if link.c.objectid && before > 0 {
                match backfill_object_ids(&mut link, &mut store, id, &name, before).await {
                    Ok(next) => next,
                    Err(e) => {
                        if !ctx.network.online() || network::interrupted(&e) { return Err(e); }
                        ctx.error(format!("{name}: IMAP object IDs: {e:#}"));
                        link.reconnect().await?;
                        0
                    }
                }
            } else { 0 };
            let bodies = fetch_bodies(ctx, &mut link, &mut store, id, &name, &mut progress).await?;
            if bodies > 0 {
                backfill.push_front((id, name, next));
            } else if next > 0 {
                backfill.push_back((id, name, next));
            } else if backfill.is_empty() && !once {
                ctx.status("up to date");
            }
            continue;
        }

        *attempt = 0;
        if once {
            ctx.status("up to date");
            let _ = link.c.session.logout().await;
            return Ok(());
        }
        tokio::select! {
            _ = connection.changed() => anyhow::bail!(crate::sync::network::NetworkChanged),
            k = kicks.recv() => match k {
                Some(kick) => pending.push(kick),
                None => return Ok(()),
            },
            _ = sleep_until(next_poll) => {}
            _ = sleep(Duration::from_secs(600)) => { link.c.session.noop().await?; }
        }
    }
}

async fn list_folders(link: &mut Link, store: &mut Store, acct: &Account) -> Result<(Vec<(i64, String)>, bool)> {
    let names: Vec<_> = link.c.session.list(Some(""), Some("*")).await?.try_collect().await?;
    let roles: Vec<(String, Option<&str>)> = names
        .iter()
        .map(|n| {
            let name = n.name();
            let special = if name.eq_ignore_ascii_case("INBOX") {
                Some("inbox")
            } else {
                n.attributes().iter().find_map(|a| match a {
                    NameAttribute::Sent => Some("sent"),
                    NameAttribute::Drafts => Some("drafts"),
                    NameAttribute::Trash => Some("trash"),
                    NameAttribute::Junk => Some("junk"),
                    NameAttribute::Archive => Some("archive"),
                    NameAttribute::All => Some("all"),
                    NameAttribute::Flagged => Some("flagged"),
                    _ => None,
                })
            };
            (name.to_string(), acct.folders.role(name, special))
        })
        .collect();
    // Apply the same subscription filter to sync and display.
    let skip: std::collections::HashSet<&str> = if crate::actions::subscribed_only(store, &acct.name) {
        let l: Vec<_> = link.c.session.lsub(Some(""), Some("*")).await?.try_collect().await?;
        crate::actions::unsubscribed(&roles, &l.iter().map(|n| n.name().to_string()).collect())
    } else {
        Default::default()
    };
    let mut keep = Vec::new();
    let mut out = Vec::new();
    for (n, (_, special)) in names.iter().zip(&roles) {
        let name = n.name();
        if acct.sync.exclude.iter().any(|e| e == name) || skip.contains(name) {
            continue;
        }
        let attrs = n.attributes();
        let selectable = !attrs.iter().any(|a| matches!(a, NameAttribute::NoSelect));
        let special = *special;
        let id = store.upsert_folder(&acct.name, name, n.delimiter(), special, selectable)?;
        keep.push(id);
        if selectable {
            out.push((id, name.to_string()));
        }
    }
    store.retain_folders(&acct.name, &keep, &skip)?;  // Preserve local mail when its folder is unsubscribed.
    out.sort_by_key(|(_, n)| !n.eq_ignore_ascii_case("INBOX"));
    Ok((out, skip.is_empty()))
}

/// The keywords (tags) of a fetched message, space separated, sorted.
fn keywords_of(f: &Fetch) -> String {
    use async_imap::types::Flag;
    let mut v: Vec<String> = f.flags().filter_map(|fl| if let Flag::Custom(c) = fl { (!c.eq_ignore_ascii_case("$forwarded")).then(|| c.to_string()) } else { None }).collect();
    v.sort();
    v.dedup();
    v.join(" ")
}

fn flags_of(f: &Fetch) -> u8 {
    f.flags().fold(0, |acc, fl| {
        acc | match fl {
            Flag::Seen => store::SEEN,
            Flag::Custom(c) if c.eq_ignore_ascii_case("$forwarded") => store::FORWARDED,
            Flag::Answered => store::ANSWERED,
            Flag::Flagged => store::FLAGGED,
            Flag::Deleted => store::DELETED,
            Flag::Draft => store::DRAFT,
            _ => 0,
        }
    })
}

// IMAP dates on the wire use English month names. Keep timestamps in Unix
// seconds everywhere outside the protocol adapter.
fn append_date(ts: i64) -> Option<String> {
    if ts <= 0 { return None; }
    let t = jiff::Timestamp::from_second(ts).ok()?;
    Some(format!("\"{}\"", t.strftime("%d-%b-%Y %H:%M:%S +0000")))
}

#[test]
fn imap_dates_use_utc_seconds() {
    let ts = "2026-03-01T00:30:00+05:30".parse::<jiff::Timestamp>().unwrap().as_second();
    assert_eq!(imap_date(ts), "28-Feb-2026");
    assert_eq!(append_date(ts).as_deref(), Some("\"28-Feb-2026 19:00:00 +0000\""));
    assert_eq!(append_date(0), None);
    assert_eq!(append_date(i64::MAX), None);
}

fn imap_date(ts: i64) -> String {
    jiff::Timestamp::from_second(ts).unwrap_or_default().strftime("%d-%b-%Y").to_string()
}

fn sorted(set: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut v: Vec<u32> = set.into_iter().collect();
    v.sort_unstable();
    v
}

/// Continue syncing other folders after a folder error unless the connection is lost.
async fn sync_folder_isolated(ctx: &Ctx, link: &mut Link, store: &mut Store, fid: i64, name: &str, full: bool) -> Result<bool> {
    ctx.network.check()?;
    let started = std::time::Instant::now();
    match sync_folder(ctx, link, store, fid, name, full).await {
        Ok(()) => {
            log::debug!(account = ctx.acct.name.as_str(); "{name} synced in {:.1}s", started.elapsed().as_secs_f32());
            if store.folder_special(fid)?.as_deref() == Some("inbox") {
                crate::actions::apply_blocked(link, store, &ctx.acct.name).await;
                crate::rules::apply_new(link, store, &ctx.paths, &ctx.acct.name).await;
            }
            Ok(true)
        }
        Err(e) => {
            store.set_state(&ctx.acct.name, "archive.inventory", None)?;
            if !ctx.network.online() || network::interrupted(&e) { return Err(e); }
            ctx.error(format!("{name}: {}", brief(&e)));
            link.c.session.noop().await.context("connection lost")?;
            Ok(false)
        }
    }
}

/// Bring one folder's message list up to date. `full` also rechecks every
/// flag (without CONDSTORE) instead of only recent ones.
async fn sync_folder(
    ctx: &Ctx,
    link: &mut Link,
    store: &mut Store,
    fid: i64,
    name: &str,
    full: bool,
) -> Result<()> {
    let mb = link.select(name).await?;
    let mut st = store.folder_state(fid)?;
    // A fresh or interrupted folder listing needs a full baseline.
    let uidvalidity = mb.uid_validity.unwrap_or(0);
    let replaced = if let Some(id) = &mb.mailbox_id {
        store.imap_mailbox_id(fid)?.is_some_and(|old| old != *id)
    } else { false };
    let fresh = st.uidvalidity == 0 || st.uidvalidity != uidvalidity || replaced;
    let mut changed = false;
    if st.uidvalidity != uidvalidity || replaced {
        // Zero identifies an uninitialized index whose cached files can still be relinked.
        if st.uidvalidity != 0 {
            ctx.status(format!("{name}: mailbox identity changed, resyncing"));
            store.reset_folder(fid)?;
        }
        st = FolderState { uidvalidity, ..Default::default() };
        changed = true;
    }
    let max_uid = store.max_uid(fid)?;

    // A wider header window can introduce older UIDs. Reuse the full
    // expunge check, including when the high-water mark hasn't changed.
    let mut expunged = None;
    let new_uids: Vec<u32> = if full && max_uid > 0 && ctx.acct.sync.headers == Window::All {
        let mut server = link.c.session.uid_search("ALL").await?;
        let mut cached = store.uids(fid)?;
        cached.retain(|uid| !server.remove(uid));
        expunged = Some(cached);
        sorted(server)
    } else if mb.exists == 0 {
        vec![]
    } else if max_uid == 0 {
        let q = match ctx.acct.sync.headers.since() {
            None => "ALL".to_string(),
            Some(ts) => format!("SINCE {}", imap_date(ts)),
        };
        sorted(link.c.session.uid_search(q).await?)
    } else {
        sorted(link.c.session.uid_search(format!("UID {}:*", max_uid + 1)).await?)
            .into_iter()
            .filter(|u| *u > max_uid)
            .collect()
    };
    let total = new_uids.len();
    for (i, chunk) in new_uids.chunks(HEADER_CHUNK).enumerate() {
        let fetches = ctx.network.read(link.fetch_headers(name, chunk)).await?;
        let headers: Vec<Header> = fetches
            .iter()
            .filter_map(|f| {
                let received = f.internal_date().map(|date| date.timestamp());
                let mut h = store::parse_header(
                    f.uid?,
                    f.header().unwrap_or(b""),
                    received,
                    f.size.unwrap_or(0),
                    flags_of(f),
                );
                h.keywords = keywords_of(f);
                if let Some(bs) = f.bodystructure() {
                    h.attachments = attachments_in(bs);
                }
                Some(h)
            })
            .collect();
        store.insert_headers(fid, &headers)?;
        changed = true;
        if total > HEADER_CHUNK {
            ctx.status(format!("{name}: headers {}/{total}", (i * HEADER_CHUNK + chunk.len())));
            ctx.send(Event::Changed(fid));
        }
    }

    if fresh {
        // Wait for all headers before relinking cached files so an interrupted pass cannot
        // misclassify them as stale.
        let n = store.relink(fid)?;
        // New rows may already have local edits. Bind them to the selected
        // generation before pushing, without advancing the sync cursor.
        if uidvalidity != 0 { store.set_folder_state(fid, st)?; }
        if n > 0 {
            ctx.status(format!("{name}: relinked {n} Maildir files using current server flags"));
        }
    }

    // Merge local and remote flag edits against their last shared state.
    let mut server_flags = Vec::new();
    let mut server_keywords = Vec::new();
    if max_uid > 0 {
        let query = if link.c.condstore && st.highestmodseq > 0 {
            (mb.highest_modseq != Some(st.highestmodseq))
                .then(|| ("1:*".to_string(), format!("(UID FLAGS) (CHANGEDSINCE {})", st.highestmodseq)))
        } else if full {
            Some(("1:*".to_string(), "(UID FLAGS)".to_string()))
        } else {
            Some((format!("{}:*", max_uid.saturating_sub(RECENT_FLAG_WINDOW).max(1)), "(UID FLAGS)".to_string()))
        };
        if let Some((set, q)) = query {
            let fetches = link.uid_fetch(&set, &q).await?;
            server_flags = fetches.iter().filter_map(|f| Some((f.uid?, flags_of(f)))).collect();
            server_keywords = fetches.iter().filter_map(|f| Some((f.uid?, keywords_of(f)))).collect();
        }
    }
    let kw_pushes = store.merge_keywords(fid, &server_keywords, IdentityKind::Imap, |k| ctx.acct.validate_keyword(k).is_ok())?;
    changed |= !kw_pushes.is_empty();
    let pushes = store.merge_flags(fid, &server_flags, IdentityKind::Imap)?;
    if !server_flags.is_empty() {
        store.flush()?;
    }
    changed |= !server_flags.is_empty() || !pushes.is_empty();
    push(link, store, pushes, kw_pushes).await?;

    // Check for expunges when the server count disagrees with the index.
    let expected = st.server_exists as usize + total;
    if max_uid > 0 && (mb.exists as usize != expected || full) {
        let gone = if let Some(gone) = expunged {
            gone
        } else {
            let server = link.c.session.uid_search("ALL").await?;
            store.uids(fid)?.into_iter().filter(|u| !server.contains(u)).collect()
        };
        if !gone.is_empty() {
            store.delete_uids(fid, &gone)?;
            changed = true;
        }
    }

    st.server_exists = mb.exists;
    st.highestmodseq = mb.highest_modseq.unwrap_or(0);
    store.transaction(|s| {
        s.set_folder_state(fid, st)?;
        if let Some(id) = &mb.mailbox_id { s.set_imap_mailbox_id(fid, id)?; }
        Ok(())
    })?;
    if changed {
        ctx.send(Event::Changed(fid));
    }
    Ok(())
}

/// Fill one page of missing identifiers, newest first. Advance past UIDs that
/// disappeared during the request; the next folder reconciliation handles them.
async fn backfill_object_ids(link: &mut Link, store: &mut Store, fid: i64, name: &str, before: i64) -> Result<i64> {
    let uids = store.missing_imap_ids(fid, before, HEADER_CHUNK)?;
    let Some(&first) = uids.first() else { return Ok(0) };
    link.ensure_selected(name).await?;
    let Some((epoch, mailbox)) = &link.object_mailbox else { return Ok(0) };
    let ids = imap::object_ids::fetch(&mut link.c.session, &uids).await?;
    store.save_imap_ids(fid, *epoch, mailbox, &ids)?;
    Ok(if uids.len() == HEADER_CHUNK { i64::from(first) } else { 0 })
}

/// Batch equal edits without looking up a reused UID after the merge.
pub(crate) async fn push<R: Remote>(remote: &mut R, store: &mut Store,
    flags: Vec<(CapturedTarget, u8, u8)>, tags: Vec<store::KeywordEdit>) -> Result<()> {
    let mut groups: HashMap<EditDelta, Vec<CapturedTarget>> = HashMap::new();
    for (t, add, rem) in flags {
        groups.entry(EditDelta::Flags(add, rem)).or_default().push(t);
    }
    for (t, add, rem) in tags {
        groups.entry(EditDelta::Keywords(add, rem)).or_default().push(t);
    }
    for (delta, mut targets) in groups {
        targets.sort_unstable_by_key(|t| t.uid);
        remote.edit(store, &targets, &delta).await?;
    }
    Ok(())
}

/// Tell the server what other clients did in the Maildir: deletions, moves,
/// new files. Returns folders that need a flag push / resync.
pub(crate) async fn push_local<R: Remote>(ctx: &Ctx, remote: &mut R, store: &mut Store) -> Result<Vec<i64>> {
    let locks = ctx.paths.data_dir.join("maildir-sync");
    crate::platform::permissions::private_dir().recursive(true).create(&locks)?;
    let Some(_lock) = crate::store::lock_account(&locks, &ctx.acct.name)? else { return Ok(Vec::new()); };
    if let Err(e) = store.prune_changes(50_000) {
        log::warn!("Could not prune the message change log: {e:#}");
    }
    let changes = store.scan(&ctx.acct.name)?;
    for w in &changes.warnings {
        ctx.error(w);
    }
    let mut touched = changes.flagged.clone();
    let trash = store
        .folders()?
        .into_iter()
        .find(|f| f.account == ctx.acct.name && f.special.as_deref() == Some("trash"))
        .map(|f| f.name);
    let mut valid = HashMap::new();
    for (fid, name, _, _) in &changes.deleted {
        valid.insert(*fid, name);
    }
    for (fid, name, _, _) in &changes.moved {
        valid.insert(*fid, name);
    }
    let mut reset = std::collections::HashSet::new();
    for (fid, name) in valid {
        if !remote.matches_uidvalidity(name, store.folder_state(fid)?.uidvalidity).await? {
            reset.insert(fid);
            touched.push(fid);
        }
    }
    let mut held = 0;
    let mut applied = 0;
    for (fid, name, uid, id) in &changes.deleted {
        ctx.network.check()?;
        if reset.contains(fid) { continue; }
        let Some(t) = store.capture(*id, R::KIND)? else { continue };
        if (t.folder, t.uid) != (*fid, *uid) { continue; }
        let result = match ctx.acct.sync.local_delete {
            LocalDelete::Ignore => {
                store.detach(*fid, *uid)?;
                continue;
            }
            LocalDelete::Trash if trash.is_none() => {
                held += 1;
                continue;
            }
            LocalDelete::Trash if trash.as_deref() != Some(name) => remote.move_msg(&t, trash.as_deref().unwrap(), false).await,
            _ => remote.delete_msg(&t).await,
        };
        if moves::held(ctx, result)? { continue; }
        store.transaction(|s| if s.still_current(&t)? { s.forget(*fid, *uid) } else { Ok(()) })?;
        touched.push(*fid);
        applied += 1;
    }
    for (fid, _, uid, to) in &changes.moved {
        if reset.contains(fid) { continue; }
        ctx.network.check()?;
        let Some(source) = store.move_source(*fid, *uid, to)? else { continue };
        let Some(t) = store.capture(source, R::KIND)? else { continue };
        if (t.folder, t.uid) != (*fid, *uid) || moves::held(ctx, remote.move_msg(&t, to, false).await)? { continue; }
        store.finish_move(source)?;
        applied += 1;
        touched.extend(store.folder_named(&ctx.acct.name, to)?);
        touched.push(*fid);
    }
    for up in store.uploads(&ctx.acct.name)? {
        let raw = match tokio::fs::read(&up.path).await {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => { ctx.error(format!("Cannot read {}: {e}", up.path.display())); continue; }
        };
        if crate::partial::has_placeholder(&raw) {
            store.hold_upload(up.id)?;
            ctx.error(format!("{} contains undownloaded attachments. Upload held.", up.path.display()));
            continue;
        }
        if ctx.acct.receives_graph() && up.flags & crate::store::DRAFT == 0
            && store.special_folder(&ctx.acct.name, "drafts")?.is_none_or(|(_, n)| n != up.folder)
        {
            store.hold_upload(up.id)?;
            ctx.error(format!("{} kept locally. Microsoft Graph can upload MIME as a draft only.", up.path.display()));
            continue;
        }
        ctx.network.check()?;
        if let Err(e) = remote.append(&up.folder, &raw, up.flags, up.date).await {
            // A disconnected account should retry with backoff. Only a rejection
            // of this APPEND or Email/import counts against the file.
            use async_imap::error::Error as ImapError;
            let rejected = matches!(e.downcast_ref::<ImapError>(), Some(ImapError::No(_) | ImapError::Bad(_) | ImapError::Validate(_) | ImapError::Append))
                || matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Set(_)))
                || matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Problem(p)) if p.status() == Some(413));
            if !rejected { return Err(e); }
            if store.upload_failed(up.id)? == 3 {
                ctx.error(format!("Upload held after three failures for {}: {e}", up.path.display()));
            } else {
                log::warn!("Upload failed for {}: {e}", up.path.display());
            }
            continue;
        }
        store.mark_uploaded(up.id)?;
        ctx.status(format!("uploaded new local message to {}", up.folder));
    }
    if held > 0 {
        ctx.error(format!("{held} local deletion(s) pending: configure the Trash folder in [account.folders]"));
    }
    if applied > 0 {
        ctx.status(format!("applied {applied} local changes from the Maildir"));
    }
    touched.sort_unstable();
    touched.dedup();
    Ok(touched)
}

type Downloaded = Vec<(u32, Vec<u8>, bool)>;

/// Validate both successful and missing replies under the same write lock.
fn store_batch(paths: &Paths, mut requested: HashMap<u32, CapturedTarget>, bodies: Downloaded, upgrading: bool) -> Result<usize> {
    let store = Store::open(paths)?;
    let n = requested.len();
    store.transaction(|s| {
        for (uid, raw, partial) in bodies {
            if let Some(t) = requested.remove(&uid)
                && s.pending_body_attempts(t.id, t.folder, uid)?.is_some() {
                s.store_body_for(&t, &raw, partial)?;
            }
        }
        for (uid, t) in requested {
            if !s.still_current(&t)? || s.pending_body_attempts(t.id, t.folder, uid)?.is_none() { continue; }
            if upgrading { s.defer_body(t.folder, uid)?; }
            else { s.mark_body_unavailable(t.folder, &[uid])?; }
        }
        Ok(())
    })?;
    store.flush()?;
    Ok(n)
}

/// Decode a MIME parameter value: RFC 2231 (`name*` = charset''%xx) and
/// RFC 2047 encoded words.
fn decode_param(key: &str, value: &str) -> String {
    if key.ends_with('*') {
        let v = value.splitn(3, '\'').nth(2).unwrap_or(value);
        let mut bytes = Vec::with_capacity(v.len());
        let b = v.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len()
                && let Ok(x) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                    bytes.push(x);
                    i += 3;
                    continue;
                }
            bytes.push(b[i]);
            i += 1;
        }
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    if value.contains("=?") {
        let fake = format!("Subject: {value}\r\n\r\n");
        if let Some(s) = mail_parser::MessageParser::default().parse_headers(fake.as_bytes()).and_then(|m| m.subject().map(str::to_string)) {
            return s;
        }
    }
    value.to_string()
}

/// Attachments named in a BODYSTRUCTURE: leaves marked as attachments or
/// carrying a file name (text shown inline doesn't count).
fn attachments_in(b: &async_imap::imap_proto::BodyStructure<'_>) -> Vec<store::AttInfo> {
    use async_imap::imap_proto::BodyStructure as B;
    let mut out = vec![];
    let mut stack = vec![b];
    while let Some(b) = stack.pop() {
        match b {
            B::Multipart { bodies, .. } => stack.extend(bodies.iter().rev()),
            B::Basic { common, other, .. } | B::Text { common, other, .. } | B::Message { common, other, .. } => {
                let params = |p: &Option<Vec<(std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>)>>, want: &str| {
                    p.iter().flatten().find_map(|(k, v)| {
                        let k = k.to_ascii_lowercase();
                        (k == want || k == format!("{want}*")).then(|| decode_param(&k, v))
                    })
                };
                let name = common
                    .disposition
                    .as_ref()
                    .and_then(|d| params(&d.params, "filename"))
                    .or_else(|| params(&common.ty.params, "name"));
                let attachment = common.disposition.as_ref().is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
                let ty = format!("{}/{}", common.ty.ty, common.ty.subtype).to_ascii_lowercase();
                let inline_text = matches!(ty.as_str(), "text/plain" | "text/html") && !attachment;
                if (attachment || name.is_some()) && !inline_text {
                    out.push(store::AttInfo {
                        name: crate::attachments::safe_name(name.as_deref().unwrap_or("")),
                        content_type: ty,
                        size: other.octets as u64,
                    });
                }
            }
        }
    }
    out
}

fn to_node(b: &async_imap::imap_proto::BodyStructure<'_>) -> crate::partial::Node {
    use async_imap::imap_proto::BodyStructure as B;
    use crate::partial::Node;
    match b {
        B::Multipart { common, bodies, .. } => Node::Multipart {
            boundary: common
                .ty
                .params
                .iter()
                .flatten()
                .find(|(k, _)| k.eq_ignore_ascii_case("boundary"))
                .map(|(_, v)| v.to_string())
                .unwrap_or_default(),
            children: bodies.iter().map(to_node).collect(),
        },
        B::Basic { common, other, .. } | B::Text { common, other, .. } | B::Message { common, other, .. } => Node::Leaf {
            content_type: format!("{}/{}", common.ty.ty, common.ty.subtype).to_ascii_lowercase(),
            attachment: common.disposition.as_ref().is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment")),
            size: other.octets as u64,
        },
    }
}

/// Download messages, leaving attachments over `limit` bytes on the server
/// (replaced by markers; see `partial`). Messages with nothing to leave out
/// are fetched whole.
async fn fetch_without_attachments(link: &mut Link, batch: &[u32], limit: u64) -> Result<Downloaded> {
    use async_imap::imap_proto::{MessageSection, SectionPath};
    let (structures, unreadable) = link.fetch_structures(batch).await?;
    // Recover unreadable BODYSTRUCTURE responses by fetching the complete message.
    let mut whole = unreadable;
    let mut partial = vec![];
    for (uid, node) in structures {
        match crate::partial::plan(&node, limit) {
            Some(omit) => partial.push((uid, node, omit)),
            None => whole.push(uid),
        }
    }
    let mut out: Downloaded = vec![];
    if !whole.is_empty() {
        whole.sort_unstable();
        let fetches = link.uid_fetch(&uid_set(&whole), "(UID BODY.PEEK[])").await?;
        out.extend(fetches.iter().filter_map(|f| Some((f.uid?, f.body()?.to_vec(), false))));
    }
    for (uid, node, omit) in partial {
        let sections = crate::partial::sections(&node, &omit);
        let items: Vec<String> = std::iter::once("UID".to_string())
            .chain(std::iter::once("BODY.PEEK[HEADER]".to_string()))
            .chain(sections.iter().map(|(p, mime)| {
                format!("BODY.PEEK[{}{}]", crate::partial::section(p), if *mime { ".MIME" } else { "" })
            }))
            .collect();
        let fetches = link.uid_fetch(&uid.to_string(), &format!("({})", items.join(" "))).await?;
        let Some(f) = fetches.iter().find(|f| f.uid == Some(uid)) else { continue };
        let Some(header) = f.header() else { continue };
        let message_id = mail_parser::MessageParser::default()
            .parse_headers(header)
            .and_then(|m| m.message_id().map(str::to_string))
            .unwrap_or_else(|| format!("uid {uid}"));
        let mime = |p: &[u32]| f.section(&SectionPath::Part(p.to_vec(), Some(MessageSection::Mime))).map(<[u8]>::to_vec);
        let body = |p: &[u32]| f.section(&SectionPath::Part(p.to_vec(), None)).map(<[u8]>::to_vec);
        match crate::partial::assemble(header, &node, &omit, &message_id, &mime, &body) {
            Some(raw) => out.push((uid, raw, true)),
            None => {
                // Fetch the complete message when the sections disagree with BODYSTRUCTURE.
                let full = link.uid_fetch(&uid.to_string(), "(UID BODY.PEEK[])").await?;
                out.extend(full.iter().filter_map(|f| Some((f.uid?, f.body()?.to_vec(), false))));
            }
        }
    }
    Ok(out)
}

type Writer = tokio::task::JoinHandle<Result<usize>>;

/// Overlap downloading the next batch with storing the previous one. Limit work per call so push
/// notifications can interrupt backfill.
async fn fetch_bodies(ctx: &Ctx, link: &mut Link, store: &mut Store, fid: i64, name: &str, progress: &mut OfflineProgress) -> Result<usize> {
    let policy = &ctx.acct.sync;
    let limit = BODY_BATCH_MAX * BODY_BATCHES_PER_CALL;
    let mut missing = store.downloads_due(fid, policy.bodies.since(), policy.max_body_size, limit, false)?.into_iter().map(|(uid, _, size)| (uid, size)).collect::<Vec<_>>();
    let upgrading = missing.is_empty() && policy.attachments == crate::config::Attachments::All;
    if upgrading {
        missing.extend(store.downloads_due(fid, policy.bodies.since(), policy.max_body_size, limit, true)?
            .into_iter().map(|(uid, _, size)| (uid, size)));
    }
    if missing.is_empty() {
        return Ok(0);
    }
    progress.begin(ctx, store, fid, name, missing.len(), limit)?;
    let mut batches: Vec<(Vec<u32>, u64)> = vec![];
    for (uid, size) in missing {
        let start_new = match batches.last() {
            None => true,
            Some((b, bytes)) => b.len() >= BODY_BATCH_MAX || bytes + size as u64 > BODY_BATCH_BYTES,
        };
        if start_new {
            batches.push((vec![], 0));
        }
        let (b, bytes) = batches.last_mut().unwrap();
        b.push(uid);
        *bytes += size as u64;
    }
    let mut writer: Option<Writer> = None;
    let mut handled = 0;
    for (mut batch, _) in batches {
        batch.sort_unstable();
        let requested = store.capture_uids(fid, &batch, IdentityKind::Imap)?;
        let Some(first) = requested.values().next() else { continue };
        link.check_epoch(name, first.epoch()?).await?;
        let bodies = match policy.attachments {
            crate::config::Attachments::All => {
                let fetches = ctx.network.read(link.uid_fetch(&uid_set(&batch), "(UID BODY.PEEK[])")).await?;
                fetches.iter().filter_map(|f| Some((f.uid?, f.body()?.to_vec(), false))).collect()
            }
            crate::config::Attachments::UpTo(limit) => ctx.network.read(fetch_without_attachments(link, &batch, limit)).await?,
        };
        if let Some(h) = writer.take() {
            progress.advance(ctx, name, h.await??);
            ctx.send(Event::Changed(fid));
        }
        ctx.downloaded(bodies.len(), bodies.iter().map(|(_, raw, _)| raw.len()).sum());
        handled += batch.len();
        let paths = ctx.paths.clone();
        writer = Some(tokio::task::spawn_blocking(move || store_batch(&paths, requested, bodies, upgrading)));
    }
    if let Some(h) = writer {
        progress.advance(ctx, name, h.await??);
    }
    ctx.send(Event::Changed(fid));
    Ok(handled)
}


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

pub(crate) async fn interactive<R: IndexedRemote>(ctx: Ctx, mut rx: UnboundedReceiver<Cmd>, kick: UnboundedSender<Kick>, mut remote: Option<R>) {
    let mut store = match Store::open(&ctx.paths) {
        Ok(s) => s,
        Err(e) => return ctx.error(e),
    };
    let mut connection = ctx.network.subscribe();
    while let Some(cmd) = rx.recv().await {
        if let Cmd::BatchEnd(done) = cmd { let _ = done.send(()); continue; }
        if connection.has_changed().unwrap_or(false) {
            remote = None;
            connection.borrow_and_update();
        }
        if ctx.offline_command(&store, &cmd) { continue; }
        let r = match cmd {
            Cmd::Transmit(built) => crate::send::transmit(&ctx.acct, &ctx.paths, &built)
                .await
                .map(|_| ctx.status(format!("redirected to {}", built.recipients.join(", "))))
                .map_err(|e| e.context("not sent")),
            Cmd::Compose { draft, action, reply } => {
                finish_compose(&ctx, &mut store, *draft, action, reply, &kick).await;
                Ok(())
            }
            Cmd::ServerSearch(words) => {
                ctx.status("searching the server…");
                match crate::search::server(&ctx.acct, &ctx.paths, &words).await {
                    Ok(ids) => {
                        ctx.status(format!("server: {} matches", ids.len()));
                        ctx.send(Event::Found(ids));
                        Ok(())
                    }
                    Err(e) => Err(e.context("server search")),
                }
            }
            Cmd::Act { id, source, target } => {
                let fid = store.folder_of(id).ok().flatten();
                let r = async {
                    if remote.is_none() {
                        remote = Some(R::connect(&ctx.acct, &ctx.paths).await?);
                    }
                    anyhow::ensure!(store.folder_of(id)? == Some(source), "Message changed folders before move");
                    crate::actions::apply(remote.as_mut().unwrap(), &mut store, &ctx.acct.name, id, &target, true).await
                }
                .await;
                if let Some(f) = fid {
                    ctx.send(Event::Changed(f));
                }
                r.map(|msg| {
                    let _ = kick.send(Kick::All);
                    ctx.status(msg)
                })
            }
            Cmd::Folder(op) => {
                let r = async {
                    if remote.is_none() {
                        remote = Some(R::connect(&ctx.acct, &ctx.paths).await?);
                    }
                    crate::actions::folder_op(remote.as_mut().unwrap(), &mut store, &ctx.acct.name, &op).await
                }
                .await;
                ctx.send(Event::Folders);
                let _ = kick.send(Kick::All);
                r.map(|msg| ctx.status(msg))
            }
            cmd => {
                let operation = match &cmd {
                    Cmd::FetchBody(_) => "download message",
                    Cmd::Complete(_) => "download complete message",
                    Cmd::SetFlag { .. } => "update message flag",
                    Cmd::SetKeyword { .. } => "update message keyword",
                    _ => unreachable!(),
                };
                let result = async {
                    let Some(t) = prepare::<R>(&ctx, &store, &cmd)? else { return Ok(()) };
                    let first = handle(&ctx, &mut store, &mut remote, &cmd, &t).await;
                    if let Err(e) = &first && R::KIND == IdentityKind::Imap {
                        if !network::interrupted(e) && !e.is::<FolderChanged>() {
                            remote = None;
                            return handle(&ctx, &mut store, &mut remote, &cmd, &t).await;
                        }
                    }
                    if let Err(e) = &first && R::KIND == IdentityKind::Remote && retry::unauthorized(e)
                        && let Some(session) = remote.take()
                    {
                        ctx.network.check()?;
                        if matches!(ctx.acct.auth, crate::config::Auth::Oauth2 { .. }) {
                            crate::oauth::access_token_except(&ctx.acct, &ctx.paths, session.bearer()).await?;
                        }
                        return handle(&ctx, &mut store, &mut remote, &cmd, &t).await.map_err(crate::jmap::sign_in_error);
                    }
                    first
                }.await.with_context(|| format!("{}: {operation}", match R::KIND { IdentityKind::Graph => "Graph", IdentityKind::Remote => "JMAP", IdentityKind::Imap => "IMAP" }));
                match result {
                    Err(error) if network::interrupted(&error) => {
                        remote = None;
                        ctx.sync_failure(&error, false, 0);
                        Ok(())
                    }
                    result => result,
                }
            }
        };
        if let Err(e) = r {
            if let Some(FolderChanged(name)) = e.downcast_ref() { let _ = kick.send(Kick::Folder(name.clone())); }
            remote = None;
            ctx.error(format!("{e:#}"));
        }
    }
}

pub(crate) async fn finish_compose(
    ctx: &Ctx,
    store: &mut Store,
    draft: crate::compose::Draft,
    action: crate::send::ComposeAction,
    reply: mpsc::Sender<Result<String, String>>,
    kick: &UnboundedSender<Kick>,
) {
    let result = crate::send::finish(&ctx.acct, &ctx.paths, store, draft, action).await.map_err(|e| format!("{e:#}"));
    match &result {
        Ok(message) => ctx.status(message),
        Err(error) => ctx.error(error),
    }
    let _ = reply.send(result);
    let _ = kick.send(Kick::All);
    ctx.send(Event::Folders);
}

pub(crate) fn prepare<R: Remote>(ctx: &Ctx, store: &Store, cmd: &Cmd) -> Result<Option<CapturedTarget>> {
    let id = match cmd {
        Cmd::FetchBody(id) | Cmd::Complete(id) | Cmd::SetFlag { id, .. } | Cmd::SetKeyword { id, .. } => *id,
        _ => return Ok(None),
    };
    if matches!(cmd, Cmd::FetchBody(_)) && store.load_body(id)?.is_some() {
        ctx.send(Event::Body(id));
        return Ok(None);
    }
    let Some(t) = store.capture(id, R::KIND)? else { return Ok(None) };
    match cmd {
        Cmd::SetFlag { flag, on, .. } => store.set_flag(id, *flag, *on)?,
        Cmd::SetKeyword { keyword, on, .. } => {
            if *on { ctx.acct.validate_keyword(keyword)?; }
            store.set_keyword(id, keyword, *on)?;
        }
        _ => return Ok(Some(t)),
    }
    ctx.send(Event::Changed(t.folder));
    Ok(Some(t))
}

pub(crate) async fn handle<R: IndexedRemote>(ctx: &Ctx, store: &mut Store, link: &mut Option<R>, cmd: &Cmd, t: &CapturedTarget) -> Result<()> {
    if !ctx.network.online() || t.uid == 0 { return Ok(()); }
    if link.is_none() { *link = Some(R::connect(&ctx.acct, &ctx.paths).await?); }
    let remote = link.as_mut().unwrap();
    let delta = match cmd {
        Cmd::FetchBody(_) | Cmd::Complete(_) => {
            let raw = ctx.network.read(remote.fetch_message(t)).await?;
            if store.store_body_for(t, &raw, false)? {
                store.flush()?;
                ctx.send(Event::Body(t.id));
            } else { log::debug!("Discarded a stale message download"); }
            return Ok(());
        }
        Cmd::SetFlag { flag, on, .. } => {
            if R::KIND == IdentityKind::Graph && flag & (store::ANSWERED | store::FORWARDED) != 0 {
                let Some(row) = store.row(t.id)? else { return Ok(()) };
                crate::graph_inbox::verb_delta(row.flags)
            } else if *on { EditDelta::Flags(*flag, 0) } else { EditDelta::Flags(0, *flag) }
        }
        Cmd::SetKeyword { keyword, on, .. } => {
            if *on { EditDelta::Keywords(vec![keyword.clone()], vec![]) }
            else { EditDelta::Keywords(vec![], vec![keyword.clone()]) }
        }
        _ => return Ok(()),
    };
    remote.edit(store, std::slice::from_ref(t), &delta).await
}

// FSEvents can coalesce successive timestamp-only changes to one file.
// Poll just the outbox signal on macOS so a scheduled send wakes promptly.
#[cfg(target_os = "macos")]
type SignalWatcher = notify::PollWatcher;
#[cfg(not(target_os = "macos"))]
type SignalWatcher = notify::RecommendedWatcher;

fn watch_outbox(paths: &Paths, tx: tokio::sync::watch::Sender<()>) -> Result<SignalWatcher> {
    watch_signal(paths, Store::OUTBOX_SIGNAL, tx)
}

/// Windows GIO misses timestamp-only changes to an existing signal file.
/// Use the same native file notifications as the outbox scheduler.
#[cfg(windows)]
pub type CalendarWatch = notify::RecommendedWatcher;

#[cfg(windows)]
pub fn watch_calendar(paths: &Paths) -> Result<(CalendarWatch, tokio::sync::watch::Receiver<()>)> {
    let (tx, changes) = tokio::sync::watch::channel(());
    Ok((watch_signal(paths, Store::CALENDAR_SIGNAL, tx)?, changes))
}

fn watch_signal(paths: &Paths, name: &'static str, tx: tokio::sync::watch::Sender<()>) -> Result<SignalWatcher> {
    use notify::Watcher;
    let path = paths.data_dir.join(name);
    crate::platform::permissions::signal_file(&path)?;
    let mut sender = Some(tx);
    let mut watcher = SignalWatcher::new(move |event: notify::Result<notify::Event>| {
        // Losing the signal file invalidates a file watch. Closing the channel
        // wakes listeners and enables their read-only fallback.
        match event {
            Err(e) => {
                log::warn!("{name} notification: {e}");
                sender.take();
            }
            Ok(ev) if matches!(ev.kind, notify::EventKind::Remove(_) |
                notify::EventKind::Modify(notify::event::ModifyKind::Name(_))) => {
                sender.take();
            }
            Ok(_) => if let Some(tx) = &sender { tx.send_replace(()); },
        }
    }, notify::Config::default().with_poll_interval(Duration::from_secs(1)))?;
    watcher.watch(&path, notify::RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

#[cfg(test)]
#[tokio::test]
async fn scheduled_draft_wakes_a_waiting_outbox() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { data_dir: dir.path().to_owned(), config_file: dir.path().join("config.toml") };
    let store = Store::open(&paths)?;
    let (tx, mut changes) = tokio::sync::watch::channel(());
    let _watcher = watch_outbox(&paths, tx)?;
    for _ in 0..2 {
        store.signal(Store::OUTBOX_SIGNAL);
        tokio::time::timeout(Duration::from_secs(3), changes.changed()).await??;
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn outbox_coalesces_notifications_and_falls_back_when_the_signal_disappears() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { data_dir: dir.path().to_owned(), config_file: dir.path().join("config.toml") };
    let store = Store::open(&paths)?;
    let (tx, mut changes) = tokio::sync::watch::channel(());
    let _watcher = watch_outbox(&paths, tx)?;
    for _ in 0..3 { store.signal(Store::OUTBOX_SIGNAL); }
    tokio::time::timeout(Duration::from_secs(4), changes.changed()).await??;
    std::fs::remove_file(paths.data_dir.join(Store::OUTBOX_SIGNAL))?;
    tokio::time::timeout(Duration::from_secs(4), async {
        while changes.changed().await.is_ok() {}
    }).await?;
    assert!(changes.has_changed().is_err());
    Ok(())
}

async fn scheduler(ctx: Ctx, settings: tokio::sync::watch::Receiver<Arc<Config>>, mut stop: tokio::sync::watch::Receiver<()>, mut changes: tokio::sync::watch::Receiver<()>) {
    let mut processed = false;
    loop {
        let mut connection = tokio::select! {
            biased;
            _ = stop.changed() => return,
            connection = ctx.network.connected() => connection,
        };
        // Subscribe before reading, so a schedule committed during the lookup
        // cannot be missed. A lost watcher falls back to a read-only check.
        changes.borrow_and_update();
        let watching = changes.has_changed().is_ok();
        let fallback = if watching { 3600 } else { 30 };
        let due = tokio::task::block_in_place(|| {
            Store::open_reader(&ctx.paths).and_then(|s| crate::store::outbox::next_due(&s, &ctx.acct.name))
        });
        let delay = match due {
            Ok(None) => fallback,
            Ok(Some(at)) => at.saturating_sub(jiff::Timestamp::now().as_second()).clamp(0, fallback),
            Err(e) => { ctx.error(format!("Outbox: {e:#}")); 30 }
        };
        // An immediate deadline after processing means a busy lock or a
        // failed filing operation. Never spin or cancel a send in flight.
        if delay > 0 || processed {
            let secs = if delay == 0 { 30 } else { delay };
            tokio::select! {
                _ = stop.changed() => return,
                _ = changes.changed(), if watching => {},
                _ = connection.changed() => {},
                _ = sleep(Duration::from_secs(secs as u64)) => {},
            }
            processed = false;
            continue;
        }
        if stop.has_changed().unwrap_or(true) || !ctx.network.online() { continue; }
        processed = true;
        let cfg = settings.borrow().clone();
        match crate::store::outbox::process(&cfg, &ctx.acct, &ctx.paths, &ctx.network).await {
            Ok(notes) if !notes.is_empty() => {
                for note in notes {
                    match note {
                        Ok(message) => ctx.status(message),
                        Err(error) => ctx.error(error),
                    }
                }
                if let Ok(Some((folder, _))) = Store::open(&ctx.paths).and_then(|s| s.special_folder(&ctx.acct.name, "drafts")) {
                    ctx.send(Event::Changed(folder));
                }
            }
            Ok(_) => {}
            Err(e) => ctx.error(format!("Outbox: {e:#}")),
        }
    }
}


/// Returns Ok(false) if the server can't IDLE at all.
async fn run_idle(ctx: &Ctx, folder: &str, kick: &UnboundedSender<Kick>, attempt: &mut u32) -> Result<bool> {
    let c = imap::connect(&ctx.acct, &ctx.paths).await?;
    if !c.idle {
        return Ok(false);
    }
    let mut session = c.session;
    session.select(folder).await?;
    *attempt = 0;
    loop {
        let mut h = session.idle();
        h.init().await?;
        let res = {
            let (fut, stop) = h.wait_with_timeout(Duration::from_secs(25 * 60));
            let r = imap::activity::QUIET_IDLE.scope((), fut).await;
            drop(stop);
            r?
        };
        session = h.done().await?;
        if let IdleResponse::NewData(_) = res
            && kick.send(Kick::Folder(folder.to_string())).is_err() {
                return Ok(true);
            }
    }
}

#[cfg(test)]
mod utf7_tests {
    #[test]
    fn nested_names_preserve_the_listed_parent() {
        assert_eq!(super::imap_folder_path("Entw&APw-rfe/Neu & Alt", "Neu & Alt").unwrap(), "Entw&APw-rfe/Neu &- Alt");
    }

    #[test]
    fn modified_utf7() {
        assert_eq!(super::imap_utf7("Sent & Old"), "Sent &- Old");
        assert_eq!(super::imap_utf7("Entwürfe"), "Entw&APw-rfe");
        assert_eq!(super::imap_utf7("台北"), "&U,BTFw-");
    }
}

#[cfg(test)]
pub(crate) mod maildir_tests;

#[test]
fn account_backoff_is_bounded() {
    assert_eq!([0, 1, 5, 6, u32::MAX].map(|n| backoff(n).as_secs()), [15, 30, 480, 480, 480]);
}
