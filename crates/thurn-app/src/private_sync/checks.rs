//! Small, rebuildable hints. Only the encrypted batches are authoritative.
use super::*;
use crate::store::sha_hex;
pub(super) const DAY: i64 = 86_400;

pub(super) fn read<T: serde::de::DeserializeOwned + Default>(db: &Store, key: &str) -> Result<T> {
    Ok(db
        .state("", key)?
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default())
}
pub(super) fn write(db: &Store, key: &str, value: &impl Serialize) -> Result<()> {
    db.set_state("", key, Some(&serde_json::to_string(value)?))
}
pub(super) fn expired(now: i64, last: i64, interval: i64) -> bool {
    last == 0 || !(0..interval).contains(&now.saturating_sub(last))
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Check {
    pub local: String,
    pub remote: String,
    pub full: i64,
    pub last: i64,
    pub quick: bool,
    pub pending: bool,
    pub waiting: bool,
    pub records: usize,
    pub bytes: usize,
    pub received: usize,
    pub sent: usize,
    pub objects: usize,
    pub checkpoint: i64,
    pub retired: usize,
}
impl Check {
    pub fn key(target: &str, area: &str) -> String {
        format!("{ENROLLMENT}.{target}.{area}.check")
    }
}

type Versions = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Index {
    pub device: String,
    tag: Option<String>,
    peers: BTreeMap<String, Versions>,
    pub(super) own: Versions,
    pub(super) directory: String,
    pub(super) directory_pending: bool,
    pub pending: bool,
}
impl Default for Index {
    fn default() -> Self {
        Self {
            device: Uuid::new_v4().to_string(),
            tag: None,
            peers: Default::default(),
            own: Default::default(),
            directory: String::new(),
            directory_pending: false,
            pending: false,
        }
    }
}
impl Index {
    fn key(target: &str) -> String {
        format!("{ENROLLMENT}.{target}.index")
    }
    pub fn save(&self, s: &Sync<'_>) -> Result<()> {
        write(s.db, &Self::key(&s.target), self)
    }
    pub fn dirty(&mut self, s: &Sync<'_>, area: &str) -> Result<()> {
        self.pending = true;
        self.own.insert(area.into(), Uuid::new_v4().to_string());
        self.save(s)
    }
    pub async fn publish(&mut self, s: &mut Sync<'_>) -> Result<()> {
        if self.pending || self.directory_pending {
            // Account labels and portable scopes appear only inside encrypted ciphertext.
            s.storage
                .publish_manifest(
                    s.paths,
                    self.device.parse()?,
                    &serde_json::to_vec(&self.own)?,
                    self.pending,
                )
                .await?;
            self.pending = false;
            self.directory_pending = false;
            self.save(s)?;
        }
        Ok(())
    }
    pub async fn probe(s: &Sync<'_>, force: bool) -> Result<(Self, bool)> {
        let mut index: Self = read(s.db, &Self::key(&s.target))?;
        // A missing or malformed hint must never prevent reading the actual log.
        let fallback = index.refresh(s, force).await.is_err();
        if fallback {
            log::warn!("Sync change marker unavailable, checking full history");
        }
        Ok((index, fallback))
    }
    async fn refresh(&mut self, s: &Sync<'_>, force: bool) -> Result<()> {
        let tag = s.storage.sync_validator(self.tag.as_deref()).await?;
        if force || tag != self.tag {
            let mut peers = BTreeMap::new();
            for (id, data) in s.storage.sync_manifests().await? {
                if id != self.device {
                    let mut version: Versions = serde_json::from_slice(&data)?;
                    version.remove(mapping::DIRECTORY);
                    peers.insert(id, version);
                }
            }
            self.peers = peers;
            self.tag = tag;
            self.save(s)?;
        }
        Ok(())
    }
    pub fn fingerprint(&self, area: &str) -> Result<String> {
        let versions: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(id, v)| v.get(area).map(|n| (id, n)))
            .collect();
        Ok(sha_hex(&serde_json::to_vec(&versions)?))
    }
}

/// Capture before reading. A concurrent edit during the pass must invalidate
/// the next check even if it arrives while a network operation is in flight.
pub(super) fn stamp(s: &Sync<'_>, area: &str) -> Result<String> {
    let clocks = s.db.private_revisions()?;
    let revision = |k: &str| clocks.get(k).copied().unwrap_or_default();
    let mut key = match area {
        "tasks" | "links" | "local-tasks" => format!(
            "{}:{}:{}",
            revision("tasks"),
            revision("collections"),
            s.local_tasks
        ),
        "calendar" | "visibility" => revision("collections").to_string(),
        _ => revision(area).to_string(),
    };
    if area == "tasks" {
        key.push_str(":portable-views");
    }
    if !matches!(area, "contacts" | "mail" | "local-tasks") {
        let meta = std::fs::metadata(&s.paths.config_file)?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())
        };
        #[cfg(not(unix))]
        let identity = meta.created().ok();
        key.push_str(&format!(
            "|{identity:?}:{}:{:?}",
            meta.len(),
            meta.modified()?
        ));
    }
    Ok(key)
}

pub(super) fn file_part(key: &str) -> Option<&str> {
    key.split_once('|').map(|v| v.1)
}

pub(super) fn summary(db: &Store, entry: &Enrollment, areas: &[&str]) -> Result<String> {
    let mut total = Check::default();
    let mut quick = 0;
    let mut waiting = 0;
    for area in areas {
        let check: Check = read(db, &Check::key(&entry.target, area))?;
        total.last = total.last.max(check.last);
        total.bytes += check.bytes;
        total.records += check.records;
        total.sent += check.sent;
        total.received += check.received;
        quick += usize::from(check.quick);
        waiting += usize::from(check.waiting || check.pending);
        total.retired += check.retired;
    }
    if total.last == 0 {
        return Ok("Waiting for the first sync.".into());
    }
    let mut details = vec![
        format!("Last check {}", date(total.last)?),
        format!("{} records ({})", total.records, size(total.bytes as u64)),
        format!("{} batches sent, {} received", total.sent, total.received),
    ];
    if quick > 0 {
        details.push(format!("{quick} unchanged areas skipped"));
    }
    if total.retired > 0 {
        details.push(format!("{} batches retired", total.retired));
    }
    details.push(match waiting {
        0 => "Nothing pending".into(),
        1 => "1 area pending".into(),
        _ => format!("{waiting} areas pending"),
    });
    Ok(details.join(" · "))
}

pub(super) fn size(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KiB", n as f64 / 1024.)
    } else {
        format!("{:.1} MiB", n as f64 / 1048576.)
    }
}
pub(super) fn date(t: i64) -> Result<String> {
    Ok(jiff::Timestamp::from_second(t)?
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%b %-d, %Y at %H:%M:%S %Z")
        .to_string())
}
