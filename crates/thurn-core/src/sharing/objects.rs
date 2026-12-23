//! Inventory lives in the bucket. Snapshots of the inventory are advisory:
//! recheck the exact source before changing it. Never resurrect a retired public key.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use futures::{Stream, StreamExt, TryStreamExt};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Private,
    Active,
    Expired,
    Revoked,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub(super) key: String,
    pub(super) destination: String,
    pub(super) id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub uploaded: Option<i64>,
    pub shared: i64,
    pub expires: i64,
    etag: String,
}
fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}
impl Object {
    pub fn state(&self) -> State {
        if self.key.ends_with("/stored") {
            State::Private
        } else if self.expires == 0 {
            State::Revoked
        } else if self.expires <= now() {
            State::Expired
        } else {
            State::Active
        }
    }
    pub fn status(&self) -> String {
        match self.state() {
            State::Private => "Private".into(),
            State::Revoked => "Revoked".into(),
            State::Expired => "Expired".into(),
            State::Active => format!("Expires {}", date(self.expires)),
        }
    }
    pub fn uploaded_date(&self) -> String {
        self.uploaded
            .map(date)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "—".into())
    }
    pub fn shared_date(&self) -> String {
        date(self.shared)
    }
    pub fn expiry_date(&self) -> String {
        if self.expires == 0 {
            "—".into()
        } else {
            date(self.expires)
        }
    }
    fn placed(mut self, s: &Settings, days: Option<u32>) -> Result<Self> {
        let token = if let Some(n) = days {
            ensure!((1..=7).contains(&n), "Choose a link lifetime of 1–7 days");
            self.shared = now();
            self.expires = self.shared + i64::from(n) * 86400;
            crate::compose::random_hex(16)?
        } else if self.shared == 0 {
            self.shared = now();
            "stored".to_owned()
        } else {
            self.expires = 0;
            "private".to_owned()
        };
        self.key = format!("{}{}/{token}", s.namespace(), self.id);
        Ok(self)
    }
    pub(super) fn uploaded(s: &Settings, p: &Pending, days: Option<u32>) -> Result<Self> {
        Self {
            key: String::new(),
            destination: s.target(),
            id: p.info.id.clone(),
            name: p.name().into(),
            size: p.size(),
            sha256: p.info.sha256.clone(),
            uploaded: Some(now()),
            shared: 0,
            expires: 0,
            etag: String::new(),
        }
        .placed(s, days)
    }
    fn metadata(&self) -> BTreeMap<&'static str, String> {
        let name = &self.name;
        let fallback: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_graphic() && !matches!(c, '"' | '\\' | '%') || c == ' ' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let disposition = format!(
            "attachment; filename=\"{fallback}\"; filename*=UTF-8''{}",
            s3::encode(name)
        );
        let mut fields = BTreeMap::from([
            ("content-disposition", disposition),
            ("cache-control", "private, no-store".into()),
            ("content-type", "application/octet-stream".into()),
            ("x-amz-meta-thurn-name", URL_SAFE_NO_PAD.encode(name)),
            ("x-amz-meta-thurn-sha256", self.sha256.clone()),
            ("x-amz-meta-thurn-shared", self.shared.to_string()),
            ("x-amz-meta-thurn-expires", self.expires.to_string()),
        ]);
        if let Some(uploaded) = self.uploaded {
            fields.insert("x-amz-meta-thurn-uploaded", uploaded.to_string());
        }
        fields
    }
}
pub(super) fn date(t: i64) -> String {
    jiff::Timestamp::from_second(t)
        .map(|v| {
            v.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%b %d, %Y %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// Raw bucket operations. Share rules stay in `Storage`.
// `pub` only because `Storage` is. Private module keeps trait inside `sharing`.
pub trait ObjectStore: Send + Sync {
    /// `size` only spares metadata reads. Callers still compare real size.
    fn list(
        &self,
        prefix: &str,
        size: Option<u64>,
        probe: bool,
    ) -> impl Future<Output = Result<BTreeSet<String>>> + Send;
    /// Response headers, lowercase names.
    fn head(&self, key: &str) -> impl Future<Output = Result<BTreeMap<String, String>>> + Send;
    /// True only when storage reports no such object.
    fn missing(&self, key: &str) -> impl Future<Output = Result<bool>> + Send;
    /// Declared length and body chunks.
    fn get(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<(Option<u64>, impl Stream<Item = Result<Bytes>> + Send)>> + Send;
    fn put(
        &mut self,
        key: &str,
        file: tokio::fs::File,
        size: u64,
        sha256: &str,
        fields: BTreeMap<&'static str, String>,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Copy only while source still has `etag`.
    fn copy(
        &self,
        from: &str,
        etag: &str,
        to: &str,
        fields: BTreeMap<&'static str, String>,
    ) -> impl Future<Output = Result<()>> + Send;
    fn delete(&self, key: &str) -> impl Future<Output = Result<()>> + Send;
    fn signed_get(&self, key: &str, date: &str, seconds: u32) -> String;
}

pub struct Storage<R = s3::S3> {
    pub(super) s: Settings,
    pub(super) remote: R,
}
fn parts(s: &Settings, key: &str) -> Option<(String, bool)> {
    let (id, token) = key.strip_prefix(&s.namespace())?.split_once('/')?;
    let private = matches!(token, "stored" | "private");
    (hex(id, 32) && (hex(token, 32) || private)).then(|| (id.into(), private))
}
impl Storage {
    pub(super) fn new(s: Settings, secret: zeroize::Zeroizing<String>) -> Result<Self> {
        Ok(Self {
            remote: s3::S3::new(s.clone(), secret)?,
            s,
        })
    }
    pub fn connect(paths: &Paths, id: &str) -> Result<Self> {
        let a = Accounts::load(paths)?;
        a.find(id)?.open(paths)
    }
}
impl<R: ObjectStore> Storage<R> {
    pub(super) fn link(&self, obj: &Object) -> Result<String> {
        ensure!(
            !self.s.read_only && obj.state() == State::Active,
            "This file has no active link"
        );
        let t = jiff::Timestamp::from_second(obj.shared)?;
        Ok(self.remote.signed_get(
            &obj.key,
            &s3::timestamp(t),
            (obj.expires - obj.shared) as u32,
        ))
    }
    async fn list_keys(
        &self,
        id: Option<&str>,
        size: Option<u64>,
        probe: bool,
    ) -> Result<Vec<String>> {
        let mut prefix = self.s.namespace();
        if let Some(id) = id {
            ensure!(hex(id, 32), "Invalid file ID");
            prefix.push_str(id);
            prefix.push('/');
        }
        let mut keys = self.remote.list(&prefix, size, probe).await?;
        keys.retain(|key| key.starts_with(&prefix) && parts(&self.s, key).is_some());
        Ok(keys.into_iter().collect())
    }
    pub async fn test(&self) -> Result<()> {
        self.list_keys(None, None, true).await.map(|_| ())
    }
    async fn head(&self, key: &str) -> Result<Object> {
        let (id, private) = parts(&self.s, key).context("Invalid object path")?;
        let r = self.remote.head(key).await?;
        let get = |field: &str| {
            r.get(field)
                .map(String::as_str)
                .context("Missing file metadata")
        };
        let meta = |k: &str| {
            get(&format!("x-amz-meta-thurn-{k}"))
                .or_else(|_| get(&format!("x-goog-meta-thurn-{k}")))
        };
        let name = String::from_utf8(URL_SAFE_NO_PAD.decode(meta("name")?)?)?;
        let obj = Object {
            key: key.into(),
            destination: self.s.target(),
            id,
            name,
            size: get("content-length")?.parse()?,
            sha256: meta("sha256")?.into(),
            // Older objects only recorded the latest share time. For a
            // never-shared private upload that is also its creation time.
            uploaded: meta("uploaded")
                .ok()
                .and_then(|v| v.parse().ok())
                .or_else(|| {
                    key.ends_with("/stored")
                        .then(|| meta("shared").ok()?.parse().ok())
                        .flatten()
                }),
            shared: meta("shared")?.parse()?,
            expires: meta("expires")?.parse()?,
            etag: get("etag")?.into(),
        };
        ensure!(
            obj.size <= LIMIT
                && hex(&obj.sha256, 64)
                && crate::attachments::safe_name(&obj.name) == obj.name
                && obj.shared > 0
                && obj.shared <= now() + 86400
                && if private {
                    obj.expires == 0
                } else {
                    obj.expires > obj.shared && obj.expires - obj.shared <= 604800
                },
            "Invalid shared file metadata"
        );
        Ok(obj)
    }
    /// Search only this account's namespace. A fresh laptop needs no local index.
    pub async fn matching(&self, p: &Pending) -> Result<Option<Object>> {
        let keys = self.list_keys(None, Some(p.size()), false).await?;
        let mut matches = futures::stream::iter(keys)
            .map(|key| async move { self.head(&key).await })
            .buffered(6);
        let mut other = None;
        while let Some(obj) = matches.try_next().await? {
            if obj.sha256 == p.info.sha256 && obj.size == p.size() {
                if obj.name == p.name() {
                    return Ok(Some(obj));
                }
                other = Some(obj);
            }
        }
        Ok(other)
    }

    /// Uploading privately never rotates an existing share or extends its life.
    pub async fn upload_private(&mut self, paths: &Paths, file: &Path) -> Result<(Object, bool)> {
        ensure!(!self.s.read_only, "Storage account is read-only");
        let p = Pending::snapshot(paths, &self.s, file)?;
        if let Some(found) = self.matching(&p).await? {
            ensure!(
                self.current(&found.id).await? == found,
                "Stored file changed. Refresh first."
            );
            return Ok((found, false));
        }
        let obj = Object::uploaded(&self.s, &p, None)?;
        self.put(&p, &obj).await?;
        let checked = self.current(&obj.id).await?;
        ensure!(
            checked.state() == State::Private
                && checked.name == obj.name
                && checked.size == obj.size
                && checked.sha256 == obj.sha256,
            "Private upload could not be verified. Refresh Stored Files."
        );
        Ok((checked, true))
    }
    pub(super) async fn put(&mut self, p: &Pending, obj: &Object) -> Result<()> {
        ensure!(!self.s.read_only, "Storage is read-only");
        let file = tokio::fs::File::open(p.path())
            .await
            .context("Shared file missing. Attach it again.")?;
        let meta = file.metadata().await?;
        ensure!(
            meta.is_file() && meta.len() == obj.size,
            "Shared file changed. Attach it again."
        );
        self.remote
            .put(&obj.key, file, meta.len(), &obj.sha256, obj.metadata())
            .await
    }
    pub async fn inventory(&self) -> Result<Vec<Object>> {
        let keys = self.list_keys(None, None, false).await?;
        let mut list: Vec<_> = futures::stream::iter(keys)
            .map(|key| async move { self.head(&key).await })
            .buffer_unordered(6)
            .try_collect()
            .await?;
        list.sort_by_key(|o| std::cmp::Reverse(o.shared));
        Ok(list)
    }
    pub(super) async fn current(&self, id: &str) -> Result<Object> {
        self.lookup(id)
            .await?
            .context("File deleted or unavailable")
    }
    pub(super) async fn lookup(&self, id: &str) -> Result<Option<Object>> {
        let keys = self.list_keys(Some(id), None, false).await?;
        if keys.is_empty() {
            return Ok(None);
        }
        ensure!(
            keys.len() == 1,
            "Multiple copies found. Review them in Stored Files."
        );
        self.head(&keys[0]).await.map(Some)
    }
    async fn remove_key(&self, key: &str) -> Result<()> {
        ensure!(
            !self.s.read_only && parts(&self.s, key).is_some(),
            "Cannot delete this object"
        );
        self.remote.delete(key).await?;
        ensure!(
            self.remote.missing(key).await?,
            "Could not confirm removal. Check storage."
        );
        Ok(())
    }
    pub async fn delete(&self, obj: &Object) -> Result<()> {
        ensure!(!self.s.read_only, "Storage account is read-only");
        ensure!(
            self.head(&obj.key).await? == *obj,
            "File changed. Refresh first."
        );
        self.remove_key(&obj.key).await
    }
    /// Copy, verify, retire the previous key, then sign. Never publish the new
    /// link on an ambiguous outcome. An interrupted copy remains discoverable.
    pub async fn rotate(&self, old: &Object, days: Option<u32>) -> Result<Object> {
        ensure!(!self.s.read_only, "Storage account is read-only");
        ensure!(
            days.is_some() || old.expires != 0,
            "This file has no link to revoke"
        );
        ensure!(
            self.current(&old.id).await? == *old,
            "File changed. Refresh first."
        );
        let target = old.clone().placed(&self.s, days)?;
        self.remote
            .copy(&old.key, &old.etag, &target.key, target.metadata())
            .await?;
        let copied = self.head(&target.key).await?;
        ensure!(
            copied.size == target.size
                && copied.name == target.name
                && copied.sha256 == target.sha256
                && copied.expires == target.expires
                && copied.shared == target.shared,
            "Copy verification failed. Original retained."
        );
        self.delete(old).await.context(
            "Copy created but prior link removal was not confirmed. Refresh before retrying.",
        )?;
        ensure!(
            self.current(&old.id).await? == copied,
            "Concurrent change. Refresh before sharing."
        );
        Ok(copied)
    }
    pub async fn renew(&self, obj: &Object, days: u32) -> Result<String> {
        self.link(&self.rotate(obj, Some(days)).await?)
    }
    pub async fn copy_link(&self, obj: &Object) -> Result<String> {
        ensure!(
            self.current(&obj.id).await? == *obj,
            "File changed. Refresh first."
        );
        self.link(obj)
    }
    pub async fn save(
        &self,
        obj: &Object,
        paths: &Paths,
        cfg: &crate::config::Config,
        dest: &Path,
    ) -> Result<Option<&'static str>> {
        ensure!(
            self.head(&obj.key).await? == *obj,
            "File changed. Refresh first."
        );
        let (length, body) = self.remote.get(&obj.key).await?;
        save_response(length, body, obj.size, &obj.sha256, paths, cfg, dest).await
    }
}
