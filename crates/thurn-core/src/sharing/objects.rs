//! Inventory lives in the bucket. Snapshots of the inventory are advisory:
//! recheck the exact source before changing it. Never resurrect a retired public key.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::{StreamExt, TryStreamExt};
use reqwest::{Method, Response};
use std::collections::BTreeSet;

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

pub struct Storage {
    pub(super) s: Settings,
    pub(super) secret: zeroize::Zeroizing<String>,
    pub(super) client: reqwest::Client,
}
async fn xml(mut r: Response) -> Result<String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(|e| e.without_url())? {
        ensure!(
            bytes.len() + chunk.len() <= 4_000_000,
            "Storage response too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8(bytes)?)
}
fn field<'a>(n: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    n.children().find(|x| x.tag_name().name() == name)?.text()
}
fn parts(s: &Settings, key: &str) -> Option<(String, bool)> {
    let (id, token) = key.strip_prefix(&s.namespace())?.split_once('/')?;
    let private = matches!(token, "stored" | "private");
    (hex(id, 32) && (hex(token, 32) || private)).then(|| (id.into(), private))
}
impl Storage {
    pub(super) fn new(s: Settings, secret: zeroize::Zeroizing<String>) -> Result<Self> {
        Ok(Self {
            s,
            secret,
            client: s3::client(false)?,
        })
    }
    pub fn connect(paths: &Paths, id: &str) -> Result<Self> {
        let a = Accounts::load(paths)?;
        a.find(id)?.open(paths)
    }
    pub(super) fn link(&self, obj: &Object) -> Result<String> {
        ensure!(
            !self.s.read_only && obj.state() == State::Active,
            "This file has no active link"
        );
        let t = jiff::Timestamp::from_second(obj.shared)?;
        Ok(self.s.signed_get(
            &self.secret,
            &self.path(&obj.key),
            &s3::timestamp(t),
            (obj.expires - obj.shared) as u32,
        ))
    }
    async fn fetch(&self, method: Method, key: &str, query: &str) -> Result<Response> {
        Ok(self
            .request(method, key, query, &sha_hex(b""), Default::default())
            .send()
            .await
            .map_err(|e| e.without_url())?)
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
        let mut keys = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut token = String::new();
        loop {
            let query = format!(
                "{token}list-type=2&max-keys={}&prefix={}",
                if probe { 1 } else { 1000 },
                s3::encode(&prefix)
            );
            let response = self.fetch(Method::GET, "", &query).await?;
            ensure!(
                response.status() != reqwest::StatusCode::NOT_FOUND,
                "Bucket not found (HTTP 404). Check the bucket name, region and HTTPS endpoint."
            );
            let text = xml(s3::checked(response)?).await?;
            let doc = roxmltree::Document::parse(&text)?;
            let root = doc.root_element();
            ensure!(
                root.tag_name().name() == "ListBucketResult",
                "Unexpected storage listing"
            );
            if probe {
                break;
            }
            for entry in root
                .children()
                .filter(|n| n.tag_name().name() == "Contents")
            {
                // Only fetch metadata for plausible matches. Never use the ETag
                // as a content hash (multipart, encryption and provider differences).
                if let Some(size) = size
                    && let Some(listed) = field(entry, "Size")
                    && listed.parse::<u64>()? != size
                {
                    continue;
                }
                let key = field(entry, "Key").context("Missing storage key")?;
                if key.starts_with(&prefix) && parts(&self.s, key).is_some() {
                    keys.insert(key.to_owned());
                }
            }
            if field(root, "IsTruncated") != Some("true") {
                break;
            }
            let next =
                field(root, "NextContinuationToken").context("Incomplete storage listing")?;
            ensure!(
                !next.is_empty() && seen.insert(next.to_owned()),
                "Repeated storage page"
            );
            token = format!("continuation-token={}&", s3::encode(next));
        }
        Ok(keys.into_iter().collect())
    }
    pub async fn test(&self) -> Result<()> {
        self.list_keys(None, None, true).await.map(|_| ())
    }
    async fn head(&self, key: &str) -> Result<Object> {
        let (id, private) = parts(&self.s, key).context("Invalid object path")?;
        let r = s3::checked(self.fetch(Method::HEAD, key, "").await?)?;
        let get = |field: &str| {
            r.headers()
                .get(field)
                .and_then(|v| v.to_str().ok())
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
        let r = self.fetch(Method::DELETE, key, "").await?;
        ensure!(
            r.status().is_success(),
            "Delete failed (HTTP {})",
            r.status()
        );
        ensure!(
            self.fetch(Method::HEAD, key, "").await?.status() == reqwest::StatusCode::NOT_FOUND,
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
        let mut fields = self.metadata(&target);
        fields.insert("x-amz-copy-source", self.path(&old.key));
        fields.insert("x-amz-copy-source-if-match", old.etag.clone());
        fields.insert("x-amz-metadata-directive", "REPLACE".to_owned());
        let r = self
            .request(Method::PUT, &target.key, "", &sha_hex(b""), fields)
            .header("content-length", 0)
            .send()
            .await
            .map_err(|e| e.without_url())?;
        let text = xml(s3::checked(r)?).await?;
        let doc = roxmltree::Document::parse(&text)?;
        ensure!(
            doc.root_element().tag_name().name() == "CopyObjectResult"
                && !doc.descendants().any(|n| n.tag_name().name() == "Error"),
            "Storage copy failed. Original retained."
        );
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
        let r = self.fetch(Method::GET, &obj.key, "").await?;
        save_response(s3::checked(r)?, obj.size, &obj.sha256, paths, cfg, dest).await
    }
}
