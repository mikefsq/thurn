//! Recovery copies are independent of the replication history. Only an explicit
//! restore can put their contents back in the live data and outbound change log.
use super::*;
use crate::store::sha_hex;
use checks::{date, size};

#[derive(Serialize, Deserialize)]
struct Archive {
    format: String,
    area: String,
    created: i64,
    values: Records,
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    checked: i64,
    created: i64,
    digest: String,
    name: String,
}

fn saved_key(target: &str, area: &str) -> String {
    format!("{ENROLLMENT}.{target}.{area}.backup")
}

pub fn summary(db: &Store, services: Services, database: bool, failed: bool) -> Result<String> {
    let Some(entry) = enrolled(db)? else {
        return Ok(String::new());
    };
    let areas = entry.areas(services, database);
    if areas.is_empty() {
        return Ok("Paused · No selected areas available in this build.".into());
    }
    let mut count = 0;
    let mut bytes = 0;
    let mut oldest = i64::MAX;
    let mut pending = false;
    for area in areas {
        let c: checks::Check = checks::read(db, &checks::Check::key(&entry.target, area))?;
        oldest = oldest.min(c.last);
        pending |= c.waiting || c.pending;
        count += c.records;
        bytes += c.bytes;
    }
    if oldest == 0 {
        return Ok("Waiting for the first complete sync.".into());
    }
    let state = if pending {
        "Changes pending · Checked"
    } else if failed || checks::expired(jiff::Timestamp::now().as_second(), oldest, INTERVAL * 2) {
        "Last checked"
    } else {
        "Up to date · Checked"
    };
    Ok(format!(
        "{state} {}\n{count} records ({}) · Every 15 minutes",
        date(oldest)?,
        size(bytes as u64)
    ))
}

/// Show the most recent verified copy for each kind, independently of the sync check.
pub fn backup_status(db: &Store, services: Services, database: bool) -> Result<String> {
    let Some(entry) = enrolled(db)? else {
        return Ok(String::new());
    };
    let mut times = Vec::new();
    for area in entry.areas(services, database) {
        let saved: Saved = checks::read(db, &saved_key(&entry.target, area))?;
        times.push(saved.created);
    }
    let accounts: Saved = checks::read(db, &saved_key(&entry.target, "accounts"))?;
    let mut lines = Vec::new();
    // Only report a full set if every currently enabled area has a verified copy.
    if let Some(t) = times.into_iter().min().filter(|t| *t > 0) {
        lines.push(format!(
            "Sync data backed up · oldest active snapshot {}",
            date(t)?
        ));
    } else if entry.extra.automatic {
        lines.push("Waiting for the first complete sync data backup.".into());
    }
    if accounts.created > 0 {
        lines.push(format!(
            "Account settings backed up {}",
            date(accounts.created)?
        ));
    } else if entry.extra.account_backup {
        lines.push("Waiting for the first account settings backup.".into());
    }
    Ok(lines.join("\n"))
}

pub(crate) fn forget_account_backup(paths: &Paths, storage: &Settings, name: &str) -> Result<()> {
    let db = Store::open(paths)?;
    let key = saved_key(&storage.key(paths), "accounts");
    db.transaction(|db| {
        if checks::read::<Saved>(db, &key)?.name == name {
            db.set_state("", &key, None)?;
        }
        Ok(())
    })
}

fn with_sync<T>(
    paths: &Paths,
    services: Services,
    id: Option<&str>,
    work: impl FnOnce(&mut Sync<'_>, &[&'static str]) -> Result<T>,
) -> Result<T> {
    let db = Store::open(paths)?;
    let _guard = lock(paths)?;
    let e = enrolled(&db)?.context("Enable private sync first")?;
    ensure!(
        id.is_none_or(|v| v == e.storage),
        "Reopen the selected storage account"
    );
    let accounts = Accounts::load(paths)?;
    let s = accounts.find(&e.storage)?;
    validate_target(s, paths, &e)?;
    let areas = e.areas(services, s.tasks_database);
    ensure!(!areas.is_empty(), "No active sync areas in this build");
    let mut sync = Sync {
        paths,
        report: &|_| {},
        db: &db,
        storage: s.open(paths)?,
        local_tasks: e.extra.local_tasks,
        password: secrets::MasterPassword::new(
            secrets::lookup(KEY_KIND, &e.target)?.context("Set the sync passphrase again")?,
        ),
        target: e.target,
    };
    work(&mut sync, &areas)
}

pub fn usage(paths: &Paths, services: Services, id: Option<&str>) -> Result<String> {
    with_sync(paths, services, id, |s, areas| {
        let (history, backups, hints, objects) = block_on(s.storage.application_usage())?;
        let mut lines = vec![
            format!(
                "Local sync state (all areas)  {}",
                size(s.db.private_state_bytes()? as u64)
            ),
            format!(
                "Stored history  {} in {objects} batches\nChange markers  {}\nRecovery and account backups  {}\nTotal in storage  {}",
                size(history),
                size(hints),
                size(backups),
                size(history + backups + hints)
            ),
        ];
        for area in areas {
            let c: checks::Check = checks::read(s.db, &checks::Check::key(&s.target, area))?;
            let mut line = format!(
                "{area}  ·  {} records, {} active, {} batches",
                c.records,
                size(c.bytes as u64),
                c.objects
            );
            if c.checkpoint > 0 {
                line += &format!(", compacted {}", date(c.checkpoint)?);
            }
            let saved: Saved = checks::read(s.db, &saved_key(&s.target, area))?;
            if saved.created > 0 {
                line += &format!(", backed up {}", date(saved.created)?);
            }
            lines.push(line);
        }
        let accounts: Saved = checks::read(s.db, &saved_key(&s.target, "accounts"))?;
        if accounts.created > 0 {
            lines.push(format!("Last account backup  {}", date(accounts.created)?));
        }
        Ok(lines.join("\n"))
    })
}

impl Sync<'_> {
    async fn save_area(&mut self, area: &str, now: i64, manual: bool) -> Result<()> {
        let key = saved_key(&self.target, area);
        let mut last: Saved = checks::read(self.db, &key)?;
        let time = jiff::Timestamp::from_second(now)?;
        let name = if area == "accounts" {
            let name = crate::sharing::settings_backup_filename(
                &format!(
                    "{}-{}",
                    if manual { "manual" } else { "automatic" },
                    Uuid::new_v4()
                ),
                time,
            )?;
            let (_, data) = crate::accounts::encrypted_backup(self.paths, &self.password, false)?;
            self.storage
                .save_account_backup(self.paths, &name, &data)
                .await?;
            name
        } else {
            let cfg = Config::existing(&self.paths.config_file)?;
            let values = self
                .db
                .transaction(|db| Ok(Snapshot::read(db, &cfg, area, self.local_tasks)?.values))?;
            let digest = sha_hex(&serde_json::to_vec(&values)?);
            if !manual && last.digest == digest && self.storage.has_snapshot(&last.name).await? {
                last.checked = now;
                return checks::write(self.db, &key, &last);
            }
            let name = format!(
                "{}-{area}-{}.backup",
                time.strftime("%Y%m%dT%H%M%SZ"),
                Uuid::new_v4()
            );
            let archive = Archive {
                format: "thurn-recovery-v1".into(),
                area: area.into(),
                created: now,
                values,
            };
            let plain = secrets::MasterPassword::new(serde_json::to_string(&archive)?);
            let data = secrets::seal_backup(&self.password, plain.as_bytes())?;
            ensure!(
                data.len() <= 16 * 1024 * 1024,
                "The {area} snapshot exceeds 16 MiB"
            );
            self.storage.save_snapshot(self.paths, &name, &data).await?;
            last.digest = digest;
            name
        };
        log::info!("Private sync {area}: recovery copy verified");
        last.name = name;
        last.created = now;
        last.checked = now;
        checks::write(self.db, &key, &last)
    }

    pub(super) async fn scheduled(
        &mut self,
        due: &[(&'static str, String)],
        opts: Options,
        now: i64,
    ) -> Result<()> {
        let mut errors = Vec::new();
        let mut planned = Vec::new();
        for area in due
            .iter()
            .map(|v| v.0)
            .filter(|_| opts.automatic)
            .chain(opts.account_backup.then_some("accounts"))
        {
            match checks::read::<Saved>(self.db, &saved_key(&self.target, area)) {
                Ok(last) if checks::expired(now, last.checked, checks::DAY) => planned.push(area),
                Ok(_) => {}
                Err(e) => errors.push(format!("{area}: {e}")),
            }
        }
        for (i, &area) in planned.iter().enumerate() {
            (self.report)(Progress::Backup {
                area,
                current: i + 1,
                total: planned.len(),
            });
            if let Err(e) = self.save_area(area, now, false).await {
                log::warn!("Private sync {area}: daily backup failed");
                errors.push(format!("{area}: {e}"));
            }
        }
        ensure!(
            errors.is_empty(),
            "Daily backup failed. {}",
            errors.join(", ")
        );
        Ok(())
    }
}

pub fn backup(paths: &Paths, services: Services, id: Option<&str>) -> Result<usize> {
    backup_with_progress(paths, services, id, BackupScope::SyncData, &|_| {})
}

#[derive(Clone, Copy)]
pub enum BackupScope {
    SyncData,
    AccountSettings,
    Both,
}

pub fn backup_with_progress(
    paths: &Paths,
    services: Services,
    id: Option<&str>,
    scope: BackupScope,
    report: &dyn Fn(Progress),
) -> Result<usize> {
    with_sync(paths, services, id, |s, areas| {
        block_on(async {
            let now = jiff::Timestamp::now().as_second();
            let mut areas = match scope {
                BackupScope::AccountSettings => Vec::new(),
                _ => areas.to_vec(),
            };
            if !matches!(scope, BackupScope::SyncData) {
                areas.push("accounts");
            }
            for (i, &area) in areas.iter().enumerate() {
                report(Progress::Backup {
                    area,
                    current: i + 1,
                    total: areas.len(),
                });
                s.save_area(area, now, true).await?;
            }
            Ok(areas.len())
        })
    })
}

pub fn snapshots(paths: &Paths, services: Services, id: Option<&str>) -> Result<Vec<String>> {
    with_sync(paths, services, id, |s, _| {
        block_on(s.storage.list_snapshots())
    })
}

pub fn delete_snapshot(
    paths: &Paths,
    services: Services,
    id: Option<&str>,
    name: &str,
) -> Result<()> {
    with_sync(paths, services, id, |s, _| {
        block_on(s.storage.remove_snapshot(name))?;
        for area in enrolled(s.db)?
            .context("Sync setup changed")?
            .areas(Services::ALL, true)
        {
            let key = saved_key(&s.target, area);
            if checks::read::<Saved>(s.db, &key)?.name == name {
                s.db.set_state("", &key, None)?;
            }
        }
        Ok(())
    })
}

pub struct Review {
    pub detail: String,
    pub changes: usize,
    target: String,
    archive: Archive,
    before: String,
}

fn compare(local: &Snapshot, archive: &Archive) -> Result<(Records, String, usize, usize)> {
    let mut out = local.values.clone();
    let (mut added, mut skipped) = (0, 0);
    for (key, value) in &archive.values {
        if local.available(key) && local.ready(key, Some(value)) {
            if out.insert(key.clone(), value.clone()).is_none() {
                added += 1;
            }
        } else {
            skipped += 1;
        }
    }
    let before = sha_hex(&serde_json::to_vec(&(&local.values, &out))?);
    Ok((out, before, added, skipped))
}

pub fn preview(paths: &Paths, services: Services, id: Option<&str>, name: &str) -> Result<Review> {
    with_sync(paths, services, id, |s, areas| {
        let data = block_on(s.storage.snapshot(name))?;
        let archive: Archive = serde_json::from_slice(&secrets::open_backup(&s.password, &data)?)?;
        ensure!(
            archive.format == "thurn-recovery-v1" && areas.contains(&archive.area.as_str()),
            "Enable this snapshot’s sync area in a compatible build first"
        );
        let cfg = Config::existing(&paths.config_file)?;
        let local =
            s.db.transaction(|db| Snapshot::read(db, &cfg, &archive.area, s.local_tasks))?;
        let (out, before, added, skipped) = compare(&local, &archive)?;
        let changes = records::diff(&local.values, &out).count();
        let detail = format!(
            "{} · {}\n{} new, {} replaced, {} unavailable. Records absent from this snapshot will be kept. Restored changes will sync to other devices.",
            archive.area,
            date(archive.created)?,
            added,
            changes - added,
            skipped
        );
        Ok(Review {
            detail,
            changes,
            target: s.target.clone(),
            archive,
            before,
        })
    })
}

// Apply exactly the authenticated data that was reviewed. A new local change
// or a newly available provider mapping requires a fresh preview.
pub fn restore(paths: &Paths, services: Services, id: Option<&str>, review: Review) -> Result<()> {
    with_sync(paths, services, id, |s, areas| {
        let area = review.archive.area.as_str();
        ensure!(
            review.target == s.target && areas.contains(&area),
            "Sync setup changed. Review the snapshot again."
        );
        let file = matches!(area, "preferences" | "calendar" | "subscriptions")
            .then(|| crate::config::edit::ConfigEdit::open(&paths.config_file))
            .transpose()?;
        let cfg = Config::existing(&paths.config_file)?;
        s.db.transaction(|db| {
            let local = Snapshot::read(db, &cfg, area, s.local_tasks)?;
            let (out, before, _, _) = compare(&local, &review.archive)?;
            ensure!(
                before == review.before,
                "Local data changed. Review the snapshot again."
            );
            if local.values == out {
                return Ok(());
            }
            let key = format!("{ENROLLMENT}.{}.{area}", s.target);
            let mut log: Log = checks::read(db, &key)?;
            let author = Uuid::new_v4().to_string();
            for k in records::diff(&local.values, &out) {
                let clock = log
                    .heads
                    .get(k)
                    .map_or(0, |r| r.clock)
                    .checked_add(1)
                    .context("Invalid sync revision")?;
                log.heads.insert(
                    k.clone(),
                    Revision {
                        clock,
                        author: author.clone(),
                        value: out.get(k).cloned(),
                    },
                );
                log.applied.insert(k.clone());
                log.pending.insert(k.clone());
            }
            checks::write(db, &key, &log)?;
            let hint = checks::Check::key(&s.target, area);
            let mut check: checks::Check = checks::read(db, &hint)?;
            check.pending = true;
            check.quick = false;
            checks::write(db, &hint, &check)?;
            db.set_state("", &format!("{key}.last"), None)?;
            notify(db, area)?;
            local.write(db, &out, file)
        })
    })
}
