//! Optional encrypted sync of Thurn-only data. Each area has an independent
//! log of immutable batches. A durable local outbox survives failed or ambiguous PUTs.
mod annotations;
mod mapping;
mod profiles;
pub use mapping::{JoinReview, MatchRow};
pub use profiles::AccountReview;
mod checkpoint;
mod checks;
mod local;
mod options;
mod records;
mod recovery;
pub(crate) use recovery::{BackupData, forget_backup};
pub use recovery::{
    Review, backup, backup_status, backup_with_progress, delete_snapshot, preview, restore,
    snapshots, summary, usage,
};
mod relationships;
mod settings;
use crate::{
    App, Paths,
    config::Config,
    coordination, jobs,
    pim::Services,
    runtime, secrets,
    send::block_on,
    sharing::{Accounts, Settings, Storage},
    store::Store,
};
use anyhow::{Context, Result, ensure};
pub use options::{LinkSharing, Options};
use records::{Records, Snapshot};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use uuid::Uuid;

pub use crate::sharing::{DEFAULT_PROFILE, validate_profile};

const ENROLLMENT: &str = "private.sync.v1.named";

fn default_profile() -> String {
    DEFAULT_PROFILE.into()
}

pub fn profile_target(s: &Settings, paths: &Paths, profile: &str) -> Result<String> {
    validate_profile(profile)?;
    Ok(crate::store::sha_hex(
        format!("{}\n{profile}", s.key(paths)).as_bytes(),
    ))
}

fn storage_account<'a>(accounts: &'a Accounts, storage: &str) -> Result<&'a Settings> {
    let mut matches = accounts
        .storage
        .iter()
        .filter(|s| s.id == storage || s.name == storage);
    let s = matches.next().context("Unknown file storage account")?;
    ensure!(
        matches.next().is_none(),
        "Ambiguous storage name. Use the storage account ID."
    );
    Ok(s)
}

// The destination for manual backups is a local preference, even when
// this device is not enrolled in sync. Never infer it from a remote listing.
fn profile_key(id: &str) -> String {
    format!("{ENROLLMENT}.profile.{id}")
}

pub fn profile_name(db: &Store, id: &str) -> Result<String> {
    if let Some(entry) = enrolled(db)?.filter(|e| e.storage == id) {
        return Ok(entry.profile);
    }
    let name = db
        .state("", &profile_key(id))?
        .unwrap_or_else(default_profile);
    validate_profile(&name)?;
    Ok(name)
}

pub fn storage_profile(paths: &Paths, storage: &str) -> Result<String> {
    let accounts = Accounts::load(paths)?;
    let s = storage_account(&accounts, storage)?;
    profile_name(&Store::open_index(paths, false)?, &s.id)
}

pub fn set_profile_name(paths: &Paths, storage: &str, name: &str) -> Result<()> {
    choose_profile(paths, storage, name, ProfileChoice::Local)
}

#[derive(Clone, Copy)]
pub enum ProfileChoice<'a> {
    Local,
    Existing(&'a str),
    Create(&'a str),
}

pub fn choose_profile(
    paths: &Paths,
    storage: &str,
    name: &str,
    choice: ProfileChoice<'_>,
) -> Result<()> {
    validate_profile(name)?;
    let db = Store::open_index(paths, false)?;
    let _guard = lock(paths)?;
    let accounts = Accounts::load(paths)?;
    let s = storage_account(&accounts, storage)?;
    ensure!(
        !enrolled(&db)?.is_some_and(|e| e.storage == s.id && e.profile != name),
        "Turn off sync on this device before switching profiles."
    );
    let select = || db.set_state("", &profile_key(&s.id), Some(name));
    let pass = match choice {
        ProfileChoice::Local => return select(),
        ProfileChoice::Existing(pass) | ProfileChoice::Create(pass) => pass,
    };
    check_password(pass)?;
    let target = profile_target(s, paths, name)?;
    let mut remote = s.open(paths)?.with_profile(name)?;
    if matches!(choice, ProfileChoice::Existing(_)) && !block_on(remote.verify_profile(pass))? {
        // A legacy profile may only have an encrypted account directory.
        block_on(mapping::verify_directory(&remote, pass))?;
    }
    crate::accounts::publish_credential(KEY_KIND, &target, pass, || {
        if matches!(choice, ProfileChoice::Create(_)) {
            block_on(remote.create_profile(paths, pass))?;
        }
        select()
    })
}

/// Enable uses only the credential saved for this exact storage destination
/// and profile. A missing credential sends the user to Choose Profile.
pub fn review_saved_profile(
    paths: &Paths,
    storage: &str,
    profile: &str,
    report: &dyn Fn(Progress),
) -> Result<Option<JoinReview>> {
    let accounts = Accounts::load(paths)?;
    let s = storage_account(&accounts, storage)?;
    let target = profile_target(s, paths, profile)?;
    let Some(pass) = secrets::lookup(KEY_KIND, &target)?.map(secrets::MasterPassword::new) else {
        return Ok(None);
    };
    let review = review_profile(paths, storage, profile, &pass, report)?;
    Ok(Some(review.using_saved_password(&target)?))
}

pub fn list_profiles(paths: &Paths, storage: &str) -> Result<Vec<String>> {
    let accounts = Accounts::load(paths)?;
    let s = storage_account(&accounts, storage)?;
    block_on(s.open(paths)?.profiles())
}

const KEY_KIND: &str = secrets::SYNC_PASSWORD;
const INTERVAL: i64 = 900;

#[derive(Serialize, Deserialize)]
struct Enrollment {
    #[serde(default = "default_profile")]
    profile: String,
    storage: String,
    target: String,
    mail: bool,
    tasks: bool,
    #[serde(default)]
    extra: Options,
}

fn enrolled(db: &Store) -> Result<Option<Enrollment>> {
    db.state("", ENROLLMENT)?
        .map(|text| serde_json::from_str(&text))
        .transpose()
        .map_err(Into::into)
}

fn lock(paths: &Paths) -> Result<crate::store::AccountLock> {
    coordination::claim(paths, "private-sync")?.context("Sync is already running")
}

pub struct Selection {
    pub profile: String,
    pub storage: String,
    pub tasks: bool,
    pub mail: bool,
    pub extra: Options,
}

pub fn selection(store: &Store) -> Result<Option<Selection>> {
    Ok(enrolled(store)?.map(|e| Selection {
        profile: e.profile,
        storage: e.storage,
        tasks: e.tasks,
        mail: e.mail,
        extra: e.extra,
    }))
}

pub fn check_password(first: &str) -> Result<()> {
    ensure!(
        first.chars().count() >= 12,
        "Use at least 12 characters for sync"
    );
    Ok(())
}

/// Reports work as it starts. Area names are fixed schema identifiers, never
/// account names, object keys, or secrets. Counters restart for each phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Checking {
        area: &'static str,
        current: usize,
        total: usize,
    },
    Backup,
    CheckingRemote,
    Syncing {
        area: &'static str,
        current: usize,
        total: usize,
    },
    Checkpoint,
    Publishing,
}

pub fn enable(paths: &Paths, storage: &str, mail: bool, passphrase: &str) -> Result<()> {
    enable_selected(paths, storage, mail, Options::default(), passphrase)
}

pub fn enable_selected(
    paths: &Paths,
    storage: &str,
    mail: bool,
    extra: Options,
    passphrase: &str,
) -> Result<()> {
    enable_with_progress(paths, storage, mail, extra, passphrase, &|_| {})
}

pub fn enable_with_progress(
    paths: &Paths,
    storage: &str,
    mail: bool,
    extra: Options,
    passphrase: &str,
    report: &dyn Fn(Progress),
) -> Result<()> {
    let review = review_enable(paths, storage, mail, extra, passphrase, report)?;
    let choices = review.choices();
    review.confirm(paths, &choices)
}

/// Inspect the remote location without saving credentials or enabling background sync.
pub fn review_enable(
    paths: &Paths,
    storage: &str,
    mail: bool,
    extra: Options,
    passphrase: &str,
    report: &dyn Fn(Progress),
) -> Result<JoinReview> {
    review_named(
        paths,
        storage,
        &storage_profile(paths, storage)?,
        mail,
        extra,
        passphrase,
        report,
    )
}

pub fn review_named(
    paths: &Paths,
    storage: &str,
    profile: &str,
    mail: bool,
    extra: Options,
    passphrase: &str,
    report: &dyn Fn(Progress),
) -> Result<JoinReview> {
    validate_profile(profile)?;
    let db = Store::open(paths)?;
    let _guard = lock(paths)?;
    check_password(passphrase)?;
    let accounts = Accounts::load(paths)?;
    let s = storage_account(&accounts, storage)?;
    ensure!(
        s.enabled && !s.read_only,
        "Choose an enabled, writable storage account"
    );
    let tasks = extra.task_details.unwrap_or(s.tasks_database);
    ensure!(
        tasks || mail || extra.any(),
        "Choose at least one area to sync"
    );
    ensure!(
        tasks || !(extra.links || extra.local_tasks),
        "Select task details to sync local tasks or links"
    );
    if let Some(current) = enrolled(&db)? {
        ensure!(
            current.storage == s.id && current.target == profile_target(s, paths, profile)?,
            "Turn off sync on this device before changing its storage location or profile."
        );
        // Changing the selected areas can leave no overlap with the old logs.
        // Do not silently start using a second key for the same profile.
        if let Some(saved) =
            secrets::lookup(KEY_KIND, &current.target)?.map(secrets::MasterPassword::new)
        {
            ensure!(
                saved.as_str() == passphrase,
                "Use the existing sync passphrase when changing setup"
            );
        }
    }
    let entry = Enrollment {
        storage: s.id.clone(),
        profile: profile.to_owned(),
        target: profile_target(s, paths, profile)?,
        mail,
        tasks,
        extra,
    };
    // Verify an existing log before changing an enrolled device's passphrase.
    let storage = s.open(paths)?.with_profile(profile)?;
    let history = block_on(async {
        storage.check_profile_marker(passphrase).await?;
        let mut found = false;
        let areas = entry.areas(Services::ALL, true);
        for (i, &area) in areas.iter().enumerate() {
            report(Progress::Checking {
                area,
                current: i + 1,
                total: areas.len(),
            });
            if area == "profiles" {
                // Read and authenticate the complete profile log when projecting the join.
                continue;
            }
            if let Some(id) = storage.list_changes(area).await?.first() {
                decode(passphrase, area, &storage.get_change(area, id).await?)?;
                found = true;
            }
        }
        anyhow::Ok(found)
    })?;
    mapping::review(paths, &db, entry, passphrase, &storage, history)
}

/// Desktop setup enables all supported areas.
/// Existing enrollments keep their previous scope until the user confirms.
pub fn review_full_setup(
    paths: &Paths,
    storage: &str,
    passphrase: &str,
    report: &dyn Fn(Progress),
) -> Result<JoinReview> {
    review_profile(
        paths,
        storage,
        &storage_profile(paths, storage)?,
        passphrase,
        report,
    )
}

pub fn review_profile(
    paths: &Paths,
    storage: &str,
    profile: &str,
    passphrase: &str,
    report: &dyn Fn(Progress),
) -> Result<JoinReview> {
    review_named(
        paths,
        storage,
        profile,
        true,
        Options::all_data(),
        passphrase,
        report,
    )
}

pub fn disable(paths: &Paths) -> Result<()> {
    disable_for(paths, None)
}

pub fn disable_for(paths: &Paths, storage: Option<&str>) -> Result<()> {
    let db = Store::open(paths)?;
    let _guard = lock(paths)?;
    if let Some(entry) = enrolled(&db)? {
        ensure!(
            storage.is_none_or(|id| id == entry.storage),
            "Sync settings changed. Reopen File Storage."
        );
        // The password belongs to the selected profile, independently of enrollment.
        db.transaction(|db| {
            db.set_state("", &profile_key(&entry.storage), Some(&entry.profile))?;
            db.set_state("", ENROLLMENT, None)
        })?;
    }
    Ok(())
}

pub fn status(paths: &Paths) -> Result<String> {
    let db = Store::open(paths)?;
    let Some(entry) = enrolled(&db)? else {
        return Ok("Sync disabled".into());
    };
    let accounts = Accounts::load(paths)?;
    let s = accounts.find(&entry.storage)?;
    validate_target(s, paths, &entry)?;
    let areas = entry.areas(Services::ALL, s.tasks_database);
    let enabled = areas.join(", ");
    let stats = checks::summary(&db, &entry, &areas)?;
    Ok(format!(
        "Sync · {} · {} · {}\n{stats}",
        s.name,
        entry.profile,
        if enabled.is_empty() {
            "paused"
        } else {
            &enabled
        },
    ))
}

fn validate_target(s: &Settings, paths: &Paths, e: &Enrollment) -> Result<()> {
    ensure!(
        profile_target(s, paths, &e.profile)? == e.target,
        "Storage destination changed. Enable sync again."
    );
    ensure!(
        s.enabled && !s.read_only,
        "Sync storage is disabled or read only"
    );
    Ok(())
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Revision {
    clock: u64,
    author: String,
    // None is an explicit deletion. A hidden or unavailable task never implies one.
    value: Option<Value>,
}

type Changes = BTreeMap<String, Revision>;

#[derive(Serialize, Deserialize)]
struct Batch {
    format: String,
    changes: Changes,
}

fn decode(passphrase: &str, area: &str, bytes: &[u8]) -> Result<Changes> {
    let plain = secrets::open_backup(passphrase, bytes)?;
    let batch: Batch = serde_json::from_slice(&plain)?;
    ensure!(
        batch.format == format!("thurn-sync-v1/{area}"),
        "Unexpected sync payload"
    );
    Ok(batch.changes)
}

#[derive(Default, Serialize, Deserialize)]
struct Log {
    seen: BTreeSet<String>,
    heads: Changes,
    applied: BTreeSet<String>,
    pending: BTreeSet<String>,
}

impl Log {
    fn receive(&mut self, changes: Changes) {
        for (key, remote) in changes {
            if let Some(local) = self.heads.get(&key) {
                match (remote.clock, &remote.author).cmp(&(local.clock, &local.author)) {
                    std::cmp::Ordering::Less => continue,
                    std::cmp::Ordering::Equal => {
                        self.pending.remove(&key);
                        continue;
                    }
                    _ => {}
                }
            }
            self.pending.remove(&key);
            self.heads.insert(key, remote);
        }
    }

    fn merge(&mut self, local: &Snapshot, incoming: Log) -> Result<Records> {
        let author = Uuid::new_v4().to_string();
        let keys: BTreeSet<_> = self
            .applied
            .iter()
            .chain(local.values.keys())
            .cloned()
            .collect();
        // Stamp unsent local edits against the version the user actually saw,
        // before merging concurrently published edits from another device.
        for key in keys {
            if !local.available(&key) {
                continue;
            }
            let previous = self.heads.get(&key);
            // A temporary loss of a collection must not shorten a saved order
            // or be mistaken for removal of an association.
            if previous.is_some_and(|r| !local.ready(&key, r.value.as_ref())) {
                continue;
            }
            // On first enrollment prefer existing remote values over local defaults.
            if !self.applied.contains(&key)
                && (previous.is_some() || incoming.heads.contains_key(&key))
            {
                continue;
            }
            let value = local.values.get(&key);
            if previous.and_then(|r| r.value.as_ref()) == value {
                continue;
            }
            let clock = previous
                .map_or(0, |r| r.clock)
                .checked_add(1)
                .context("Invalid sync revision")?;
            self.heads.insert(
                key.clone(),
                Revision {
                    clock,
                    author: author.clone(),
                    value: value.cloned(),
                },
            );
            self.pending.insert(key);
        }
        self.receive(incoming.heads);
        self.seen.extend(incoming.seen);
        let mut out = Records::new();
        self.applied.clear();
        for (key, rev) in &self.heads {
            if !local.available(key) {
                continue;
            }
            if !local.ready(key, rev.value.as_ref()) {
                if let Some(value) = local.values.get(key) {
                    out.insert(key.clone(), value.clone());
                }
                continue;
            }
            self.applied.insert(key.clone());
            if let Some(value) = &rev.value {
                out.insert(key.clone(), value.clone());
            }
        }
        Ok(out)
    }

    /// Bound the encoded batch before encryption. Leave room for the envelope
    /// under the object store's 16 MiB limit. Publish parent lists before their
    /// items and remove them last so an interrupted pass can be resumed.
    fn batch(&self, area: &str, limit: usize) -> Result<Batch> {
        let mut batch = Batch {
            format: format!("thurn-sync-v1/{area}"),
            changes: Changes::new(),
        };
        let mut size = serde_json::to_vec(&batch)?.len();
        let mut keys: Vec<_> = self.pending.iter().collect();
        if matches!(area, "contacts" | "local-tasks") {
            keys.sort_by_key(|k| {
                if !k.starts_with("list/") {
                    1
                } else if self.heads[*k].value.is_some() {
                    0
                } else {
                    2
                }
            });
        }
        for key in keys {
            let rev = &self.heads[key];
            // JSON key, colon, revision and optional comma.
            size += serde_json::to_vec(key)?.len() + serde_json::to_vec(rev)?.len() + 2;
            if size > limit {
                ensure!(
                    !batch.changes.is_empty(),
                    "A single {area} record exceeds the sync size limit"
                );
                break;
            }
            batch.changes.insert(key.clone(), rev.clone());
        }
        Ok(batch)
    }
}

struct Sync<'a> {
    paths: &'a Paths,
    report: &'a dyn Fn(Progress),
    db: &'a Store,
    local_tasks: bool,
    storage: Storage,
    password: secrets::MasterPassword,
    target: String,
}

fn notify(db: &Store, area: &str) -> Result<()> {
    let channel = match area {
        "local-tasks" | "links" => "tasks",
        "profiles" | "preferences" | "calendar" | "subscriptions" => "config",
        _ => area,
    };
    db.set_state(
        "",
        &format!("private.changed.{channel}"),
        Some(&Uuid::new_v4().to_string()),
    )?;
    Ok(())
}

impl Sync<'_> {
    async fn reconcile(
        &mut self,
        area: &str,
        index: &mut checks::Index,
        now: i64,
        manual: bool,
        compact: bool,
        force_full: bool,
    ) -> Result<()> {
        let check_key = checks::Check::key(&self.target, area);
        let mut check: checks::Check = checks::read(self.db, &check_key)?;
        let mut local_stamp = checks::stamp(self, area)?;
        let remote_stamp = index.fingerprint(area)?;
        let full = manual || force_full || checks::expired(now, check.full, checks::DAY);
        let remote_changed = remote_stamp != check.remote;
        let local_changed = local_stamp != check.local;
        check.quick =
            !full && !local_changed && !remote_changed && !check.pending && !check.waiting;
        check.sent = 0;
        check.received = 0;
        check.last = now;
        if check.quick {
            log::debug!(
                "Sync {area}: unchanged local revision and remote manifest, skipping snapshot"
            );
            return checks::write(self.db, &check_key, &check);
        }
        log::info!(
            "Sync {area}: manual={manual} full={full} local_changed={local_changed} remote_changed={remote_changed} pending={} waiting={}",
            check.pending,
            check.waiting
        );
        let key = format!("{ENROLLMENT}.{}.{area}", self.target);
        let mut log: Log = self
            .db
            .state("", &key)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default();
        let list = full || remote_changed || check.pending;
        let listing = if list {
            self.storage.list_changes(area).await?
        } else {
            vec![]
        };
        let mut history_changed = false;
        if list {
            let present: BTreeSet<_> = listing.iter().cloned().collect();
            let n = log.seen.len();
            log.seen.retain(|id| present.contains(id));
            history_changed = n != log.seen.len();
        }
        // Keep only the latest revision of each record during first sync.
        let mut incoming = Log::default();
        for id in listing {
            if log.seen.contains(&id) {
                continue;
            }
            let encrypted = self.storage.get_change(area, &id).await?;
            incoming.receive(decode(&self.password, area, &encrypted)?);
            incoming.seen.insert(id);
        }
        check.received = incoming.seen.len();
        let received = !incoming.seen.is_empty();
        // No HTTP, key derivation or encryption while holding a database lock.
        {
            // Serialize configuration edits against Settings. Acquire this lock before SQLite.
            let file = matches!(
                area,
                "profiles" | "preferences" | "calendar" | "subscriptions"
            )
            .then(|| crate::config::edit::ConfigEdit::open(&self.paths.config_file))
            .transpose()?;
            let cfg = Config::existing(&self.paths.config_file)?;
            self.db.transaction(|db| {
                let local = if area == "profiles" {
                    let (_, doc) = file.as_ref().context("Missing account settings")?;
                    let values = profiles::read(&cfg, &doc.to_string(), &log)?;
                    Snapshot::profiles(values, &self.target)
                } else {
                    Snapshot::read(db, &cfg, area, self.local_tasks)?
                };
                let previously_applied = log.applied.clone();
                let merged = log.merge(&local, incoming)?;
                let changed = local.values != merged;
                if changed {
                    local.write(db, &merged, file)?;
                    // Only accept our own transaction's clock. An external config
                    // replacement since the original stamp still needs a new pass.
                    let after = checks::stamp(self, area)?;
                    if checks::file_part(&after) == checks::file_part(&local_stamp) {
                        local_stamp = after;
                    }
                    notify(db, area)?;
                }
                check.waiting = log
                    .heads
                    .iter()
                    .any(|(k, r)| local.available(k) && !local.ready(k, r.value.as_ref()));
                if changed
                    || history_changed
                    || received
                    || !log.pending.is_empty()
                    || previously_applied != log.applied
                {
                    db.set_state("", &key, Some(&serde_json::to_string(&log)?))?;
                }
                if !log.pending.is_empty() {
                    check.pending = true;
                    checks::write(db, &check_key, &check)?;
                    index.dirty(self, area)?;
                }
                Ok(())
            })?
        };
        while !log.pending.is_empty() {
            let batch = log.batch(area, 16 * 1024 * 1024 - 1024)?;
            let plain = secrets::MasterPassword::new(serde_json::to_string(&batch)?);
            let encrypted = secrets::seal_backup(&self.password, plain.as_bytes())?;
            let id = self
                .storage
                .put_change(self.paths, area, &encrypted)
                .await?;
            for key in batch.changes.keys() {
                log.pending.remove(key);
            }
            log.seen.insert(id);
            check.sent += 1;
            self.db
                .set_state("", &key, Some(&serde_json::to_string(&log)?))?;
        }
        if list {
            let before = check.retired;
            self.compact(area, &mut log, &mut check, index, now, compact)
                .await?;
            if check.retired != before {
                checks::write(self.db, &key, &log)?;
            }
        }
        check.pending = false;
        check.local = local_stamp;
        check.remote = remote_stamp;
        if full {
            check.full = now;
        }
        check.records = log.heads.values().filter(|v| v.value.is_some()).count();
        check.bytes = log
            .heads
            .iter()
            .filter_map(|(k, r)| r.value.as_ref().map(|v| (k, v)))
            .try_fold(0usize, |sum, item| {
                serde_json::to_vec(&item).map(|v| sum + v.len())
            })?;
        check.objects = log.seen.len();
        log::info!(
            "Sync {area}: {} records, {} batches fetched, {} uploaded, {} in history",
            check.records,
            check.received,
            check.sent,
            check.objects
        );
        checks::write(self.db, &check_key, &check)
    }
}

pub fn now(paths: &Paths) -> Result<()> {
    run(paths, Services::ALL, true, None)
}

pub fn now_for(paths: &Paths, storage: &str, services: Services) -> Result<()> {
    run(paths, services, true, Some(storage))
}

fn run(paths: &Paths, services: Services, manual: bool, storage: Option<&str>) -> Result<()> {
    process(paths, services, manual, storage, false, &|_| {}).map(|_| ())
}
pub fn compact(paths: &Paths, services: Services, storage: Option<&str>) -> Result<()> {
    process(paths, services, true, storage, true, &|_| {}).map(|_| ())
}

pub fn sync_with_progress(
    paths: &Paths,
    storage: &str,
    services: Services,
    compact: bool,
    report: &dyn Fn(Progress),
) -> Result<()> {
    process(paths, services, true, Some(storage), compact, report).map(|_| ())
}

/// True only if at least one area was due and was checked.
fn process(
    paths: &Paths,
    services: Services,
    manual: bool,
    storage: Option<&str>,
    compact: bool,
    report: &dyn Fn(Progress),
) -> Result<bool> {
    let db = Store::open(paths)?;
    let Some(_guard) = coordination::claim(paths, "private-sync")? else {
        ensure!(!manual, "Sync is already running");
        return Ok(false);
    };
    let Some(entry) = enrolled(&db)? else {
        ensure!(!manual, "Enable sync first");
        return Ok(false);
    };
    let accounts = Accounts::load(paths)?;
    let s = accounts.find(&entry.storage)?;
    ensure!(
        storage.is_none_or(|id| id == entry.storage),
        "Sync settings changed. Reopen File Storage."
    );
    if !manual && (s.read_only || !s.enabled) {
        return Ok(false);
    }
    validate_target(s, paths, &entry)?;
    let enabled = entry.areas(services, s.tasks_database);
    if enabled.is_empty() {
        ensure!(
            !manual,
            "No selected sync areas are active in this build. Check File Storage."
        );
        return Ok(false);
    }
    let now = jiff::Timestamp::now().as_second();
    let mut due = vec![];
    for area in enabled {
        let last = format!("{ENROLLMENT}.{}.{area}.last", entry.target);
        let elapsed = db
            .state("", &last)?
            .and_then(|t| t.parse::<i64>().ok())
            .map(|t| now.saturating_sub(t));
        if manual || elapsed.is_none_or(|n| !(0..INTERVAL).contains(&n)) {
            due.push((area, last));
        }
    }
    if due.is_empty() {
        return Ok(false);
    }
    block_on(async {
        let password = secrets::MasterPassword::new(
            secrets::lookup(KEY_KIND, &entry.target)?
                .context("Open Choose Profile to save the profile password")?,
        );
        let mut sync = Sync {
            paths,
            report,
            db: &db,
            local_tasks: entry.extra.local_tasks,
            storage: s.open(paths)?.with_profile(&entry.profile)?,
            password,
            target: entry.target.clone(),
        };
        let mut failure = None;
        report(Progress::CheckingRemote);
        let (mut index, fallback) = checks::Index::probe(&sync, manual).await?;
        let retry = index.pending || fallback;
        let total = due.len();
        for (i, (area, last)) in due.into_iter().enumerate() {
            report(Progress::Syncing {
                area,
                current: i + 1,
                total,
            });
            if let Err(error) = sync
                .reconcile(area, &mut index, now, manual, compact, retry)
                .await
            {
                log::warn!("Sync failed for {area}, retry scheduled");
                if failure.is_none() {
                    failure = Some(error.context(format!("Sync failed for {area}")));
                }
                continue;
            }
            db.set_state("", &last, Some(&now.to_string()))?;
        }
        // Publish the account list after reconciliation so new accounts and
        // renames are visible in the very same sync pass.
        mapping::directory(
            &db,
            paths,
            &entry,
            s.tasks_database,
            &sync.password,
            &mut index,
        )?;
        if index.pending {
            report(Progress::Publishing);
        }
        index.publish(&mut sync).await?;
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(true)
    })
}

impl App {
    pub(crate) fn start_private_sync(&self) {
        if !self.services.calendar && !self.services.mail && !self.services.contacts {
            return;
        }
        let weak = self.weak.clone();
        runtime::spawn(async move {
            runtime::sleep(Duration::from_secs(15)).await;
            loop {
                let mut next = Duration::from_secs(60);
                if let Some(app) = weak.upgrade() {
                    if app.network.online()
                        && !app.engine.applying.get()
                        && app.store.state("", ENROLLMENT).ok().flatten().is_some()
                    {
                        let (paths, services) = (app.paths.clone(), app.services);
                        drop(app);
                        let result = jobs::work("private-sync", move || {
                            process(&paths, services, false, None, false, &|_| {})
                        })
                        .await;
                        if !matches!(result, Ok(Ok(false)))
                            && let Some(app) = weak.upgrade()
                        {
                            let failed = !matches!(result, Ok(Ok(true)));
                            if failed {
                                next = Duration::from_secs(300);
                                app.record_activity("Sync failed. Check File Storage or run thurn-cli private-sync now for details.", true);
                            }
                            app.ui(|ui| ui.private_sync_finished(failed));
                        }
                    }
                } else {
                    break;
                }
                runtime::sleep(next).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{headless::Session, tasks::Prefs, ui_state::UiState};
    use std::sync::{Arc, Mutex};
    use thurn_mail::sharing::testing::{Bucket, mock};

    #[test]
    fn concurrent_edits_converge_in_any_order() {
        let edit = |clock, author: &str, value| Revision {
            clock,
            author: author.to_owned(),
            value,
        };
        let one = Changes::from([
            ("folder/1".into(), edit(1, "a", Some("Old".into()))),
            ("folder/2".into(), edit(2, "z", None)),
        ]);
        let two = Changes::from([
            ("folder/1".into(), edit(2, "b", Some("New".into()))),
            (
                "folder/2".into(),
                edit(2, "a", Some("Concurrent rename".into())),
            ),
        ]);
        let mut first = Log::default();
        let mut second = Log::default();
        first.receive(one.clone());
        first.receive(two.clone());
        second.receive(two);
        second.receive(one);
        assert!(first.heads == second.heads);
        assert_eq!(first.heads["folder/1"].value, Some("New".into()));
        assert!(first.heads["folder/2"].value.is_none());
    }

    #[test]
    #[ignore = "requires a disposable loopback MinIO server with a thurn-test bucket"]
    fn minio_private_sync() -> Result<()> {
        assert!(secrets::isolated());
        let port: u16 = std::env::var("THURN_TEST_MINIO_PORT")?.parse()?;
        let a = Session::new(0)?;
        let b = Session::new(0)?;
        let storage = Settings {
            enabled: true,
            tasks_database: true,
            bucket: "thurn-test".into(),
            name: "Local".into(),
            access_key: "THURNTEST".into(),
            prefix: format!("test/{}", Uuid::new_v4()),
            endpoint: format!("http://127.0.0.1:{port}"),
            ..Settings::default()
        };
        for s in [&a, &b] {
            Accounts::save(
                &s.app.paths,
                storage.clone(),
                &std::env::var("THURN_TEST_MINIO_PASSWORD")?,
            )?;
        }
        let mut p = Prefs::load(&a.db)?;
        p.organize
            .folders
            .insert("one".into(), "Private planning".into());
        p.save(&a.db)?;
        enable(&a.app.paths, "Local", false, "minio-test-passphrase")?;
        now(&a.app.paths)?;
        enable(&b.app.paths, "Local", false, "minio-test-passphrase")?;
        now(&b.app.paths)?;
        let mut peer = Prefs::load(&b.db)?;
        assert_eq!(peer.organize.folders["one"], "Private planning");
        peer.organize.folders.remove("one");
        peer.save(&b.db)?;
        now(&b.app.paths)?;
        now(&a.app.paths)?;
        assert!(Prefs::load(&a.db)?.organize.folders.is_empty());
        let remote = storage.open(&b.app.paths)?;
        block_on(async {
            assert_eq!(remote.list_changes("tasks").await?.len(), 2);
            assert!(remote.list_changes("mail").await?.is_empty());
            assert!(remote.list_settings_backups().await?.is_empty());
            anyhow::Ok(())
        })
    }

    #[test]
    fn two_profiles_exchange_only_encrypted_edits_and_retry_an_ambiguous_write() -> Result<()> {
        assert!(secrets::isolated());
        let a = Session::new(0)?;
        let b = Session::new(0)?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let bucket = Arc::new(Mutex::new(Bucket::default()));
        let storage = Settings {
            enabled: true,
            tasks_database: true,
            bucket: "bucket".into(),
            name: "Storage".into(),
            access_key: "EXAMPLE".into(),
            endpoint: format!("http://{}", listener.local_addr()?),
            ..Settings::default()
        };
        let rt = tokio::runtime::Runtime::new()?;
        let served = bucket.clone();
        rt.spawn(async move {
            mock(tokio::net::TcpListener::from_std(listener).unwrap(), served).await
        });
        for s in [&a, &b] {
            Accounts::save(&s.app.paths, storage.clone(), "synthetic")?;
            enable(&s.app.paths, "Storage", true, "a long test passphrase")?;
        }
        let mut p = Prefs::load(&a.db)?;
        p.width = 1234;
        p.organize
            .folders
            .insert("one".into(), "Secret project".into());
        p.save(&a.db)?;
        let mut mail = UiState {
            threads: true,
            compose_headers: vec!["Bcc".into()],
            ..Default::default()
        };
        a.app.load_mail_preferences(&mut mail)?;
        now(&a.app.paths)?;
        {
            let server = bucket.lock().unwrap();
            assert_eq!(server.uploads, 2);
            assert!(server.data.iter().all(|(path, (_, bytes))| {
                path.contains("/thurn/application/profiles/Default/sync/v1/")
                    && !String::from_utf8_lossy(bytes).contains("Secret project")
            }));
        }
        assert!(enable(&b.app.paths, "Storage", true, "wrong test passphrase").is_err());
        now(&b.app.paths)?;
        let mut other = Prefs::load(&b.db)?;
        assert_eq!(other.organize.folders["one"], "Secret project");
        assert_ne!(other.width, 1234);
        let mut restored = UiState::default();
        b.app.load_mail_preferences(&mut restored)?;
        assert!(restored.threads && restored.compose_headers == ["Bcc"]);
        now(&a.app.paths)?;
        assert_eq!(bucket.lock().unwrap().uploads, 2, "clean sync must not PUT");
        other.organize.folders.clear();
        other.save(&b.db)?;
        bucket.lock().unwrap().lose_ack = true;
        assert!(now(&b.app.paths).is_err());
        now(&b.app.paths)?;
        assert_eq!(
            bucket.lock().unwrap().uploads,
            3,
            "lost acknowledgment must not duplicate a change"
        );
        p.organize.folders.insert("two".into(), "Another".into());
        p.save(&a.db)?;
        now(&a.app.paths)?;
        now(&b.app.paths)?;
        p.width = 777;
        p.save(&a.db)?;
        let mut paused = storage.clone();
        paused.tasks_database = false;
        enable(&a.app.paths, "Storage", false, "a long test passphrase")?;
        Accounts::save(&a.app.paths, paused, "synthetic")?;
        let before = bucket.lock().unwrap().uploads;
        run(&a.app.paths, Services::ALL, false, None)?;
        assert!(now(&a.app.paths).is_err());
        assert_eq!(bucket.lock().unwrap().uploads, before);
        for s in [&a, &b] {
            let folders = Prefs::load(&s.db)?.organize.folders;
            assert_eq!(folders.len(), 1);
            assert_eq!(folders["two"], "Another");
            disable(&s.app.paths)?;
            assert!(now(&s.app.paths).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
mod exchange_tests;
