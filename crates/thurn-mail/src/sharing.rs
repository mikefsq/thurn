//! Linked attachments. A private local snapshot remains local through Undo Send.
//! Only the actual submission signs links. No bearer URL or file path in drafts.
mod accounts;
mod backup;
pub use backup::settings_backup_filename;
pub use accounts::{Accounts, Mode, Rule, RuleChange, StoragePolicy};
mod objects;
use thurn_net::s3::{self, ObjectStore};
pub use objects::{Object, State, Storage};

use crate::{
    Paths,
    compose::Draft,
    platform::{filesystem, permissions},
    store::{hash_string, sha_hex},
};
use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use thurn_render::browser::escape;

const LIMIT: u64 = 5_000_000_000;
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub read_only: bool,
    /// Include the checksum in the recipient-facing shared-file block.
    pub include_sha256: bool,
    /// Saved preference; task database synchronization is not implemented yet.
    pub tasks_database: bool,
    /// None preserves legacy per-mail-account rules until the sharing controls are edited.
    pub sharing: Option<StoragePolicy>,
    pub enabled: bool,
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub threshold_mb: u32,
    pub days: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: String::new(),
            prefix: String::new(),
            read_only: false,
            include_sha256: true,
            tasks_database: false,
            sharing: None,
            enabled: false,
            endpoint: "https://s3.us-east-1.amazonaws.com".into(),
            region: "us-east-1".into(),
            bucket: String::new(),
            access_key: String::new(),
            threshold_mb: 20,
            days: 7,
        }
    }
}
impl Settings {
    fn origin(&self) -> &str {
        self.endpoint.trim_end_matches('/')
    }
    fn prefix(&self) -> String {
        format!("{}/{}/{}", self.origin(), self.bucket, self.namespace())
    }
    fn remote(&self) -> s3::Bucket {
        s3::Bucket {
            origin: self.origin().to_owned(),
            region: self.region.clone(),
            name: self.bucket.clone(),
            access_key: self.access_key.clone(),
        }
    }
    pub fn file(paths: &Paths) -> PathBuf {
        paths.data_dir.join("file-sharing.json")
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.prefix.len() <= 256
                && (self.prefix.is_empty()
                    || self
                        .prefix
                        .split('/')
                        .all(|part| !matches!(part, "" | "." | "..")
                            && part
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b)))),
            "Use folder names containing letters, digits, dashes, underscores or dots"
        );
        let u = Url::parse(&self.endpoint).context("Enter an HTTPS storage endpoint")?;
        ensure!(
            (u.scheme() == "https"
                || thurn_auth::secrets::isolated() && u.host_str() == Some("127.0.0.1") && u.scheme() == "http")
                && u.host_str().is_some()
                && u.origin().ascii_serialization() == self.origin()
                && u.path() == "/"
                && u.query().is_none()
                && u.fragment().is_none(),
            "Use a lowercase HTTPS endpoint without credentials or a bucket path"
        );
        ensure!(
            (3..=63).contains(&self.bucket.len())
                && self
                    .bucket
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
                && !self.bucket.contains(".."),
            "Enter a bucket name without a path"
        );
        ensure!(
            !self.region.is_empty()
                && self
                    .region
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "Enter the signing region"
        );
        ensure!(
            !self.access_key.is_empty()
                && self
                    .access_key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "Enter the access key ID"
        );
        ensure!(
            (1..=7).contains(&self.days) && (1..=5000).contains(&self.threshold_mb),
            "Choose 1–7 days and 1–5000 MB"
        );
        Ok(())
    }
    // Bind credentials to the exact destination. Editing the endpoint on disk must
    // never make an existing secret usable at another server.
    pub fn key(&self, paths: &Paths) -> String {
        sha_hex(
            format!(
                "{:?}\n{}\n{}\n{}",
                paths.data_dir,
                self.prefix(),
                self.region,
                self.access_key
            )
            .as_bytes(),
        )
    }
    pub fn secret(&self, paths: &Paths) -> Result<zeroize::Zeroizing<String>> {
        ensure!(self.enabled, "File sharing is disabled. Check Settings.");
        self.validate()?;
        let secret = crate::secrets::lookup("sharing", &self.key(paths))?
            .filter(|s| !s.is_empty())
            .context("Enter the secret key in Settings under File Storage.")?;
        Ok(zeroize::Zeroizing::new(secret))
    }
    pub fn namespace(&self) -> String {
        if self.prefix.is_empty() {
            "thurn/files/".into()
        } else {
            format!("{}/thurn/files/", self.prefix)
        }
    }
    pub fn target(&self) -> String {
        self.prefix()
    }
    pub fn can_keep_secret(&self, endpoint: &str, region: &str, access_key: &str) -> bool {
        !self.access_key.is_empty()
            && self.origin() == endpoint.trim().trim_end_matches('/')
            && self.region == region.trim()
            && self.access_key == access_key.trim()
    }
    pub fn open(&self, paths: &Paths) -> Result<Storage> {
        Storage::new(self.clone(), self.secret(paths)?)
    }
    /// Test the edited fields against the account's saved key without saving.
    pub fn check(&self, paths: &Paths, key: &str) -> Result<Storage> {
        self.validate()?;
        let secret = Accounts::load(paths)?.edit_secret(paths, self, key)?;
        Storage::new(self.clone(), secret)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Info {
    id: String,
    name: String,
    size: u64,
    sha256: String,
    destination: String,
    days: u32,
    #[serde(default)]
    storage: String,
    #[serde(default)]
    remote: Option<String>,
    #[serde(default)]
    expires: i64,
    #[serde(default)]
    renew: bool,
    #[serde(default)]
    inline: bool,
}
#[derive(Clone, Debug)]
pub struct Pending {
    info: Info,
    file: PathBuf,
    _temporary: Option<Arc<tempfile::TempPath>>,
    original: Option<PathBuf>,
    root: PathBuf,
}

fn staging(paths: &Paths) -> PathBuf {
    paths.data_dir.join("shared-drafts")
}

impl Pending {
    pub fn stored(paths: &Paths, s: &Settings, obj: &Object) -> Result<Self> {
        ensure!(
            s.enabled && !s.read_only && obj.destination == s.target(),
            "Check the selected storage account"
        );
        Ok(Self {
            info: Info {
                id: obj.id.clone(),
                name: obj.name.clone(),
                size: obj.size,
                sha256: obj.sha256.clone(),
                destination: s.key(paths),
                days: s.days,
                storage: s.id.clone(),
                remote: Some(obj.key.clone()),
                expires: obj.expires,
                renew: false,
                inline: false,
            },
            file: PathBuf::new(),
            original: None,
            _temporary: None,
            root: staging(paths),
        })
    }
    /// Only an advisory read during compose. Offline drafts keep private snapshots
    /// and submission repeats the check before committing to a destination.
    pub async fn prepare(
        paths: &Paths,
        s: &Settings,
        files: &[PathBuf],
    ) -> Result<(Vec<Self>, Vec<String>)> {
        let mut pending = files
            .iter()
            .map(|file| Self::snapshot(paths, s, file))
            .collect::<Result<Vec<_>>>()?;
        let mut notices = Vec::new();
        if let Ok(storage) = s.open(paths) {
            let lookup = async {
                for p in &mut pending {
                    let Ok(found) = storage.matching(p).await else {
                        break;
                    };
                    if let Some(obj) = found {
                        let Ok(mut stored) = Self::stored(paths, s, &obj) else {
                            break;
                        };
                        if obj.name != p.name() {
                            notices.push(format!(
                                "“{}” will use the stored filename “{}”.",
                                p.name(),
                                obj.name
                            ))
                        }
                        if obj.state() == State::Revoked {
                            notices.push(format!(
                                "Sending will create a new link for revoked file “{}”.",
                                obj.name
                            ))
                        }
                        stored.original = p.original.take();
                        *p = stored;
                    }
                }
            };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), lookup).await;
        }
        Ok((pending, notices))
    }
    pub fn same_file(&self, other: &Self) -> bool {
        self.info.destination == other.info.destination && self.info.sha256 == other.info.sha256
    }
    /// Only the local manifest associates a draft line with a staged file.
    /// Text copied from another email can never trigger a share on its own.
    pub fn draft_block(&self) -> String {
        format!(
            "Shared file: {} ({} bytes) · SHA-256 {}… · Link added on send",
            self.name(),
            self.size(),
            &self.info.sha256[..12]
        )
    }
    pub fn place_inline(&mut self) -> bool {
        !std::mem::replace(&mut self.info.inline, true)
    }
    pub(crate) fn check_placement(&self, draft: &Draft) -> Result<()> {
        if self.info.inline {
            let block = self.draft_block();
            ensure!(
                draft.body.matches(&block).count() == 1
                    && draft.body.lines().any(|line| line == block)
                    && draft.html.as_ref().is_none_or(|html| {
                        let escaped = escape(&block);
                        html.matches(&escaped).count() == 1
                            && html.contains(&format!("<div>{escaped}</div>"))
                    }),
                "Keep the shared file on its own line. Remove and reinsert “{}” if needed.",
                self.name()
            );
        }
        Ok(())
    }
    pub fn active(&self) -> bool {
        self.info.expires > jiff::Timestamp::now().as_second()
    }
    pub fn renew(&self) -> bool {
        self.info.renew
    }
    pub fn set_renew(&mut self, renew: bool) {
        self.info.renew = renew && self.active()
    }
    pub fn link_label(&self) -> String {
        let remaining = self.info.expires - jiff::Timestamp::now().as_second();
        if remaining > 0 && !self.renew() {
            let (amount, unit) = if remaining >= 86400 {
                (remaining / 86400, "day")
            } else if remaining >= 3600 {
                (remaining / 3600, "hour")
            } else {
                ((remaining + 59) / 60, "minute")
            };
            format!(
                "Link · expires in {amount} {unit}{}",
                if amount == 1 { "" } else { "s" }
            )
        } else {
            let days = self.days();
            format!("New link · {days} day{}", if days == 1 { "" } else { "s" })
        }
    }
    pub fn expiry_date(&self) -> Option<String> {
        self.active().then(|| objects::date(self.info.expires))
    }
    pub fn storage(&self) -> &str {
        &self.info.storage
    }
    pub fn is_remote(&self) -> bool {
        self.info.remote.is_some()
    }
    pub fn change_storage(&mut self, paths: &Paths, s: &Settings) -> Result<()> {
        ensure!(
            !self.is_remote() || (self.storage() == s.id && self.info.destination == s.key(paths)),
            "A previously shared file cannot move to a different storage account. Save it and attach it again."
        );
        ensure!(!s.read_only, "Storage account is read-only");
        if self.info.storage != s.id {
            self.info.id = crate::compose::random_hex(16)?;
        }
        self.info.storage = s.id.clone();
        self.info.destination = s.key(paths);
        self.info.days = s.days;
        Ok(())
    }
    pub fn original(&self) -> Option<&Path> {
        self.original.as_deref()
    }
    pub fn name(&self) -> &str {
        &self.info.name
    }
    pub fn size(&self) -> u64 {
        self.info.size
    }
    pub fn days(&self) -> u32 {
        self.info.days
    }
    fn path(&self) -> &Path {
        &self.file
    }
    pub fn snapshot(paths: &Paths, s: &Settings, path: &Path) -> Result<Self> {
        ensure!(s.enabled, "File sharing is disabled");
        s.validate()?;
        let mut from = fs::File::open(path)?;
        let meta = from.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= LIMIT,
            "Choose a regular file up to 5 GB"
        );
        let dir = staging(paths);
        permissions::private_dir().recursive(true).create(&dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        let mut hash = Sha256::new();
        let mut buf = vec![0; 128 * 1024];
        let mut size = 0;
        loop {
            let n = from.read(&mut buf)?;
            if n == 0 {
                break;
            }
            size += n as u64;
            ensure!(size <= meta.len(), "File changed during attachment");
            tmp.write_all(&buf[..n])?;
            hash.update(&buf[..n]);
        }
        ensure!(
            size == meta.len() && meta.modified().ok() == from.metadata()?.modified().ok(),
            "File changed during attachment"
        );
        tmp.as_file().sync_all()?;
        let name =
            crate::attachments::safe_name(&path.file_name().unwrap_or_default().to_string_lossy());
        let info = Info {
            id: crate::compose::random_hex(16)?,
            name,
            size,
            sha256: hash_string(&hash.finalize()),
            destination: s.key(paths),
            days: s.days,
            storage: s.id.clone(),
            remote: None,
            expires: 0,
            renew: false,
            inline: false,
        };
        Ok(Self {
            info,
            file: tmp.path().to_owned(),
            root: dir,
            original: Some(path.to_owned()),
            _temporary: Some(Arc::new(tmp.into_temp_path())),
        })
    }
}

// The only references exported to Drafts are missing attachment names.
// A local manifest keyed by the exact saved MIME binds each snapshot to that
// draft. A different draft or another device must explicitly reattach.
fn saved(dir: &Path, account: &str, digest: &str) -> PathBuf {
    dir.join(sha_hex(format!("{account}\n{digest}").as_bytes()))
}
pub(crate) fn preserve(d: &Draft, raw: &[u8]) -> Result<()> {
    let Some(first) = d.shared.first() else {
        return Ok(());
    };
    let dir = &first.root;
    permissions::private_dir().recursive(true).create(dir)?;
    let stage = tempfile::tempdir_in(dir)?;
    let mut entries = Vec::new();
    for (i, p) in d.shared.iter().enumerate() {
        let out = stage.path().join(i.to_string());
        if !p.is_remote() && fs::hard_link(p.path(), &out).is_err() {
            fs::copy(p.path(), &out)?;
            fs::File::open(out)?.sync_all()?;
        }
        entries.push(&p.info);
    }
    filesystem::replace_private(
        &stage.path().join("manifest"),
        &serde_json::to_vec(&entries)?,
    )?;
    filesystem::sync_dir(stage.path())?;
    fs::rename(stage.path(), saved(dir, &d.account, &sha_hex(raw)))?;
    filesystem::sync_dir(dir)?;
    Ok(())
}
pub(crate) fn restore(
    paths: &Paths,
    d: &mut Draft,
    source: &crate::compose::DraftSource,
) -> Result<()> {
    if d.unresolved.is_empty() {
        return Ok(());
    }
    let dir = saved(&staging(paths), &source.account, &source.digest);
    if !dir.try_exists()? {
        return Ok(());
    }
    let entries: Vec<Info> = serde_json::from_slice(&fs::read(dir.join("manifest"))?)?;
    let start = d
        .unresolved
        .len()
        .checked_sub(entries.len())
        .context("Shared draft has changed")?;
    let mut restored = Vec::new();
    for (i, info) in entries.into_iter().enumerate() {
        ensure!(
            d.unresolved[start + i] == Path::new(&info.name)
                && hex(&info.id, 32)
                && hex(&info.sha256, 64)
                && (1..=7).contains(&info.days),
            "Shared draft has changed"
        );
        let file = dir.join(i.to_string());
        if info.remote.is_none() && !file.is_file() {
            return Ok(());
        }
        restored.push(Pending {
            info,
            file,
            root: staging(paths),
            original: None,
            _temporary: None,
        });
    }
    d.shared = restored;
    d.unresolved.truncate(start);
    Ok(())
}
pub(crate) fn discard_staging(d: &Draft, raw: &[u8]) {
    if let Some(first) = d.shared.first() {
        let _ = fs::remove_dir_all(saved(&first.root, &d.account, &sha_hex(raw)));
    }
}
pub(crate) fn forget(paths: &Paths, source: &crate::compose::DraftSource) {
    let _ = fs::remove_dir_all(saved(&staging(paths), &source.account, &source.digest));
}

pub(crate) async fn build(paths: &Paths, d: &Draft) -> Result<crate::compose::Built> {
    if d.shared.is_empty() {
        return d.build();
    }
    d.check()?;
    ensure!(d.shared.len() <= 32, "Share up to 32 files per message");
    let accounts = Accounts::load(paths)?;
    let mut jobs = vec![];
    // Validate the entire batch before uploading or replacing any links.
    let mut seen = std::collections::HashSet::new();
    for p in &d.shared {
        ensure!(
            seen.insert((&p.info.destination, &p.info.sha256)),
            "Remove duplicate shared files before sending"
        );
        let s = accounts
            .sending(&d.account, (!p.storage().is_empty()).then_some(p.storage()))?
            .context("File sharing is disabled for this sender.")?;
        ensure!(
            s.key(paths) == p.info.destination && s.days == p.days(),
            "File sharing settings changed. Reattach the shared files."
        );
        let storage = s.open(paths)?;
        let existing = if p.is_remote() {
            storage.lookup(&p.info.id).await?
        } else if let Some(found) = storage.matching(p).await? {
            ensure!(
                found.name == p.name(),
                "Identical content is stored as “{}”. Select it in Share Stored File to use that name.",
                found.name
            );
            Some(storage.current(&found.id).await?)
        } else {
            None
        };
        if let Some(obj) = &existing {
            ensure!(
                obj.sha256 == p.info.sha256 && obj.name == p.name() && obj.size == p.size(),
                "Stored file changed"
            );
        }
        if let Some(key) = &p.info.remote {
            ensure!(
                existing.as_ref().is_some_and(|o| o.key == *key),
                "Shared file changed or was deleted. Select it again in Stored Files."
            );
        } else {
            ensure!(
                !existing
                    .as_ref()
                    .is_some_and(|o| o.state() == State::Revoked),
                "This file was revoked. Select it in Stored Files to confirm sharing again."
            );
        }
        jobs.push((storage, existing));
    }
    let mut outgoing = d.clone();
    for (p, (mut storage, existing)) in std::mem::take(&mut outgoing.shared).into_iter().zip(jobs) {
        let obj = if let Some(old) = existing {
            if old.state() == State::Active && !p.renew() {
                // Signing with the original creation time and duration reproduces
                // the same URL. No copy, deletion or extension of the expiry.
                old
            } else {
                storage.rotate(&old, Some(p.days())).await?
            }
        } else {
            let obj = Object::uploaded(&storage.s, &p, Some(p.days()))?;
            storage
                .put(&p, &obj)
                .await
                .context("Upload failed. Message not sent")?;
            obj
        };
        let url = storage.link(&obj)?;
        let expires = jiff::Timestamp::from_second(obj.expires)?.strftime("%Y-%m-%d %H:%M:%S UTC");
        let label = format!("Shared file: {} ({} bytes)", p.name(), p.size());
        let hash = if storage.s.include_sha256 { format!("SHA-256: {}", p.info.sha256) } else { String::new() };
        let mut text = format!("{label}\nDownload until {expires}\n{url}");
        if !hash.is_empty() { text.push('\n'); text.push_str(&hash); }
        if p.info.inline {
            outgoing.body = outgoing.body.replacen(&p.draft_block(), &text, 1);
        } else {
            outgoing.body.push_str(&format!("\n\n{text}\n"));
        }
        if let Some(html) = &mut outgoing.html {
            let rich = share_html(&label, &url, &expires.to_string(), &hash);
            if p.info.inline {
                let block = format!("<div>{}</div>", escape(&p.draft_block()));
                *html = html.replacen(&block, &rich, 1);
            } else {
                let at = html
                    .to_ascii_lowercase()
                    .rfind("</body>")
                    .unwrap_or(html.len());
                html.insert_str(at, &rich);
            }
        }
    }
    outgoing.build()
}
fn share_html(label: &str, url: &str, expires: &str, hash: &str) -> String {
    let checksum = if hash.is_empty() { String::new() }
        else { format!("<br><small style=\"overflow-wrap:anywhere\">{hash}</small>") };
    format!(
        "<p><strong>{}</strong><br><a href=\"{}\">Download until {expires}</a>{checksum}</p>",
        escape(label), escape(url)
    )
}

/// Preserve the surrounding formatting only if every old share can be removed
/// exactly. A rewritten or unfamiliar block falls back to the split plain text.
pub(crate) fn forward_html(mut html: String, links: &[Link]) -> Option<String> {
    for link in links {
        let label = format!("Shared file: {} ({} bytes)", link.name, link.size);
        let hash = format!("SHA-256: {}", link.sha256);
        let block = share_html(&label, link.url(), &link.expiry, &hash);
        if !html.contains(&block) {
            return None;
        }
        html = html.replace(&block, "");
    }
    (!html.contains("/thurn/files/") && !html.contains("X-Amz-Signature=")).then_some(html)
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Clone)]
pub struct Link {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    url: Url,
    id: String,
    storage: Option<String>,
    pub sent: bool,
    pub legacy: bool,
    pub expiry: String,
    downloadable: bool,
}
impl Link {
    pub fn host(&self) -> &str {
        self.url.host_str().unwrap()
    }
    fn parse(lines: &[&str], local: Option<&Accounts>, sent: bool) -> Option<Self> {
        let (name, size) = lines[0]
            .strip_prefix("Shared file: ")?
            .strip_suffix(" bytes)")?
            .rsplit_once(" (")?;
        let size = size.parse::<u64>().ok()?;
        lines[1].strip_prefix("Download until ")?;
        let hash = lines[3].strip_prefix("SHA-256: ")?;
        if size > LIMIT
            || !hex(hash, 64)
            || lines[2].len() > 4096
            || crate::attachments::safe_name(name) != name
        {
            return None;
        }
        let url = Url::parse(lines[2]).ok()?;
        let host = url.host_str()?;
        let tail = url.path().rsplit_once("/thurn/files/")?.1;
        let (id, share) = tail
            .split_once('/')
            .map_or((tail, None), |(id, share)| (id, Some(share)));
        let legacy = share.is_none();
        if share.is_some_and(|k| !hex(k, 32)) {
            return None;
        }
        let id = id.to_owned();
        if !hex(&id, 32)
            || url.as_str() != lines[2]
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || !url
                .query_pairs()
                .any(|(k, v)| k == "X-Amz-Signature" && hex(&v, 64))
        {
            return None;
        }
        let path = url.as_str().split_once('?')?.0;
        let configured = local.and_then(|a| {
            a.storage
                .iter()
                .find(|s| path == format!("{}{tail}", s.prefix()))
        });
        let downloadable = configured.is_some()
            || (url.scheme() == "https"
                && url.port().is_none()
                && (host == "storage.googleapis.com"
                    || host == "s3.amazonaws.com"
                    || host.starts_with("s3.")
                        && (host.ends_with(".amazonaws.com")
                            || host.ends_with(".backblazeb2.com"))));
        if !downloadable
            && !(sent && !legacy && url.scheme() == "https" && url.host_str().is_some())
        {
            return None;
        }
        Some(Self {
            name: name.into(),
            size,
            sha256: hash.to_ascii_lowercase(),
            url,
            id,
            storage: configured.filter(|_| sent).map(|s| s.id.clone()),
            sent,
            downloadable,
            legacy,
            expiry: lines[1]
                .strip_prefix("Download until ")?
                .chars()
                .take(32)
                .collect(),
        })
    }

    pub fn downloadable(&self) -> bool {
        self.downloadable
    }
    pub fn storage(&self) -> Option<&str> {
        self.storage.as_deref()
    }
    pub fn url(&self) -> &str {
        self.url.as_str()
    }
    pub fn status(&self, obj: &Object) -> String {
        if obj.state() != State::Revoked && !self.url.path().ends_with(&format!("/{}", obj.key)) {
            format!("Replaced · {}", obj.status())
        } else {
            obj.status()
        }
    }
    pub async fn resolve(&self, paths: &Paths) -> Result<(Storage, Object)> {
        ensure!(!self.legacy, "This older link can only be downloaded");
        let storage = Storage::connect(
            paths,
            self.storage().context("Storage account unavailable")?,
        )?;
        ensure!(
            self.url.as_str().starts_with(&storage.s.prefix()),
            "Storage destination changed"
        );
        let obj = storage.current(&self.id).await?;
        ensure!(
            obj.sha256 == self.sha256 && obj.name == self.name && obj.size == self.size,
            "Stored file does not match the email"
        );
        Ok((storage, obj))
    }
    pub async fn forward(&self, paths: &Paths, mail: &str) -> Result<(Pending, State)> {
        let (storage, obj) = self.resolve(paths).await?;
        let s = Accounts::load(paths)?
            .sending(mail, self.storage())?
            .context("File sharing is disabled for this sender")?;
        ensure!(
            storage.s.target() == s.target(),
            "Storage destination changed"
        );
        Ok((Pending::stored(paths, &s, &obj)?, obj.state()))
    }
    pub async fn save(
        &self,
        paths: &Paths,
        cfg: &crate::config::Config,
        dest: &Path,
    ) -> Result<Option<&'static str>> {
        ensure!(
            self.downloadable,
            "Configure the original storage account to download this file"
        );
        let mut url = self.url.clone();
        if let Some(id) = self.storage() {
            if !self.legacy {
                let (storage, obj) = self.resolve(paths).await?;
                return storage.save(&obj, paths, cfg, dest).await;
            }
            let a = Accounts::load(paths)?;
            let s = a.find(id)?;
            ensure!(
                url.as_str()
                    .starts_with(&format!("{}{}?", s.prefix(), self.id)),
                "Storage destination changed"
            );
            url = Url::parse(&s.remote().signed_get(
                &s.secret(paths)?,
                url.path(),
                &s3::timestamp(jiff::Timestamp::now()),
                600,
            ))?;
        }
        let r = s3::checked(
            s3::client(false)?
                .get(url)
                .send()
                .await
                .map_err(|e| e.without_url())?,
        )?;
        let (length, body) = s3::body(r);
        save_response(length, body, self.size, &self.sha256, paths, cfg, dest).await
    }
}
async fn save_response(
    length: Option<u64>,
    body: impl futures::Stream<Item = Result<bytes::Bytes>>,
    size: u64,
    sha256: &str,
    paths: &Paths,
    cfg: &crate::config::Config,
    dest: &Path,
) -> Result<Option<&'static str>> {
    ensure!(
        length.is_none_or(|n| n == size),
        "Shared file size does not match the email"
    );
    let tmp = filesystem::stage(dest, &[])?;
    let mut out = tokio::fs::File::from_std(tmp.reopen()?);
    let mut digest = Sha256::new();
    let mut len = 0;
    use futures::TryStreamExt;
    use tokio::io::AsyncWriteExt;
    let mut body = std::pin::pin!(body);
    while let Some(chunk) = body.try_next().await? {
        len += chunk.len() as u64;
        ensure!(len <= size, "Shared file exceeds the expected size");
        digest.update(&chunk);
        out.write_all(&chunk).await?;
    }
    ensure!(
        len == size && hash_string(&digest.finalize()) == sha256,
        "Shared file failed SHA-256 verification. The file was not saved."
    );
    out.flush().await?;
    out.sync_all().await?;
    drop(out);
    crate::filters::Filters::check_download(cfg, paths, tmp.path(), false)?;
    let warning = crate::platform::quarantine::mark_from_mail(tmp.path());
    tmp.persist(dest)?;
    Ok(warning)
}

/// Called by the desktop and terminal clients before requesting consent.
/// Listing and metadata checks only. Rotation waits until submission.
pub async fn prepare_forward(
    paths: &Paths,
    mail: &str,
    links: Vec<Link>,
) -> Result<(Vec<Pending>, String)> {
    let a = Accounts::load(paths)?;
    let mut files = vec![];
    let mut summary = vec![];
    for l in links {
        let (p, state) = l
            .forward(paths, mail)
            .await
            .with_context(|| l.name.clone())?;
        summary.push(format!(
            "{} · {} · {state:?} · {}",
            p.name(),
            a.find(p.storage())?.name,
            p.link_label()
        ));
        files.push(p);
    }
    Ok((files, summary.join("\n")))
}

/// Recognize only our complete plain-text blocks. No network or keyring reads.
pub fn links(text: &str, paths: &Paths, sent: bool) -> Vec<Link> {
    blocks(text, paths, sent)
        .into_iter()
        .map(|(_, link)| link)
        .collect()
}

fn blocks(text: &str, paths: &Paths, sent: bool) -> Vec<(usize, Link)> {
    if !text.contains("Shared file: ") {
        return vec![];
    }
    let local = Accounts::load(paths).ok();
    let mut result = vec![];
    let mut lines = text.lines().enumerate();
    while let Some((i, l)) = lines.next() {
        if l.starts_with("Shared file: ") {
            let mut rest = lines.clone();
            if let (Some((_, a)), Some((_, b)), Some((_, c))) =
                (rest.next(), rest.next(), rest.next())
                && let Some(link) = Link::parse(&[l, a, b, c], local.as_ref(), sent)
            {
                result.push((i, link));
                lines = rest;
                if result.len() == 32 {
                    break;
                }
            }
        }
    }
    result
}

// Remove only complete generated blocks. Quoted correspondence stays intact.
pub(crate) fn split_forward(text: &str, paths: &Paths) -> Option<(String, Vec<Link>)> {
    let mut blocks = blocks(text, paths, true).into_iter().peekable();
    blocks.peek()?;
    let mut lines = text.lines().enumerate();
    let mut body = String::new();
    let mut links = Vec::new();
    let mut ids = std::collections::HashSet::new();
    while let Some((i, line)) = lines.next() {
        if let Some((_, l)) = blocks.next_if(|(start, _)| *start == i) {
            lines.nth(2);
            if ids.insert((l.storage.clone(), l.id.clone())) {
                links.push(l)
            }
        } else {
            body.push_str(line);
            body.push('\n');
        }
    }
    Some((body, links))
}

#[cfg(any(test, feature = "test-support"))]
pub mod testing;
#[cfg(test)]
mod tests;
