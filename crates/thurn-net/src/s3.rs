//! S3 Signature V4, path-style addresses. Only the configured origin receives a
//! authenticated requests. GET links grant access to one key.
use crate::ids::{hash_string, sha_hex};
use anyhow::{Context, Result, ensure};
use aws_lc_rs::hmac;
use bytes::Bytes;
use futures::{Stream, TryStreamExt};
use reqwest::{Client, Response};
use std::{sync::{Arc, atomic::{AtomicU64, Ordering}}, time::Duration};
use tokio_util::io::ReaderStream;

pub fn encode(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
    out
}

fn sign(secret: &str, region: &str, date: &str, canonical: &str) -> String {
    let day = &date[..8];
    let scope = format!("{day}/{region}/s3/aws4_request");
    let text = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        sha_hex(canonical.as_bytes())
    );
    let key = zeroize::Zeroizing::new(format!("AWS4{secret}"));
    let mut key = hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes());
    for part in [day, region, "s3", "aws4_request"] {
        key = hmac::Key::new(
            hmac::HMAC_SHA256,
            hmac::sign(&key, part.as_bytes()).as_ref(),
        );
    }
    hash_string(hmac::sign(&key, text.as_bytes()).as_ref())
}

pub fn client(upload: bool) -> Result<Client> {
    let mut client = Client::builder();
    if !upload {
        client = client.read_timeout(Duration::from_secs(120));
    }
    Ok(client
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .build()?)
}

pub fn checked(r: Response) -> Result<Response> {
    // Never return the request URL or XML error body to the UI.
    ensure!(
        r.status() == reqwest::StatusCode::OK,
        "File storage returned HTTP {}. Check link expiry, credentials and bucket settings.",
        r.status()
    );
    Ok(r)
}

/// A bucket and the public half of its credentials.
#[derive(Clone)]
pub struct Bucket {
    /// Scheme and host, no trailing slash.
    pub origin: String,
    pub region: String,
    pub name: String,
    pub access_key: String,
}

impl Bucket {
    fn host(&self) -> &str {
        self.origin.split_once("://").unwrap().1
    }
    fn credential(&self, date: &str) -> String {
        format!(
            "{}/{}/{}/s3/aws4_request",
            self.access_key,
            &date[..8],
            self.region
        )
    }

    pub fn signed_get(&self, secret: &str, path: &str, date: &str, seconds: u32) -> String {
        let query = format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={date}&X-Amz-Expires={seconds}&X-Amz-SignedHeaders=host",
            encode(&self.credential(date))
        );
        let canonical = format!(
            "GET\n{path}\n{query}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD",
            self.host()
        );
        let signature = sign(secret, &self.region, date, &canonical);
        format!(
            "{}{path}?{query}&X-Amz-Signature={signature}",
            self.origin
        )
    }
}

use reqwest::Method;
use std::collections::{BTreeMap, BTreeSet};

/// Raw bucket operations. Share rules stay in `Storage`.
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
        sent: Option<Arc<AtomicU64>>,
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

pub struct S3 {
    bucket: Bucket,
    pub secret: zeroize::Zeroizing<String>,
    client: Client,
}
impl S3 {
    pub fn new(bucket: Bucket, secret: zeroize::Zeroizing<String>) -> Result<Self> {
        Ok(Self {
            bucket,
            secret,
            client: client(false)?,
        })
    }
    pub fn path(&self, key: &str) -> String {
        format!(
            "/{}{}{}",
            self.bucket.name,
            if key.is_empty() { "" } else { "/" },
            key
        )
    }

    fn request(
        &self,
        method: Method,
        key: &str,
        query: &str,
        hash: &str,
        mut fields: BTreeMap<&str, String>,
    ) -> reqwest::RequestBuilder {
        let date = timestamp(jiff::Timestamp::now());
        let path = self.path(key);
        fields.insert("host", self.bucket.host().to_owned());
        fields.insert("x-amz-date", date.clone());
        fields.insert("x-amz-content-sha256", hash.to_owned());
        let headers = fields.keys().copied().collect::<Vec<_>>().join(";");
        let values = fields
            .iter()
            .map(|(k, v)| {
                format!(
                    "{k}:{}\n",
                    v.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
                )
            })
            .collect::<String>();
        let canonical = format!("{method}\n{path}\n{query}\n{values}\n{headers}\n{hash}");
        let sig = sign(&self.secret, &self.bucket.region, &date, &canonical);
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}, SignedHeaders={headers}, Signature={sig}",
            self.bucket.credential(&date)
        );
        let mut url = format!("{}{path}", self.bucket.origin);
        if !query.is_empty() {
            url.push('?');
            url.push_str(query)
        }
        let mut req = self
            .client
            .request(method, url)
            .header("authorization", auth);
        for (k, v) in fields {
            req = req.header(k, v);
        }
        req
    }

    async fn fetch(&self, method: Method, key: &str, query: &str) -> Result<Response> {
        Ok(self
            .request(method, key, query, &sha_hex(b""), Default::default())
            .send()
            .await
            .map_err(|e| e.without_url())?)
    }
}

impl S3 {
    /// Conditional HEAD on the shared change hint. ETags are opaque validators.
    pub async fn validator(&self,key:&str,previous:Option<&str>)->Result<Option<String>>{
        let mut fields=BTreeMap::new();
        if let Some(tag)=previous {fields.insert("if-none-match",tag.to_owned());}
        let r=self.request(Method::HEAD,key,"",&sha_hex(b""),fields).send().await.map_err(|e|e.without_url())?;
        match r.status(){
            reqwest::StatusCode::NOT_MODIFIED if previous.is_some()=>Ok(previous.map(str::to_owned)),
            reqwest::StatusCode::NOT_FOUND=>Ok(None),
            _=>Ok(checked(r)?.headers().get("etag").and_then(|e|e.to_str().ok()).map(str::to_owned)),
        }
    }

    pub async fn inventory(&self, prefix:&str, size:Option<u64>,probe:bool)->Result<BTreeMap<String,Option<u64>>>{
        let mut keys = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut token = String::new();
        loop {
            let query = format!(
                "{token}list-type=2&max-keys={}&prefix={}",
                if probe { 1 } else { 1000 },
                encode(prefix)
            );
            let response = self.fetch(Method::GET, "", &query).await?;
            ensure!(
                response.status() != reqwest::StatusCode::NOT_FOUND,
                "Bucket not found (HTTP 404). Check the bucket name, region and HTTPS endpoint."
            );
            let text = xml(checked(response)?).await?;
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
                keys.insert(key.to_owned(),field(entry,"Size").and_then(|v|v.parse().ok()));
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
            token = format!("continuation-token={}&", encode(next));
        }
        Ok(keys)
    }
}
impl ObjectStore for S3 {
    async fn list(&self,prefix:&str,size:Option<u64>,probe:bool)->Result<BTreeSet<String>>{
        Ok(self.inventory(prefix,size,probe).await?.into_keys().collect())
    }
    async fn head(&self, key: &str) -> Result<BTreeMap<String, String>> {
        let r = checked(self.fetch(Method::HEAD, key, "").await?)?;
        let fields = r.headers();
        Ok(fields
            .keys()
            .filter_map(|k| Some((k.to_string(), fields.get(k)?.to_str().ok()?.to_owned())))
            .collect())
    }
    async fn missing(&self, key: &str) -> Result<bool> {
        Ok(self.fetch(Method::HEAD, key, "").await?.status() == reqwest::StatusCode::NOT_FOUND)
    }
    async fn get(
        &self,
        key: &str,
    ) -> Result<(Option<u64>, impl Stream<Item = Result<Bytes>> + Send)> {
        Ok(body(checked(self.fetch(Method::GET, key, "").await?)?))
    }
    async fn put(
        &mut self,
        key: &str,
        file: tokio::fs::File,
        size: u64,
        sha256: &str,
        fields: BTreeMap<&'static str, String>,
        sent: Option<Arc<AtomicU64>>,
    ) -> Result<()> {
        use crate::transfer::{self, RESPONSE_WAIT, UPLOAD_STALL};
        // Long uploads have separate stall and response timers.
        let reader = std::mem::replace(&mut self.client, client(true)?);
        let request = self.request(Method::PUT, key, "", sha256, fields);
        self.client = reader;
        let stream = ReaderStream::with_capacity(file, 128 * 1024).inspect_ok(move |chunk| {
            if let Some(sent) = &sent {
                sent.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
        });
        checked(transfer::send_stream(request, stream, size, UPLOAD_STALL, RESPONSE_WAIT).await?)?;
        Ok(())
    }
    async fn copy(
        &self,
        from: &str,
        etag: &str,
        to: &str,
        mut fields: BTreeMap<&'static str, String>,
    ) -> Result<()> {
        fields.insert("x-amz-copy-source", self.path(from));
        fields.insert("x-amz-copy-source-if-match", etag.to_owned());
        fields.insert("x-amz-metadata-directive", "REPLACE".to_owned());
        let r = self
            .request(Method::PUT, to, "", &sha_hex(b""), fields)
            .header("content-length", 0)
            .send()
            .await
            .map_err(|e| e.without_url())?;
        let text = xml(checked(r)?).await?;
        let doc = roxmltree::Document::parse(&text)?;
        ensure!(
            doc.root_element().tag_name().name() == "CopyObjectResult"
                && !doc.descendants().any(|n| n.tag_name().name() == "Error"),
            "Storage copy failed. Original retained."
        );
        Ok(())
    }
    async fn delete(&self, key: &str) -> Result<()> {
        let r = self.fetch(Method::DELETE, key, "").await?;
        ensure!(
            r.status().is_success(),
            "Delete failed (HTTP {})",
            r.status()
        );
        Ok(())
    }
    fn signed_get(&self, key: &str, date: &str, seconds: u32) -> String {
        self.bucket
            .signed_get(&self.secret, &self.path(key), date, seconds)
    }
}

/// Declared length and body chunks. Errors never carry request URL.
pub fn body(r: Response) -> (Option<u64>, impl Stream<Item = Result<Bytes>> + Send) {
    let length = r.content_length();
    (length, r.bytes_stream().map_err(|e| e.without_url().into()))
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

pub fn timestamp(t: jiff::Timestamp) -> String {
    t.strftime("%Y%m%dT%H%M%SZ").to_string()
}
