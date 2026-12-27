//! Recovery copies are independent of the replication history. Only an explicit
//! restore can put their contents back in the live data and outbound change log.
use super::*;
use crate::store::sha_hex;
use checks::{date, size};

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    created: i64,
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

pub fn backup_status(db: &Store) -> Result<String> {
    let Some(entry) = enrolled(db)? else {
        return Ok(String::new());
    };
    let saved: Saved = checks::read(db, &saved_key(&entry.target, "full"))?;
    if saved.created == 0 {
        return Ok(String::new());
    }
    Ok(format!("Last verified backup {}", date(saved.created)?))
}

fn forget(db: &Store, target: &str, name: &str) -> Result<()> {
    let key = saved_key(target, "full");
    db.transaction(|db| {
        if checks::read::<Saved>(db, &key)?.name == name {
            db.set_state("", &key, None)?;
        }
        Ok(())
    })
}

pub(crate) fn forget_backup(
    paths: &Paths,
    storage: &Settings,
    profile: &str,
    name: &str,
) -> Result<()> {
    forget(
        &Store::open(paths)?,
        &profile_target(storage, paths, profile)?,
        name,
    )
}

fn with_sync<T>(
    paths: &Paths,
    services: Services,
    id: Option<&str>,
    work: impl FnOnce(&mut Sync<'_>, &[&'static str]) -> Result<T>,
) -> Result<T> {
    let db = Store::open(paths)?;
    let _guard = lock(paths)?;
    let e = enrolled(&db)?.context("Enable sync first")?;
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
        storage: s.open(paths)?.with_profile(&e.profile)?,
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
                "Stored history  {} in {objects} batches\nChange markers  {}\nBackups  {}\nTotal in storage  {}",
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
            lines.push(line);
        }
        let status = backup_status(s.db)?;
        if !status.is_empty() {
            lines.push(status);
        }
        Ok(lines.join("\n"))
    })
}

// The portable account document already includes mail preferences, feeds and
// calendar settings. Store the remaining data in the same authenticated file.
// Create local collections before resolving visibility, tasks and their links.
const AREAS: [&str; 8] = [
    "local-tasks",
    "contacts",
    "mail",
    "annotations",
    "visibility",
    "tasks",
    "links",
    "calendar",
];

#[derive(Serialize, Deserialize)]
pub(crate) struct BackupData {
    areas: BTreeMap<String, Records>,
}

impl BackupData {
    pub(crate) fn capture(db: &Store, cfg: &Config) -> Result<Self> {
        db.transaction(|db| {
            let mut areas = BTreeMap::new();
            for area in AREAS {
                let snapshot = Snapshot::read(db, cfg, area, true)?;
                areas.insert(area.to_string(), snapshot.values);
            }
            Ok(Self { areas })
        })
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.areas.len() == AREAS.len() && AREAS.iter().all(|k| self.areas.contains_key(*k)),
            "Incomplete or unsupported sync backup"
        );
        Ok(())
    }

    pub(crate) fn count(&self) -> usize {
        self.areas.values().map(Records::len).sum()
    }

    pub(crate) fn fingerprint(db: &Store, cfg: &Config) -> Result<String> {
        Ok(sha_hex(&serde_json::to_vec(&Self::capture(db, cfg)?)?))
    }

    // Called inside the account install transaction, using the incoming config
    // and the destination's local IDs. Never overwrite the live sync log.
    pub(crate) fn apply(&self, db: &Store, cfg: &Config, text: &mut String) -> Result<usize> {
        let mut skipped = 0;
        for area in AREAS {
            let local = Snapshot::read(db, cfg, area, true)?;
            let mut out = local.values.clone();
            for (key, value) in &self.areas[area] {
                if local.available(key) && local.ready(key, Some(value)) {
                    out.insert(key.clone(), value.clone());
                } else {
                    skipped += 1;
                }
            }
            if local.values != out {
                if area == "calendar" {
                    local.update_calendar(text, &out)?;
                } else {
                    local.write(db, &out, None)?;
                }
                notify(db, area)?;
            }
        }
        // Force a fresh comparison on the next sync, including settings that
        // arrived in the configuration document instead of the database.
        if let Some(entry) = enrolled(db)? {
            for area in entry.areas(Services::ALL, true) {
                let key = checks::Check::key(&entry.target, area);
                let mut check: checks::Check = checks::read(db, &key)?;
                check.quick = false;
                checks::write(db, &key, &check)?;
                db.set_state(
                    "",
                    &format!("{ENROLLMENT}.{}.{area}.last", entry.target),
                    None,
                )?;
            }
        }
        Ok(skipped)
    }
}

pub fn backup(paths: &Paths, services: Services, id: Option<&str>) -> Result<usize> {
    backup_with_progress(paths, services, id, &|_| {})
}

pub fn backup_with_progress(
    paths: &Paths,
    services: Services,
    id: Option<&str>,
    report: &dyn Fn(Progress),
) -> Result<usize> {
    with_sync(paths, services, id, |s, _| {
        report(Progress::Backup);
        let now = jiff::Timestamp::now();
        let name =
            crate::sharing::settings_backup_filename(&format!("full-{}", Uuid::new_v4()), now)?;
        let data = crate::accounts::encrypted_snapshot(paths, s.db, &s.password)?;
        block_on(s.storage.save_backup(paths, &name, &data))?;
        let saved = Saved {
            name,
            created: now.as_second(),
        };
        checks::write(s.db, &saved_key(&s.target, "full"), &saved)?;
        Ok(1)
    })
}

pub fn snapshots(paths: &Paths, services: Services, id: Option<&str>) -> Result<Vec<String>> {
    with_sync(paths, services, id, |s, _| {
        block_on(s.storage.list_settings_backups())
    })
}

pub fn delete_snapshot(
    paths: &Paths,
    services: Services,
    id: Option<&str>,
    name: &str,
) -> Result<()> {
    with_sync(paths, services, id, |s, _| {
        block_on(s.storage.delete_settings_backup(name))?;
        forget(s.db, &s.target, name)
    })
}

pub struct Review {
    pub detail: String,
    target: String,
    import: crate::accounts::PreparedImport,
}

pub fn preview(paths: &Paths, services: Services, id: Option<&str>, name: &str) -> Result<Review> {
    with_sync(paths, services, id, |s, _| {
        let data = block_on(s.storage.settings_backup(name))?;
        let import = crate::accounts::review_setup(paths, &data, &s.password)?;
        Ok(Review {
            detail: import.summary(),
            target: s.target.clone(),
            import,
        })
    })
}

pub fn restore(paths: &Paths, services: Services, id: Option<&str>, review: Review) -> Result<()> {
    with_sync(paths, services, id, |s, _| {
        ensure!(
            review.target == s.target,
            "Sync setup changed. Review the backup again."
        );
        review.import.install(paths, true)?;
        Ok(())
    })
}
