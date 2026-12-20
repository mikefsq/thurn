//! S3 Signature V4, path-style addresses. Only the configured origin receives a
//! authenticated requests. GET links grant access to one key.
use super::*;
use reqwest::{Client, Response};
use ring::hmac;
use std::time::Duration;
use tokio_util::io::ReaderStream;

pub(super) fn encode(s: &str) -> String {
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

pub(super) fn client(upload: bool) -> Result<Client> {
    let mut client = Client::builder();
    if !upload {
        client = client.read_timeout(Duration::from_secs(120));
    }
    Ok(client
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .build()?)
}

pub(super) fn checked(r: Response) -> Result<Response> {
    // Never return the request URL or XML error body to the UI.
    ensure!(
        r.status() == reqwest::StatusCode::OK,
        "File storage returned HTTP {}. Check link expiry, credentials and bucket settings.",
        r.status()
    );
    Ok(r)
}

impl Settings {
    pub(super) fn origin(&self) -> &str {
        self.endpoint.trim_end_matches('/')
    }
    fn host(&self) -> &str {
        self.origin().split_once("://").unwrap().1
    }
    pub(super) fn prefix(&self) -> String {
        format!("{}/{}/{}", self.origin(), self.bucket, self.namespace())
    }
    fn credential(&self, date: &str) -> String {
        format!(
            "{}/{}/{}/s3/aws4_request",
            self.access_key,
            &date[..8],
            self.region
        )
    }

    pub(super) fn signed_get(&self, secret: &str, path: &str, date: &str, seconds: u32) -> String {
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
            self.origin()
        )
    }
}

use reqwest::Method;
use std::collections::BTreeMap;

impl Storage {
    pub(super) fn path(&self, key: &str) -> String {
        format!(
            "/{}{}{}",
            self.s.bucket,
            if key.is_empty() { "" } else { "/" },
            key
        )
    }

    pub(super) fn request(
        &self,
        method: Method,
        key: &str,
        query: &str,
        hash: &str,
        mut fields: BTreeMap<&str, String>,
    ) -> reqwest::RequestBuilder {
        let date = timestamp(jiff::Timestamp::now());
        let path = self.path(key);
        fields.insert("host", self.s.host().to_owned());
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
        let sig = sign(&self.secret, &self.s.region, &date, &canonical);
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}, SignedHeaders={headers}, Signature={sig}",
            self.s.credential(&date)
        );
        let mut url = format!("{}{path}", self.s.origin());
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

    pub(super) fn metadata(&self, obj: &Object) -> BTreeMap<&'static str, String> {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let name = &obj.name;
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
            encode(name)
        );
        let mut fields = BTreeMap::from([
            ("content-disposition", disposition),
            ("cache-control", "private, no-store".into()),
            ("content-type", "application/octet-stream".into()),
            ("x-amz-meta-thurn-name", URL_SAFE_NO_PAD.encode(name)),
            ("x-amz-meta-thurn-sha256", obj.sha256.clone()),
            ("x-amz-meta-thurn-shared", obj.shared.to_string()),
            ("x-amz-meta-thurn-expires", obj.expires.to_string()),
        ]);
        if let Some(uploaded) = obj.uploaded {
            fields.insert("x-amz-meta-thurn-uploaded", uploaded.to_string());
        }
        fields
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
        use crate::sync::transfer::{self, RESPONSE_WAIT, UPLOAD_STALL};
        // Long uploads have separate stall and response timers.
        let reader = std::mem::replace(&mut self.client, client(true)?);
        let request = self.request(Method::PUT, &obj.key, "", &obj.sha256, self.metadata(obj));
        self.client = reader;
        let stream = ReaderStream::with_capacity(file, 128 * 1024);
        checked(
            transfer::send_stream(request, stream, meta.len(), UPLOAD_STALL, RESPONSE_WAIT).await?,
        )?;
        Ok(())
    }
}

pub(super) fn timestamp(t: jiff::Timestamp) -> String {
    t.strftime("%Y%m%dT%H%M%SZ").to_string()
}
