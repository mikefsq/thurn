//! Store Microsoft Graph contacts as vCards in the shared address book cache. Each Graph
//! contact folder maps to one address book. Contact groups are unsupported.

use anyhow::{Context, Result, bail};
use thurn_dav::contact::Field;
use thurn_dav::vcard::{self, Card, Prop};
use serde_json::{Value, json};
use std::time::Duration;

pub const BASE: &str = "https://graph.microsoft.com/v1.0";

struct Fixture {
    base: String,
    token: String,
}

// Resolve the pair once. A malformed override must never fall back to real credentials.
static ENDPOINT: std::sync::LazyLock<Result<Option<Fixture>, &'static str>> = std::sync::LazyLock::new(|| {
    let endpoint = resolve(std::env::var_os("THURN_GRAPH_URL"), std::env::var_os("THURN_GRAPH_TOKEN"),
        std::env::var_os("THURN_HOME").map(std::path::PathBuf::from).as_deref())?;
    if endpoint.is_some() { log::warn!("Graph fixture mode active"); }
    Ok(endpoint)
});

fn resolve(url: Option<std::ffi::OsString>, token: Option<std::ffi::OsString>, home: Option<&std::path::Path>)
    -> Result<Option<Fixture>, &'static str>
{
    if url.is_none() && token.is_none() { return Ok(None); }
    #[cfg(not(feature = "graph-fixture"))]
    {
        let _ = home;
        Err("THURN_GRAPH_URL/THURN_GRAPH_TOKEN need a fixture build")
    }
    #[cfg(feature = "graph-fixture")]
    {
        if !home.is_some_and(|h| !h.as_os_str().is_empty() && h.join(".thurn-fixture-profile").is_file()) {
            return Err("Graph tests require a marked THURN_HOME");
        }
        let base = url.and_then(|s| s.into_string().ok()).ok_or("Missing Graph fixture URL")?;
        let token = token.and_then(|s| s.into_string().ok()).filter(|t| !t.trim().is_empty()).ok_or("Missing Graph fixture token")?;
        let url = reqwest::Url::parse(&base).map_err(|_| "Invalid Graph fixture URL")?;
        if !url.host_str().is_some_and(thurn_dav::loopback_host) || thurn_dav::require_https(&url).is_err()
            || url.query().is_some() || url.fragment().is_some() {
            return Err("Graph fixtures require a loopback HTTP or HTTPS URL without credentials");
        }
        Ok(Some(Fixture { base: url.as_str().trim_end_matches('/').into(), token }))
    }
}

pub(crate) fn fixture_token() -> Result<Option<String>> {
    Ok(ENDPOINT.as_ref().map_err(|e| anyhow::anyhow!(*e))?.as_ref().map(|f| f.token.clone()))
}

pub fn base() -> String {
    match &*ENDPOINT {
        Ok(Some(f)) => f.base.clone(),
        _ => BASE.into(),
    }
}

const SELECT: &str = "id,displayName,givenName,middleName,surname,emailAddresses,businessPhones,homePhones,mobilePhone,companyName,department,jobTitle,personalNotes,homeAddress,businessAddress,otherAddress,title,generation,nickName,birthday,businessHomePage,spouseName,children,manager,assistantName,imAddresses,yomiGivenName,yomiSurname";

/// POST is a mutation unless the caller declares a read-only operation
/// (an all-GET batch or an availability query).
#[derive(Clone, Copy)]
pub enum Operation { Get, ReadPost, Post, Patch, Delete }

impl Operation {
    fn method(self) -> reqwest::Method {
        use reqwest::Method;
        match self {
            Self::Get => Method::GET,
            Self::ReadPost | Self::Post => Method::POST,
            Self::Patch => Method::PATCH,
            Self::Delete => Method::DELETE,
        }
    }

    fn replayable(self) -> bool { matches!(self, Self::Get | Self::ReadPost | Self::Delete) }
}

use crate::sync::transfer;
const API_TOTAL: Duration = Duration::from_secs(60);
const READ_IDLE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq)]
enum Transfer { Api, Delta, Download, Upload }

#[derive(Debug)]
pub(crate) struct RenewalFailed;
impl std::fmt::Display for RenewalFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Graph token renewal failed") }
}

pub struct Graph {
    origin: String,
    http: reqwest::Client,
    token: std::sync::RwLock<String>,
    mail_account: Option<(Box<crate::config::Account>, crate::Paths)>,
}

fn http_error(method: &reqwest::Method, url: &str, status: reqwest::StatusCode, detail: &str) -> anyhow::Error {
    let message = match status {
        reqwest::StatusCode::PRECONDITION_FAILED => return anyhow::Error::msg(status).context(crate::graph_calendar::Conflict::Changed),
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            format!("Microsoft 365 refused access ({status}). Sign in again in Account Settings → Servers.")
        }
        s if s.is_redirection() => format!("{method} {url}: Microsoft Graph answered with a redirect ({status}), which thurn doesn't follow"),
        _ => format!("{method} {url}: {status} {}", detail.chars().take(300).collect::<String>()),
    };
    anyhow::Error::msg(status).context(message)
}

/// Only send the token to URLs matching the configured Graph origin.
pub(crate) fn on_graph(url: &str, base: &str) -> bool {
    match (reqwest::Url::parse(url), reqwest::Url::parse(base)) {
        (Ok(u), Ok(b)) => thurn_dav::require_https(&u).is_ok() && u.origin() == b.origin(),
        _ => false,
    }
}

/// Treat an empty success body as a valid Graph response.
fn reply_body(text: &str) -> Result<Value> {
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(text).context("the reply isn't valid JSON")
}

/// Parse one page and validate its continuation before following it.
fn page(v: Value) -> Result<(Vec<Value>, Option<String>)> {
    let Value::Object(mut m) = v else { bail!("the listing reply isn't a JSON object") };
    let Some(Value::Array(items)) = m.remove("value") else { bail!("the listing reply has no list of entries") };
    if items.iter().any(|i| i["id"].as_str().is_none_or(|id| id.trim().is_empty())) {
        bail!("a listed entry has no id");
    }
    let next = match m.remove("@odata.nextLink") {
        None | Some(Value::Null) => None,
        Some(Value::String(u)) if on_graph(&u, &base()) => Some(u),
        Some(other) => bail!("the listing continues at an unexpected address: {other}"),
    };
    Ok((items, next))
}

pub(crate) fn is_not_found(error: &anyhow::Error) -> bool {
    error.downcast_ref::<reqwest::StatusCode>() == Some(&reqwest::StatusCode::NOT_FOUND)
}

/// Cache Graph contacts in the same URL, ETag and vCard format as DAV contacts.
pub struct Stored {
    pub url: String,
    pub etag: String,
    pub data: String,
}

/// Reject redirects because HTTP 307 and 308 can forward private request bodies to another host.
fn client(base: &str) -> Result<reqwest::Client> {
    Ok(thurn_dav::service_http(&reqwest::Url::parse(base)?)?
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(60))
        .user_agent(concat!("thurn/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// Retain folders with IDs even when their names are missing, so sync preserves cached cards.
fn folder_entries(items: &[Value], base: &str) -> Vec<(String, Option<String>)> {
    items
        .iter()
        .filter_map(|f| {
            let id = f["id"].as_str()?;
            let name = f["displayName"].as_str().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string);
            Some((format!("{base}/me/contactFolders/{id}/contacts"), name))
        })
        .collect()
}

impl Graph {
    pub fn new(token: String) -> Result<Graph> {
        let token = fixture_token()?.unwrap_or(token);
        let origin = base();
        Ok(Graph {
            http: client(&origin)?,
            origin,
            token: token.into(),
            mail_account: None,
        })
    }

    pub(crate) async fn for_mail(acct: &crate::config::Account, paths: &crate::Paths) -> Result<Self> {
        let mut client = Self::new(crate::oauth::graph_mail_token(acct, paths).await?)?;
        client.mail_account = Some((Box::new(acct.clone()), paths.clone()));
        Ok(client)
    }

    /// Retry refused requests. An ambiguous failure must never replay a mutation.
    pub async fn call(&self, op: Operation, url: &str, body: Option<&Value>, if_match: Option<&str>) -> Result<(reqwest::StatusCode, Value)> {
        let body = match body {
            Some(b) => Some(("application/json", serde_json::to_vec(b)?)),
            None => None,
        };
        self.call_raw(op, url, body, if_match).await
    }

    /// Accept an explicit content type for non-JSON requests.
    pub async fn call_raw(&self, op: Operation, url: &str, body: Option<(&str, Vec<u8>)>, if_match: Option<&str>) -> Result<(reqwest::StatusCode, Value)> {
        let resp = self.request(op, url, body, if_match).await?;
        let method = op.method();
        let status = resp.status();
        let bytes = transfer::read_body(resp, READ_IDLE, u64::MAX).await
            .with_context(|| format!("{method} {url}"))?.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        Ok((status, reply_body(&text).with_context(|| format!("{method} {url}"))?))
    }

    pub(crate) async fn download_response(&self, url: &str) -> Result<reqwest::Response> {
        self.request_with_prefer(Operation::Get, url, None, None, Transfer::Download).await
    }

    pub(crate) async fn download(&self, url: &str, file: &mut std::fs::File) -> Result<()> {
        let mut response = self.download_response(url).await?;
        while let Some(chunk) = transfer::chunk(&mut response, READ_IDLE).await? {
            std::io::Write::write_all(file, &chunk)?;
        }
        Ok(())
    }

    pub(crate) async fn request(&self, op: Operation, url: &str, body: Option<(&str, Vec<u8>)>, if_match: Option<&str>) -> Result<reqwest::Response> {
        let kind = if matches!(body, Some(("text/plain", _))) { Transfer::Upload } else { Transfer::Api };
        self.request_with_prefer(op, url, body, if_match, kind).await
    }

    pub(crate) async fn mail_delta_page(&self, url: &str) -> Result<Value> {
        let response = self.request_with_prefer(Operation::Get, url, None, None, Transfer::Delta).await?;
        let bytes = response.bytes().await.with_context(|| format!("GET {url}"))?;
        serde_json::from_slice(&bytes).with_context(|| format!("GET {url}"))
    }

    async fn request_with_prefer(&self, op: Operation, url: &str, body: Option<(&str, Vec<u8>)>, if_match: Option<&str>, kind: Transfer) -> Result<reqwest::Response> {
        anyhow::ensure!(on_graph(url, &self.origin), "{url} isn't a Microsoft Graph address; the sign-in isn't sent there");
        let method = op.method();
        let body = body.map(|(mime, data)| (mime, bytes::Bytes::from(data)));
        let mut renewed = false;
        for attempt in 0..6 {
            let token = self.token.read().unwrap().clone();
            let mut req = self.http.request(method.clone(), url).bearer_auth(&token);
            if self.mail_account.is_some() { req = req.header("Prefer", "IdType=\"ImmutableId\""); }
            if kind == Transfer::Delta { req = req.header("Prefer", "odata.maxpagesize=100"); }
            if let Some((mime, bytes)) = &body {
                req = req.header("Content-Type", *mime);
                if kind != Transfer::Upload { req = req.body(bytes.clone()); }
            }
            if let Some(e) = if_match { req = req.header("If-Match", e); }
            let result = match kind {
                Transfer::Upload => transfer::send_upload(req, body.as_ref().unwrap().1.clone(),
                    transfer::UPLOAD_STALL, transfer::RESPONSE_WAIT).await,
                Transfer::Download => tokio::time::timeout(API_TOTAL, req.send()).await
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "Graph response timed out"))?.map_err(Into::into),
                _ => req.timeout(API_TOTAL).send().await.map_err(Into::into),
            };
            let resp = match result {
                Err(e) if attempt < 5 && e.downcast_ref::<reqwest::Error>()
                    .is_some_and(|e| e.is_connect() || kind != Transfer::Download && op.replayable() && (e.is_timeout() || e.is_request())) => {
                    tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
                    continue;
                }
                result => result.with_context(|| format!("{method} {url}"))?,
            };
            let status = resp.status();
            // A baseline of a large mailbox can outlive its access token.
            if status == reqwest::StatusCode::UNAUTHORIZED && let Some((acct, paths)) = &self.mail_account {
                if !renewed && attempt < 5 {
                    let fresh = crate::oauth::graph_mail_token_except(acct, paths, &token).await
                        .context(RenewalFailed)?;
                    if fresh != token {
                        *self.token.write().unwrap() = fresh;
                        renewed = true;
                        continue;
                    }
                }
                return Err(anyhow::Error::msg(status).context(format!(
                    "Microsoft rejected the sign-in for {}. Sign in again in Account Settings → Servers.", acct.label())));
            }
            if (status.as_u16() == 429 || op.replayable() && status.as_u16() == 503) && attempt < 5 {
                let wait = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(2u64 << attempt);
                drop(resp);
                tokio::time::sleep(Duration::from_secs(wait.min(60))).await;
                continue;
            }
            if !status.is_success() {
                let text = tokio::time::timeout(READ_IDLE, resp.text()).await.ok().and_then(Result::ok).unwrap_or_default();
                let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                // Error descriptions and proxy pages can echo private request data.
                let code = v["error"]["code"].as_str().filter(|s| s.len() <= 80
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')));
                return Err(http_error(&method, url, status, code.unwrap_or_default()));
            }
            return Ok(resp);
        }
        bail!("{url}: the server kept asking to wait")
    }

    /// A malformed page invalidates the entire listing.
    pub async fn pages(&self, first: String) -> Result<Vec<Value>> {
        let mut out = vec![];
        self.visit_pages(first, |items| {
            out.extend(items);
            Ok(false)
        }).await?;
        Ok(out)
    }

    /// Return early on a match, retaining only one page during a lookup.
    pub(crate) async fn visit_pages(&self, first: String, mut matched: impl FnMut(Vec<Value>) -> Result<bool>) -> Result<bool> {
        let mut visited = std::collections::HashSet::new();
        let mut next = Some(first);
        while let Some(url) = next {
            anyhow::ensure!(visited.insert(url.clone()), "Graph listing repeated a page");
            let (_, v) = self.call(Operation::Get, &url, None, None).await?;
            let (items, more) = page(v).with_context(|| format!("GET {url}"))?;
            if matched(items)? { return Ok(true); }
            next = more;
        }
        Ok(false)
    }

    /// List the default contacts folder first. Display names may be absent.
    pub async fn folders(&self) -> Result<Vec<(String, Option<String>)>> {
        let b = base();
        let mut out = vec![(format!("{b}/me/contacts"), Some("Contacts".to_string()))];
        out.extend(folder_entries(&self.pages(format!("{b}/me/contactFolders?$top=100")).await?, &b));
        Ok(out)
    }

    pub async fn list(&self, folder: &str) -> Result<Vec<Stored>> {
        Ok(self.pages(format!("{folder}?$top=500&$select={SELECT}")).await?.iter().filter_map(stored).collect())
    }

    pub async fn create(&self, folder: &str, card: &Card) -> Result<Stored> {
        let (_, v) = self.call(Operation::Post, folder, Some(&from_card(card)?), None).await?;
        stored(&v).context("the server's reply had no contact")
    }

    pub async fn update(&self, url: &str, etag: &str, card: &Card) -> Result<Stored> {
        let (_, v) = self.call(Operation::Patch, url, Some(&from_card(card)?), Some(etag)).await?;
        stored(&v).context("the server's reply had no contact")
    }

    pub async fn delete(&self, url: &str, etag: &str) -> Result<()> {
        match self.call(Operation::Delete, url, None, Some(etag)).await {
            Err(e) if is_not_found(&e) => Ok(()),
            r => r.map(|_| ()),
        }
    }
}

fn stored(c: &Value) -> Option<Stored> {
    let id = c["id"].as_str()?;
    Some(Stored {
        url: format!("{}/me/contacts/{id}", base()),
        etag: c["@odata.etag"].as_str().or(c["changeKey"].as_str()).unwrap_or("").to_string(),
        data: to_card(c).to_string(),
    })
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

fn typed(name: &str, types: &str, value: &str) -> Prop {
    let mut p = Prop::new(name, value);
    if !types.is_empty() {
        p.params.push(("TYPE".into(), types.into()));
    }
    p
}

/// Use the Graph contact ID as the vCard UID.
pub fn to_card(c: &Value) -> Card {
    let given = s(c, "givenName");
    let family = s(c, "surname");
    let middle = s(c, "middleName");
    let mut name = s(c, "displayName").to_string();
    if name.is_empty() {
        name = [given, middle, family].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
    }
    let mut card = Card::new(s(c, "id"), &name);
    if !given.is_empty() || !family.is_empty() {
        let n = format!("{};{};{};;", vcard::escape(family), vcard::escape(given), vcard::escape(middle));
        if let Some(p) = card.props.iter_mut().find(|p| p.name == "N") {
            p.value = n;
        }
    }
    for e in c["emailAddresses"].as_array().into_iter().flatten() {
        let a = s(e, "address");
        if !a.is_empty() {
            card.props.push(typed("EMAIL", "", &vcard::escape(a)));
        }
    }
    if !s(c, "mobilePhone").is_empty() {
        card.props.push(typed("TEL", "cell", &vcard::escape(s(c, "mobilePhone"))));
    }
    for (key, t) in [("businessPhones", "work"), ("homePhones", "home")] {
        for p in c[key].as_array().into_iter().flatten().filter_map(|p| p.as_str()) {
            card.props.push(typed("TEL", t, &vcard::escape(p)));
        }
    }
    let (company, dept) = (s(c, "companyName"), s(c, "department"));
    if !company.is_empty() || !dept.is_empty() {
        let v = if dept.is_empty() { vcard::escape(company) } else { format!("{};{}", vcard::escape(company), vcard::escape(dept)) };
        card.props.push(Prop::new("ORG", &v));
    }
    card.set_text("TITLE", s(c, "jobTitle"));
    card.set_text("NOTE", s(c, "personalNotes"));
    if !s(c, "title").is_empty() || !s(c, "generation").is_empty() {
        let mut parts = card.name_parts();
        parts[0] = s(c, "title").into();
        parts[4] = s(c, "generation").into();
        card.set_name_parts(&parts);
        card.set_text("FN", &name);
    }
    card.set_text("NICKNAME", s(c, "nickName"));
    card.set_text("X-PHONETIC-FIRST-NAME", s(c, "yomiGivenName"));
    card.set_text("X-PHONETIC-LAST-NAME", s(c, "yomiSurname"));
    if let Some(b) = c["birthday"].as_str().and_then(|b| b.get(..10)) {
        let _ = card.set_birthday(b);
    }
    if !s(c, "businessHomePage").is_empty() {
        card.set_fields("URL", &[Field::new("work", s(c, "businessHomePage"))]);
    }
    let mut related = vec![];
    for (key, label) in [("spouseName", "spouse"), ("manager", "manager"), ("assistantName", "assistant")] {
        if !s(c, key).is_empty() {
            related.push(Field::new(label, s(c, key)));
        }
    }
    for ch in c["children"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
        related.push(Field::new("child", ch));
    }
    card.set_fields("X-ABRELATEDNAMES", &related);
    for im in c["imAddresses"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).filter(|x| !x.trim().is_empty()) {
        card.props.push(Prop::new("IMPP", &vcard::escape(im.trim())));
    }
    for (key, t) in [("homeAddress", "home"), ("businessAddress", "work"), ("otherAddress", "")] {
        let a = &c[key];
        let parts = [s(a, "street"), s(a, "city"), s(a, "state"), s(a, "postalCode"), s(a, "countryOrRegion")];
        if parts.iter().any(|p| !p.is_empty()) {
            let v = format!(";;{}", parts.iter().map(|p| vcard::escape(p)).collect::<Vec<_>>().join(";"));
            card.props.push(typed("ADR", t, &v));
        }
    }
    card
}

/// Include empty fields so clearing a vCard value also clears it on Graph.
pub fn from_card(card: &Card) -> Result<Value> {
    if card.is_group() {
        bail!("Microsoft 365 contacts have no lists");
    }
    let n = card.get("N").map(|p| vcard::components(&p.value)).unwrap_or_default();
    let part = |i: usize| n.get(i).cloned().unwrap_or_default();
    let emails = card.emails();
    if emails.len() > 3 {
        bail!("Microsoft 365 keeps at most 3 email addresses per contact");
    }
    let name = card.name();
    let mut mobile = None;
    let (mut work, mut home) = (vec![], vec![]);
    for f in card.fields("TEL") {
        if (f.label == "mobile" || f.label == "iPhone") && mobile.is_none() {
            mobile = Some(f.value);
        } else if f.label == "home" {
            home.push(f.value);
        } else {
            work.push(f.value);
        }
    }
    let parts = card.name_parts();
    let related = card.fields("X-ABRELATEDNAMES");
    let rel = |l: &str| related.iter().find(|f| f.label == l).map(|f| f.value.clone()).unwrap_or_default();
    // Graph requires a year when storing birthdays.
    let birthday = Some(card.birthday()).filter(|b| b.len() == 10 && !b.starts_with('-')).map(|b| format!("{b}T00:00:00Z"));
    let org = card.get("ORG").map(|p| vcard::components(&p.value)).unwrap_or_default();
    let empty_addr = json!({"street": "", "city": "", "state": "", "postalCode": "", "countryOrRegion": ""});
    let (mut home_a, mut work_a, mut other_a) = (empty_addr.clone(), empty_addr.clone(), empty_addr.clone());
    for p in card.all("ADR") {
        let c = vcard::components(&p.value);
        let g = |i: usize| c.get(i).cloned().unwrap_or_default();
        // ADR fields follow vCard order from PO box through country.
        let street = [g(0), g(1), g(2)].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("\n");
        let a = json!({"street": street, "city": g(3), "state": g(4), "postalCode": g(5), "countryOrRegion": g(6)});
        let types = p.types();
        if types.iter().any(|t| t == "home") {
            home_a = a;
        } else if types.iter().any(|t| t == "work") {
            work_a = a;
        } else {
            other_a = a;
        }
    }
    Ok(json!({
        "displayName": name,
        "givenName": part(1),
        "surname": part(0),
        "middleName": part(2),
        "title": parts[0],
        "generation": parts[4],
        "nickName": card.text("NICKNAME"),
        "yomiGivenName": card.text("X-PHONETIC-FIRST-NAME"),
        "yomiSurname": card.text("X-PHONETIC-LAST-NAME"),
        "birthday": birthday,
        "businessHomePage": card.fields("URL").first().map(|f| f.value.clone()).unwrap_or_default(),
        "spouseName": rel("spouse"),
        "manager": rel("manager"),
        "assistantName": rel("assistant"),
        "children": related.iter().filter(|f| f.label == "child").map(|f| f.value.clone()).collect::<Vec<_>>(),
        "imAddresses": card.ims().into_iter().take(3).map(|f| if f.label == "sip" { format!("sip:{}", f.value) } else { f.value }).collect::<Vec<_>>(),
        "emailAddresses": emails.iter().map(|(_, a)| json!({"address": a, "name": name})).collect::<Vec<_>>(),
        "mobilePhone": mobile,
        "businessPhones": work,
        "homePhones": home,
        "companyName": org.first().cloned().unwrap_or_default(),
        "department": org.get(1).cloned().unwrap_or_default(),
        "jobTitle": card.text("TITLE"),
        "personalNotes": card.text("NOTE"),
        "homeAddress": home_a,
        "businessAddress": work_a,
        "otherAddress": other_a,
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) async fn second_unauthorized(acct: &crate::config::Account, paths: &crate::Paths) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}/v1.0", listener.local_addr()?);
        let graph = Graph {
            http: client(&origin)?,
            origin: origin.clone(),
            token: String::from("access").into(),
            mail_account: Some((Box::new(acct.clone()), paths.clone())),
        };
        let server = tokio::spawn(async move {
            for token in ["access", "fresh"] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await?);
                }
                assert!(String::from_utf8(request).unwrap().contains(&format!("Bearer {token}")));
                socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            }
            Ok::<_, std::io::Error>(())
        });
        let err = graph.download_response(&format!("{origin}/me")).await.unwrap_err();
        assert!(err.to_string().contains("Sign in again"), "{err:#}");
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn api_deadline_includes_reading_the_response() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}/v1.0", listener.local_addr()?);
        let graph = Graph {
            http: client(&origin)?,
            origin: origin.clone(),
            token: String::from("test").into(),
            mail_account: None,
        };
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await?);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{").await?;
            Ok::<_, std::io::Error>(socket)
        });
        let mut response = graph.request(Operation::Get, &format!("{origin}/me"), None, None).await?;
        let mut socket = server.await??;
        response.chunk().await?;
        tokio::time::pause();
        for _ in 0..2 {
            tokio::time::advance(API_TOTAL / 3).await;
            socket.write_all(b" ").await?;
            assert!(response.chunk().await?.is_some());
        }
        tokio::time::advance(API_TOTAL / 2).await;
        assert!(response.chunk().await.unwrap_err().is_timeout());
        Ok(())
    }

    // First consume the entire request. A replay gets a success response so
    // the assertion distinguishes lost acknowledgements from safe retries.
    pub(crate) async fn after_accept(op: Operation, first: u16) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}/v1.0", listener.local_addr()?);
        let graph = Graph { http: client(&origin)?, origin: origin.clone(), token: String::from("test").into(), mail_account: None };
        let body = !matches!(op, Operation::Get | Operation::Delete);
        let server = tokio::spawn(async move {
            for status in [first, 200] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                if body {
                    let mut data = [0; 4];
                    socket.read_exact(&mut data).await.unwrap();
                    assert_eq!(&data, b"data");
                }
                if status != 0 {
                    let reply = format!("HTTP/1.1 {status} test\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    socket.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        });
        let result = graph.request(op, &format!("{origin}/me/sendMail"),
            body.then(|| ("text/plain", b"data".to_vec())), None).await;
        server.abort();
        result.map(|_| ())
    }

    #[tokio::test(start_paused = true)]
    async fn graph_mime_upload_uses_progress_deadlines() -> Result<()> {
        transfer::tests::check_upload(async |url, bytes| {
            let origin = url.split_once("/me/").unwrap().0.to_owned();
            let graph = Graph { http: client(&origin)?, origin, token: "test".to_owned().into(), mail_account: None };
            graph.call_raw(Operation::Post, &url, Some(("text/plain", bytes)), None).await?;
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn retry_only_safe_operations_after_acceptance() {
        use Operation::*;
        for status in [503, 0] {
            for op in [Get, ReadPost, Delete] { after_accept(op, status).await.unwrap(); }
            for op in [Post, Patch] {
                let err = after_accept(op, status).await.unwrap_err();
                assert!(!crate::send::not_sent(&err));
            }
        }
        after_accept(Post, 429).await.unwrap();
    }

    #[test]
    fn fixture_resolution() {
        let profile = tempfile::tempdir().unwrap();
        let dir = profile.path();
        let pair = |url: &str, token: &str| resolve(Some(url.into()), Some(token.into()), Some(dir));
        let local = "http://127.0.0.1:1234/v1.0";
        assert!(matches!(resolve(None, None, None), Ok(None)));
        assert!(pair(local, "fixture").is_err());
        std::fs::write(dir.join(".thurn-fixture-profile"), []).unwrap();
        assert!(resolve(Some(local.into()), None, Some(dir)).is_err());
        assert!(resolve(None, Some("fixture".into()), Some(dir)).is_err());
        assert!(pair(local, " ").is_err());
        for url in ["https://evil.example/", "http://graph.microsoft.com.evil/", "http://user:pw@127.0.0.1/",
                    "file://localhost/a", "http://localhost:8080/?query", "http://localhost@evil.example"] {
            assert!(pair(url, "fixture").is_err());
        }
        for url in [local, "https://localhost:8000", "http://[::1]", "http://127.2.3.4"] {
            if cfg!(feature = "graph-fixture") {
                let fixture = pair(url, "fixture").unwrap().unwrap();
                assert_eq!((fixture.base.as_str(), fixture.token.as_str()), (url, "fixture"));
            } else {
                assert!(pair(url, "fixture").is_err());
            }
        }
    }

    #[test]
    fn deletion_requires_an_actual_not_found_status() {
        use reqwest::{Method, StatusCode};
        let failed = http_error(&Method::DELETE, "https://example.org/404", StatusCode::BAD_GATEWAY, "404 in the detail");
        assert!(!is_not_found(&failed));
        let gone = http_error(&Method::DELETE, "https://example.org/event", StatusCode::NOT_FOUND, "");
        assert!(is_not_found(&gone));
    }

    /// A cross-origin 307 must fail before the request body reaches the second host.
    #[tokio::test]
    async fn redirects_are_not_followed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_url = format!("http://{}/v1.0/me/sendMail", other.local_addr().unwrap());
        let graph = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1.0/me/sendMail", graph.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut c, _) = graph.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = c.read(&mut buf).await.unwrap();
            let reply = format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {other_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            c.write_all(reply.as_bytes()).await.unwrap();
        });
        let resp = client(&url).unwrap().post(&url).bearer_auth("secret").body("Bcc: hidden@example.org\r\n\r\nprivate").send().await.unwrap();
        let status = resp.status();
        assert_eq!(status.as_u16(), 307);
        server.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(300), other.accept()).await.is_err(), "the redirect was followed");
        let e = http_error(&reqwest::Method::POST, &url, status, "");
        assert!(format!("{e:#}").contains("redirect"), "{e:#}");
        assert!(!is_not_found(&e));
    }

    /// An unnamed contact folder still owns its cached cards.
    #[test]
    fn folders_without_names_are_kept_by_id() {
        let items = vec![json!({"id": "A", "displayName": "Work"}), json!({"id": "B"}), json!({"id": "C", "displayName": 7}), json!({"id": "D", "displayName": " "})];
        let got = folder_entries(&items, "https://g/v1.0");
        assert_eq!(got.len(), 4);
        assert_eq!(got[0], ("https://g/v1.0/me/contactFolders/A/contacts".to_string(), Some("Work".to_string())));
        assert!(got[1..].iter().all(|(_, n)| n.is_none()), "{got:?}");
        assert_eq!(got[1].0, "https://g/v1.0/me/contactFolders/B/contacts");
    }

    #[test]
    fn credentials_only_go_to_the_graph_origin() {
        let b = "https://graph.microsoft.com/v1.0";
        assert!(on_graph("https://graph.microsoft.com/v1.0/me/contacts?$skiptoken=x", b));
        assert!(on_graph("https://GRAPH.microsoft.com:443/v1.0/me/events", b));
        for foreign in [
            "https://evil.example/v1.0/me/contacts",
            "http://graph.microsoft.com/v1.0/me/contacts",
            "https://graph.microsoft.com:8443/v1.0/me/contacts",
            "https://graph.microsoft.com.evil.example/v1.0",
            "https://graph.microsoft.com@evil.example/v1.0",
            "/v1.0/me/contacts",
            "not a url",
        ] {
            assert!(!on_graph(foreign, b), "{foreign}");
        }
        assert!(on_graph("http://127.0.0.1:8099/v1.0/me", "http://127.0.0.1:8099/v1.0"));
        assert!(!on_graph("http://graph.example.org/me", "http://graph.example.org"));
        assert!(!on_graph("http://127.0.0.1:8100/v1.0/me", "http://127.0.0.1:8099/v1.0"));
    }

    #[test]
    fn listing_pages_must_be_complete_and_valid() {
        let next = format!("{}/me/contacts?$skip=2", base());
        let (items, more) = page(json!({"value": [{"id": "a"}, {"id": "b"}], "@odata.nextLink": next})).unwrap();
        assert_eq!((items.len(), more.as_deref()), (2, Some(next.as_str())));
        let (items, more) = page(json!({"value": []})).unwrap();
        assert!(items.is_empty() && more.is_none());
        // Missing entries differ from an explicitly empty final page.
        assert!(page(Value::Null).is_err());
        assert!(page(json!({})).is_err());
        assert!(page(json!({"value": {}})).is_err());
        assert!(page(json!({"value": [{"id": "a"}, {"displayName": "no id"}]})).is_err());
        assert!(page(json!({"value": [{"id": ""}]})).is_err());
        assert!(page(json!({"value": [], "@odata.nextLink": 5})).is_err());
        assert!(page(json!({"value": [], "@odata.nextLink": "https://evil.example/v1.0/me/contacts"})).is_err());
        assert_eq!(reply_body("").unwrap(), Value::Null);
        assert_eq!(reply_body(" \r\n").unwrap(), Value::Null);
        assert!(reply_body("{\"value\": [").is_err());
        assert!(reply_body("<html>proxy error</html>").is_err());
    }

    #[test]
    fn round_trip() {
        let g = json!({
            "id": "AAMk1", "@odata.etag": "W/\"abc\"",
            "displayName": "Ann Lee", "givenName": "Ann", "surname": "Lee",
            "emailAddresses": [{"address": "ann@work.example", "name": "Ann Lee"}, {"address": "ann@home.example"}],
            "mobilePhone": "+1 555 0100", "businessPhones": ["+1 555 0101"], "homePhones": [],
            "companyName": "Acme, Inc.", "department": "Sales", "jobTitle": "Boss",
            "personalNotes": "met at the fair; likes tea",
            "businessAddress": {"street": "1 Main St", "city": "Springfield", "state": "IL", "postalCode": "62701", "countryOrRegion": "USA"},
            "homeAddress": {}, "otherAddress": {}
        });
        let st = stored(&g).unwrap();
        assert_eq!(st.url, format!("{}/me/contacts/AAMk1", base()));
        assert_eq!(st.etag, "W/\"abc\"");
        let card = vcard::parse(&st.data).unwrap();
        assert_eq!(card.uid(), "AAMk1");
        assert_eq!(card.name(), "Ann Lee");
        assert_eq!(card.emails().len(), 2);
        assert_eq!(card.org(), "Acme, Inc., Sales");
        assert!(card.text("NOTE").contains("likes tea"));
        let back = from_card(&card).unwrap();
        assert_eq!(back["givenName"], "Ann");
        assert_eq!(back["surname"], "Lee");
        assert_eq!(back["mobilePhone"], "+1 555 0100");
        assert_eq!(back["businessPhones"][0], "+1 555 0101");
        assert_eq!(back["companyName"], "Acme, Inc.");
        assert_eq!(back["department"], "Sales");
        assert_eq!(back["businessAddress"]["city"], "Springfield");
        assert_eq!(back["homeAddress"]["city"], "", "cleared fields are sent cleared");
        assert_eq!(back["emailAddresses"][1]["address"], "ann@home.example");
    }

    #[test]
    fn more_fields() {
        let g = json!({
            "id": "AAMk2", "displayName": "Dr. Bo Chan Jr.", "givenName": "Bo", "surname": "Chan", "title": "Dr.", "generation": "Jr.",
            "nickName": "Bobo", "birthday": "1980-03-15T00:00:00Z", "businessHomePage": "https://chan.example",
            "spouseName": "Al", "children": ["Cy", "Di"], "imAddresses": ["sip:bo@chan.example"], "emailAddresses": [], "businessPhones": [], "homePhones": []
        });
        let card = vcard::parse(&stored(&g).unwrap().data).unwrap();
        assert_eq!(card.name_parts()[0], "Dr.");
        assert_eq!(card.name(), "Dr. Bo Chan Jr.");
        assert_eq!(card.birthday(), "1980-03-15");
        assert_eq!(card.fields("X-ABRELATEDNAMES").len(), 3);
        let back = from_card(&card).unwrap();
        assert_eq!(back["title"], "Dr.");
        assert_eq!(back["generation"], "Jr.");
        assert_eq!(back["nickName"], "Bobo");
        assert_eq!(back["birthday"], "1980-03-15T00:00:00Z");
        assert_eq!(back["businessHomePage"], "https://chan.example");
        assert_eq!(back["spouseName"], "Al");
        assert_eq!(back["children"][1], "Di");
        assert_eq!(back["imAddresses"][0], "sip:bo@chan.example");
    }

    #[test]
    fn limits() {
        let mut c = Card::new("x", "Too Many");
        c.set_list("EMAIL", &[(vec![], "a@x.example".into()), (vec![], "b@x.example".into()), (vec![], "c@x.example".into()), (vec![], "d@x.example".into())]);
        assert!(from_card(&c).is_err());
        assert!(from_card(&Card::new_group("g", "Team")).is_err());
    }
}
