//! Discover and synchronize CalDAV calendars (RFC 4791) and CardDAV address books (RFC
//! 6352). Use RFC 6578 sync tokens where available and ETag listings otherwise. Fetch,
//! store, and delete iCalendar and vCard resources.

pub mod ical;
pub mod contact;
pub mod vcalendar;
pub mod vcard;
pub mod xml;
mod origins;
mod discovery;
pub use discovery::{Discovery, Privileges};
pub use origins::{AllowedOrigins, approved_origin, loopback_host, require_https};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::header::HeaderValue;
use reqwest::{Method, StatusCode};
use std::time::Duration;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Contacts,
    Calendars,
}

impl Kind {
    fn well_known(self) -> &'static str {
        match self {
            Kind::Contacts => "/.well-known/carddav",
            Kind::Calendars => "/.well-known/caldav",
        }
    }
    fn home_set(self) -> &'static str {
        match self {
            Kind::Contacts => "addressbook-home-set",
            Kind::Calendars => "calendar-home-set",
        }
    }
    fn ns(self) -> &'static str {
        match self {
            Kind::Contacts => "urn:ietf:params:xml:ns:carddav",
            Kind::Calendars => "urn:ietf:params:xml:ns:caldav",
        }
    }
    fn collection_type(self) -> &'static str {
        match self {
            Kind::Contacts => "addressbook",
            Kind::Calendars => "calendar",
        }
    }
    fn data(self) -> &'static str {
        match self {
            Kind::Contacts => "address-data",
            Kind::Calendars => "calendar-data",
        }
    }
    fn content_type(self) -> &'static str {
        match self {
            Kind::Contacts => "text/vcard; charset=utf-8",
            Kind::Calendars => "text/calendar; charset=utf-8",
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            Kind::Contacts => "vcf",
            Kind::Calendars => "ics",
        }
    }
}

/// Where to start looking, for providers whose root doesn't lead there.
pub fn preset(host_or_email: &str, kind: Kind) -> Option<String> {
    let domain = host_or_email.rsplit('@').next()?.to_ascii_lowercase();
    let fastmail = ["fastmail.com", "fastmail.fm", "messagingengine.com"];
    let google = ["gmail.com", "googlemail.com", "google.com"];
    if fastmail.iter().any(|d| domain == *d || domain.ends_with(&format!(".{d}"))) {
        return Some(match kind {
            Kind::Contacts => "https://carddav.fastmail.com/".into(),
            Kind::Calendars => "https://caldav.fastmail.com/".into(),
        });
    }
    if matches!(domain.as_str(), "icloud.com" | "me.com" | "mac.com" | "imap.mail.me.com") {
        return Some(match kind {
            Kind::Contacts => "https://contacts.icloud.com/".into(),
            Kind::Calendars => "https://caldav.icloud.com/".into(),
        });
    }
    if google.contains(&domain.as_str()) {
        return Some(google_url(host_or_email, kind));
    }
    None
}

pub fn google_url(user: &str, kind: Kind) -> String {
    let who = if user.contains('@') { user } else { "me" };
    match kind {
        Kind::Contacts => format!("https://www.googleapis.com/carddav/v1/principals/{who}/"),
        Kind::Calendars => format!("https://apidata.googleusercontent.com/caldav/v2/{who}/user"),
    }
}

#[derive(Clone)]
pub enum Auth {
    Basic(String, String),
    Bearer(String),
}

#[derive(Debug, Clone, Default)]
pub struct Collection {
    pub url: String,
    pub name: String,
    pub description: String,
    /// Calendar color (#rrggbb[aa]) if the server keeps one.
    pub color: String,
    /// Changes whenever anything inside changes (CalendarServer ctag).
    pub ctag: String,
    pub sync_token: String,
    /// Supported iCalendar component names. Empty for address books.
    pub components: Vec<String>,
    pub writable: bool,
    pub delegated: bool,
    pub discovery: Discovery,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub url: String,
    pub etag: String,
    pub data: String,
}

/// What changed in a collection since a sync token.
#[derive(Debug, Default)]
pub struct Delta {
    /// Changed or new: (url, etag).
    pub changed: Vec<(String, String)>,
    pub gone: Vec<String>,
    /// The token for next time (none if the server has no sync-collection).
    pub token: Option<String>,
    /// A complete listing authorizes removal of cached resources absent from the response.
    pub complete: bool,
    /// Continue from token before treating this collection as synchronized.
    pub truncated: bool,
}

pub struct Client {
    http: reqwest::Client,
    auth: Auth,
    pub base: Url,
    scopes: Vec<AllowedOrigins>,
}

#[derive(Debug)]
struct Reply {
    etag: Option<String>,
    status: StatusCode,
    body: String,
    url: Url,
}

/// Parse a configured DAV endpoint. A bare host uses HTTPS.
pub fn server_url(base: &str) -> Result<Url> {
    let base = base.trim();
    let full = if base.contains("://") { base.to_string() } else { format!("https://{base}") };
    let mut base = Url::parse(&full).with_context(|| format!("bad server address {base}"))?;
    if !base.path().ends_with('/') && !base.path().contains('.') {
        let p = format!("{}/", base.path());
        base.set_path(&p);
    }
    require_https(&base)?;
    Ok(base)
}

/// Bypass proxies for both HTTP and HTTPS loopback traffic.
/// Remote connections retain the system's HTTPS proxy settings.
/// Largest response read into memory from a calendar, contacts or feed server.
pub const MAX_RESPONSE: usize = 128 << 20;

/// Read a response body, refusing one larger than `limit` bytes before holding it all.
pub async fn read_limited(mut resp: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let too_large = || anyhow!("The server's response is larger than {} MiB", limit >> 20);
    if resp.content_length().is_some_and(|n| n > limit as u64) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub fn service_http(base: &Url) -> Result<reqwest::ClientBuilder> {
    require_https(base)?;
    let builder = reqwest::Client::builder();
    Ok(if base.host_str().is_some_and(loopback_host) {
        builder.https_only(base.scheme() == "https").no_proxy().resolve_to_addrs("localhost", &[
            ([127, 0, 0, 1], 0).into(), ([0, 0, 0, 0, 0, 0, 0, 1], 0).into(),
        ])
    } else {
        builder.https_only(true)
    })
}

impl Client {
    pub fn new(base: &str, auth: Auth) -> Result<Client> {
        Self::with_origins(base, auth, &[], None)
    }

    pub fn with_origins(base: &str, auth: Auth, extra: &[String], shared_scope: Option<AllowedOrigins>) -> Result<Client> {
        let base = server_url(base)?;
        let mut scopes = vec![AllowedOrigins::new(&base, extra)?];
        scopes.extend(shared_scope);
        Ok(Client {
            scopes,
            http: service_http(&base)?
                // Follow redirects explicitly to preserve DAV request methods and bodies.
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(60))
                .user_agent(concat!("thurn/", env!("CARGO_PKG_VERSION")))
                .build()?,
            auth,
            base,
        })
    }

    pub fn url(&self, href: &str) -> Result<Url> {
        let url = self.base.join(href).context("Invalid DAV href")?;
        self.authorize(&url)?;
        Ok(url)
    }

    fn authorize(&self, url: &Url) -> Result<()> {
        for scope in &self.scopes { scope.check(url)?; }
        Ok(())
    }

    async fn send(&self, method: &str, url: Url, depth: Option<&str>, body: Option<String>, extra: &[(&str, String)]) -> Result<Reply> {
        let method = Method::from_bytes(method.as_bytes())?;
        let mut url = url;
        for _ in 0..6 {
            self.authorize(&url)?;
            let req = self.http.request(method.clone(), url.clone());
            let mut req = match &self.auth {
                Auth::Basic(u, p) => req.basic_auth(u, Some(p)),
                Auth::Bearer(t) => req.bearer_auth(t),
            };
            if let Some(d) = depth {
                req = req.header("Depth", d);
            }
            if let Some(b) = &body {
                if !extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("Content-Type")) {
                    req = req.header("Content-Type", HeaderValue::from_static("application/xml; charset=utf-8"));
                }
                req = req.body(b.clone());
            }
            for (k, v) in extra {
                req = req.header(*k, v.as_str());
            }
            let resp = req.send().await.with_context(|| format!("{method} {url}"))?;
            let status = resp.status();
            if method != Method::DELETE && method != Method::POST && method.as_str() != "MOVE" && status.is_redirection()
                && let Some(loc) = resp.headers().get("location").and_then(|l| l.to_str().ok())
            {
                url = url.join(loc)?;
                continue;
            }
            let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok()).map(str::to_owned);
            let bytes = read_limited(resp, MAX_RESPONSE).await.context("Reading DAV response body")?;
            let body = if status == StatusCode::MULTI_STATUS {
                std::str::from_utf8(&bytes).context("Invalid UTF-8 in DAV multistatus")?.to_owned()
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };
            return Ok(Reply { status, body, url, etag });
        }
        bail!("too many redirects from {url}")
    }

    async fn propfind(&self, url: Url, depth: &str, props: &str) -> Result<(Vec<xml::Response>, Url)> {
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><d:propfind xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav" xmlns:cal="urn:ietf:params:xml:ns:caldav" xmlns:cs="http://calendarserver.org/ns/" xmlns:ic="http://apple.com/ns/ical/"><d:prop>{props}</d:prop></d:propfind>"#
        );
        let r = self.send("PROPFIND", url, Some(depth), Some(body), &[]).await?;
        check_multistatus(&r)?;
        let (responses, _) = xml::multistatus(&r.body)?;
        anyhow::ensure!(responses.iter().any(|x| r.url.join(&x.href).is_ok_and(|u| same_resource(&u, &r.url))),
                        "DAV listing omitted the requested resource {}", r.url);
        for response in &responses {
            if let Some(status) = response.status.filter(|s| !(200..300).contains(s)) {
                bail!("DAV listing failed for {} ({status})", response.href);
            }
            if let Some((prop, status)) = response.failed_props.iter().find(|(prop, status)| **status != 404 && !(matches!(prop.as_str(), "owner" | "current-user-privilege-set" | "supported-calendar-component-set") && **status == 403)) {
                bail!("DAV property {prop} failed for {} ({status})", response.href);
            }
        }
        Ok((responses, r.url))
    }

    pub async fn principal(&self, kind: Kind) -> Result<Url> {
        let prop = "<d:current-user-principal/>";
        let mut tries = vec![self.base.clone()];
        if let Ok(w) = self.base.join(kind.well_known()) {
            tries.push(w);
        }
        // Report the configured endpoint's error when discovery also fails.
        let mut first: Option<anyhow::Error> = None;
        // Some servers expose the principal directly at the configured URL.
        let mut answered_at = None;
        for url in tries {
            match self.propfind(url.clone(), "0", prop).await {
                Ok((rs, at)) => {
                    if let Some(h) = rs.iter().find_map(|r| r.hrefs.get("current-user-principal")?.first().cloned()) {
                        return Ok(at.join(&h)?);
                    }
                    answered_at.get_or_insert(at);
                }
                Err(e) if e.is::<origins::UnapprovedOrigin>() => return Err(e),
                Err(e) => {
                    first.get_or_insert(e);
                }
            }
        }
        if let Some(at) = answered_at {
            return Ok(at);
        }
        Err(first.unwrap_or_else(|| anyhow!("no principal found")))
    }

    /// The URLs holding the user's address books or calendars.
    pub async fn homes(&self, kind: Kind) -> Result<Vec<Url>> {
        let principal = self.principal(kind).await?;
        self.principal_homes(kind, principal).await
    }

    async fn principal_homes(&self, kind: Kind, principal: Url) -> Result<Vec<Url>> {
        let (rs, at) = self
            .propfind(principal, "0", &format!("<{p}:{h}/>", p = if kind == Kind::Contacts { "card" } else { "cal" }, h = kind.home_set()))
            .await?;
        let homes: Vec<Url> = rs
            .iter()
            .flat_map(|r| r.hrefs.get(kind.home_set()).cloned().unwrap_or_default())
            .map(|h| at.join(&h))
            .collect::<Result<_, _>>()?;
        if homes.is_empty() {
            bail!("the server has no {} home for this user", kind.collection_type());
        }
        Ok(homes)
    }

    /// The user's address books or calendars.
    pub async fn collections(&self, kind: Kind) -> Result<Vec<Collection>> {
        let principal = self.principal(kind).await?;
        let homes = self.principal_homes(kind, principal.clone()).await?;
        self.collections_in(kind, homes, Some(&principal)).await
    }

    /// Discover delegated calendars through the CalendarServer read and write proxy properties.
    pub async fn delegated(&self) -> Result<Vec<(String, Vec<Collection>)>> {
        let principal = self.principal(Kind::Calendars).await?;
        let (rs, at) = self.propfind(principal, "0", "<cs:calendar-proxy-read-for/><cs:calendar-proxy-write-for/>").await?;
        let mut out = vec![];
        for prop in ["calendar-proxy-read-for", "calendar-proxy-write-for"] {
            anyhow::ensure!(rs.iter().any(|r| r.props.contains_key(prop) || r.failed_props.get(prop) == Some(&404)), "DAV listing omitted {prop}");
        }
        for (prop, write) in [("calendar-proxy-write-for", true), ("calendar-proxy-read-for", false)] {
            for h in rs.iter().flat_map(|r| r.hrefs.get(prop).cloned().unwrap_or_default()) {
                let who = at.join(&h)?;
                let (rs2, at2) = self.propfind(who.clone(), "0", "<d:displayname/><cal:calendar-home-set/>").await?;
                let name = rs2.iter().find_map(|r| r.props.get("displayname").cloned()).filter(|n| !n.is_empty()).unwrap_or_else(|| who.path().trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string());
                let homes: Vec<Url> = rs2.iter().flat_map(|r| r.hrefs.get("calendar-home-set").cloned().unwrap_or_default()).map(|x| at2.join(&x)).collect::<Result<_, _>>()?;
                anyhow::ensure!(!homes.is_empty(), "Missing delegated calendar home for {who}");
                let mut cols = self.collections_in(Kind::Calendars, homes, None).await?;
                for c in &mut cols {
                    c.writable &= write;
                    c.discovery.proxy_readonly = !write;
                }
                out.push((name, cols));
            }
        }
        Ok(out)
    }

    /// The address books or calendars in these homes.
    async fn collections_in(&self, kind: Kind, homes: Vec<Url>, principal: Option<&Url>) -> Result<Vec<Collection>> {
        let props = "<d:owner/><d:resourcetype/><d:displayname/><cs:getctag/><d:sync-token/><cal:supported-calendar-component-set/><ic:calendar-color/><card:addressbook-description/><cal:calendar-description/><d:current-user-privilege-set/>";
        let mut out = vec![];
        for home in homes {
            let (rs, at) = self.propfind(home, "1", props).await?;
            let parent = rs.iter().find(|r| at.join(&r.href).is_ok_and(|u| same_resource(&u, &at)))
                .context("Missing DAV home")?;
            for r in &rs {
                anyhow::ensure!(r.props.contains_key("resourcetype"), "DAV listing omitted the resource type for {}", r.href);
                if !r.types.iter().any(|t| t == kind.collection_type()) {
                    continue;
                }
                let url = at.join(&r.href)?;
                self.authorize(&url)?;
                let discovery = self.discovery(principal, &at, parent, r, &url);
                let url = url.to_string();
                let p = |k: &str| r.props.get(k).cloned().unwrap_or_default();
                let name = Some(p("displayname")).filter(|n| !n.is_empty()).unwrap_or_else(|| {
                    url.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
                });
                let description = Some(p("addressbook-description")).filter(|d| !d.is_empty()).unwrap_or_else(|| p("calendar-description"));
                out.push(Collection {
                    url,
                    name,
                    description,
                    color: p("calendar-color"),
                    ctag: p("getctag"),
                    sync_token: p("sync-token"),
                    components: r.components.clone(),
                    delegated: discovery.owned == Some(false) || discovery.owner_status == Some(403),
                    writable: discovery.privileges.status != Some(403) &&
                        (discovery.privileges.allows("write-content") != Some(false) || discovery.privileges.allows("bind") == Some(true)),
                    discovery,
                });
            }
        }
        Ok(out)
    }

    /// Use the sync token for incremental changes. Without server support, fall back to a full
    /// ETag listing.
    pub async fn sync_step(&self, collection: &str, token: Option<&str>) -> Result<Delta> {
        let url = self.url(collection)?;
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><d:sync-collection xmlns:d="DAV:"><d:sync-token>{}</d:sync-token><d:sync-level>1</d:sync-level><d:prop><d:getetag/></d:prop></d:sync-collection>"#,
            xml::escape(token.unwrap_or(""))
        );
        let r = self.send("REPORT", url.clone(), Some("0"), Some(body), &[]).await?;
        if r.status.as_u16() == 207 {
            return self.sync_report(&r, token.is_none());
        }
        if !report_fallback(r.status) {
            check(&r)?;
            bail!("Expected a DAV multistatus for {collection}, received {}", r.status);
        }
        if token.is_some() && matches!(r.status.as_u16(), 403 | 409 | 412) {
            log::info!("DAV: sync token for {collection} expired; listing it again");
        }
        self.listing(collection).await
    }

    pub async fn listing(&self, collection: &str) -> Result<Delta> {
        let (rs, at) = self.propfind(self.url(collection)?, "1", "<d:getetag/><d:resourcetype/>").await?;
        self.etag_listing(rs, &at)
    }

    /// A full listing from a validated Depth 1 PROPFIND of a collection.
    fn etag_listing(&self, rs: Vec<xml::Response>, at: &Url) -> Result<Delta> {
        let mut seen = std::collections::HashSet::new();
        let mut d = Delta { complete: true, ..Default::default() };
        let mut listed_self = false;
        for x in rs {
            let u = member_url(at,&x.href)?;
            self.authorize(&u)?;
            anyhow::ensure!(seen.insert(u.clone()), "Duplicate DAV listing record for {u}");
            anyhow::ensure!(x.status.is_none_or(|s| (200..300).contains(&s)), "DAV listing failed for {u}");
            if same_resource(&u, at) {
                anyhow::ensure!(x.types.iter().any(|t| t == "collection"), "DAV listing did not confirm the collection at {u}");
                listed_self = true;
                continue;
            }
            if x.types.iter().any(|t| t == "collection") {
                continue;
            }
            let etag = x.props.get("getetag").filter(|e| !e.is_empty()).with_context(|| format!("Missing DAV ETag for {u}"))?;
            d.changed.push((u.to_string(), etag.clone()));
        }
        anyhow::ensure!(listed_self, "DAV listing omitted the collection {at}");
        Ok(d)
    }

    fn sync_report(&self, r: &Reply, complete: bool) -> Result<Delta> {
        let (rs, tok) = xml::multistatus(&r.body)?;
        anyhow::ensure!(tok.as_deref().is_some_and(|t| !t.trim().is_empty()), "Missing DAV sync token");
        let mut seen = std::collections::HashSet::new();
        let mut d = Delta { token: tok, complete, ..Default::default() };
        for x in rs {
            let u = member_url(&r.url,&x.href)?;
            self.authorize(&u)?;
            anyhow::ensure!(seen.insert(u.clone()), "Duplicate DAV sync record for {u}");
            if let Some((prop, status)) = x.failed_props.iter().find(|(_, status)| **status != 404) {
                bail!("DAV property {prop} failed for {u} ({status})");
            }
            if x.status == Some(507) && same_resource(&u, &r.url) {
                d.truncated = true;
                d.complete = false;
                continue;
            }
            if let Some(status) = x.status.filter(|s| *s != 404 && !(200..300).contains(s)) { bail!("DAV sync failed for {u} ({status})"); }
            if same_resource(&u, &r.url) {
                anyhow::ensure!(x.status != Some(404), "DAV collection disappeared during sync");
                continue;
            }
            if x.status == Some(404) {
                d.gone.push(u.to_string());
            } else {
                let etag = x.props.get("getetag").filter(|e| !e.is_empty()).with_context(|| format!("Missing DAV ETag for {u}"))?;
                d.changed.push((u.to_string(), etag.clone()));
            }
        }
        Ok(d)
    }

    /// Fetches the objects at `urls` (all in `collection`).
    pub async fn fetch(&self, kind: Kind, collection: &str, urls: &[String]) -> Result<Vec<Item>> {
        let (items, gone) = self.fetch_changes(kind, collection, urls).await?;
        anyhow::ensure!(gone.is_empty(), "DAV object disappeared during fetch");
        Ok(items)
    }

    /// Return every requested object or its explicit resource-level 404.
    pub async fn fetch_changes(&self, kind: Kind, collection: &str, urls: &[String]) -> Result<(Vec<Item>, Vec<String>)> {
        let mut gone = Vec::new();
        let mut out = vec![];
        let prefix = if kind == Kind::Contacts { "card" } else { "cal" };
        let report = if kind == Kind::Contacts { "addressbook-multiget" } else { "calendar-multiget" };
        let collection = self.url(collection)?;
        for chunk in urls.chunks(100) {
            let requested = chunk.iter().map(|u| self.url(u)).collect::<Result<Vec<_>>>()?;
            let hrefs: String = requested.iter().map(|u| {
                let href = if u.origin() == collection.origin() { &u[url::Position::BeforePath..url::Position::AfterQuery] } else { u.as_str() };
                format!("<d:href>{}</d:href>", xml::escape(href))
            }).collect();
            let body = format!(
                r#"<?xml version="1.0" encoding="utf-8"?><{prefix}:{report} xmlns:d="DAV:" xmlns:{prefix}="{ns}"><d:prop><d:getetag/><{prefix}:{data}/></d:prop>{hrefs}</{prefix}:{report}>"#,
                ns = kind.ns(),
                data = kind.data()
            );
            let r = self.send("REPORT", collection.clone(), Some("1"), Some(body), &[]).await?;
            let (items, missing) = multiget_result(kind, &r, &requested)?;
            out.extend(items);
            gone.extend(missing);
        }
        Ok((out, gone))
    }

    /// Use create-only semantics without an ETag. Supplying an ETag permits replacement only of
    /// that version.
    pub async fn put(&self, kind: Kind, url: &str, data: &str, etag: Option<&str>) -> Result<Option<String>> {
        let cond = match etag {
            Some(e) => ("If-Match", e.to_string()),
            None => ("If-None-Match", "*".to_string()),
        };
        let headers = [("Content-Type", kind.content_type().into()), cond];
        let reply = self.send("PUT", self.url(url)?, None, Some(data.into()), &headers).await?;
        if reply.status == StatusCode::PRECONDITION_FAILED {
            bail!("{url} was changed elsewhere; sync and try again");
        }
        check(&reply)?;
        Ok(reply.etag)
    }

    /// Move one version within a DAV origin. Never replace an existing
    /// resource or follow a redirect for either side of the operation.
    pub async fn move_resource(&self, source:&str, destination:&str, etag:&str) -> Result<()> {
        let from = self.url(source)?;
        let to = self.url(destination)?;
        anyhow::ensure!(from.origin()==to.origin() && from!=to && !etag.is_empty() && etag!="*", "Invalid DAV move");
        let reply=self.send("MOVE", from, None, None,
            &[("Destination",to.to_string()),("Overwrite","F".into()),("If-Match",etag.into())]).await?;
        anyhow::ensure!(reply.status!=StatusCode::PRECONDITION_FAILED,"Source changed or destination already exists");
        check(&reply)?;
        anyhow::ensure!(reply.status==StatusCode::CREATED,"Unconfirmed DAV move");
        Ok(())
    }

    /// A fresh URL for a new object in `collection`.
    pub fn new_url(&self, kind: Kind, collection: &str, uid: &str) -> Result<String> {
        let safe: String = uid.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
        let mut c = collection.to_string();
        if !c.ends_with('/') {
            c.push('/');
        }
        Ok(self.url(&c)?.join(&format!("{safe}.{}", kind.extension()))?.to_string())
    }

    /// Request the DAV ACL and CalendarServer sharing extension. Only this
    /// collection is queried and mutation never replaces an entire ACL.
    pub async fn calendar_permissions(&self, href: &str) -> Result<String> {
        let url = self.url(href)?;
        let body = r#"<d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/"><d:prop><d:acl/><cs:invite/><cs:allowed-sharing-modes/></d:prop></d:propfind>"#;
        let reply = self.send("PROPFIND", url.clone(), Some("0"), Some(body.into()), &[]).await?;
        check(&reply)?;
        anyhow::ensure!(same_resource(&url, &reply.url), "Calendar location changed");
        Ok(reply.body)
    }

    pub async fn change_calendar_invite(&self, href: &str, person: &str, write: Option<bool>) -> Result<()> {
        let href_xml = format!("<d:href>{}</d:href>", xml::escape(person));
        let action = match write {
            Some(edit) => format!("<cs:set>{href_xml}{}</cs:set>", if edit { "<cs:read-write/>" } else { "" }),
            None => format!("<cs:remove>{href_xml}</cs:remove>"),
        };
        let body = format!(r#"<cs:share xmlns:cs="http://calendarserver.org/ns/" xmlns:d="DAV:">{action}</cs:share>"#);
        let reply = self.send("POST", self.url(href)?, None, Some(body), &[]).await?;
        check(&reply)?;
        if reply.status == StatusCode::MULTI_STATUS { check_multistatus(&reply)?; }
        Ok(())
    }

    /// Discover writable homes independently of whether they contain calendars yet.
    pub async fn calendar_homes(&self) -> Result<Vec<String>> {
        let mut out = vec![];
        for home in self.homes(Kind::Calendars).await? {
            let (rows, home) = self.propfind(home, "0", "<d:current-user-privilege-set/>").await?;
            let parent = rows.iter().find(|r| home.join(&r.href).is_ok_and(|u| same_resource(&home, &u))).context("Missing calendar home")?;
            let rights = Privileges::from_response(parent);
            if matches!(rights.status, None | Some(404)) && rights.allows("bind") != Some(false) {
                out.push(home.to_string());
            }
        }
        Ok(out)
    }

    pub async fn make_calendar(&self, selected: Option<&str>, name: &str, color: &str, component: &str) -> Result<String> {
        anyhow::ensure!(matches!(component, "VEVENT" | "VTODO"), "Invalid calendar component");
        let homes = self.calendar_homes().await?;
        let mut home = match (selected, homes.as_slice()) {
            (Some(key), _) if homes.iter().any(|h| h == key) => self.url(key)?,
            (None, [only]) => self.url(only)?,
            (_, []) => anyhow::bail!("No writable calendar home"),
            _ => anyhow::bail!("Choose a current writable calendar home"),
        };
        if !home.path().ends_with('/') { home.path_segments_mut().map_err(|_| anyhow!("Invalid home"))?.push(""); }
        let id = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
        let url = home.join(&format!("{id}/"))?;
        let color = if color.is_empty() { String::new() } else { format!("<ic:calendar-color>{}</ic:calendar-color>", xml::escape(color)) };
        let body = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><cal:mkcalendar xmlns:d="DAV:" xmlns:cal="urn:ietf:params:xml:ns:caldav" xmlns:ic="http://apple.com/ns/ical/"><d:set><d:prop><d:displayname>{}</d:displayname>{color}<cal:supported-calendar-component-set><cal:comp name="{component}"/></cal:supported-calendar-component-set></d:prop></d:set></cal:mkcalendar>"#,
            xml::escape(name)
        );
        let r = self.send("MKCALENDAR", url.clone(), None, Some(body), &[]).await?;
        check(&r)?;
        Ok(url.to_string())
    }

    /// Renames and/or recolors a collection (empty: unchanged).
    pub async fn set_props(&self, url: &str, name: &str, color: &str) -> Result<()> {
        let mut set = String::new();
        if !name.is_empty() {
            set += &format!("<d:displayname>{}</d:displayname>", xml::escape(name));
        }
        if !color.is_empty() {
            set += &format!("<ic:calendar-color>{}</ic:calendar-color>", xml::escape(color));
        }
        if set.is_empty() {
            return Ok(());
        }
        let body = format!(r#"<?xml version="1.0" encoding="utf-8"?><d:propertyupdate xmlns:d="DAV:" xmlns:ic="http://apple.com/ns/ical/"><d:set><d:prop>{set}</d:prop></d:set></d:propertyupdate>"#);
        let r = self.send("PROPPATCH", self.url(url)?, None, Some(body), &[]).await?;
        check_property_update(&r, &[("displayname", name), ("calendar-color", color)])
    }

    /// POST an RFC 6638 VFREEBUSY request to the scheduling outbox. Return each recipient with
    /// the server’s iCalendar reply.
    pub async fn free_busy(&self, ics: &str, originator: &str, recipients: &[String]) -> Result<Vec<(String, String)>> {
        let principal = self.principal(Kind::Calendars).await?;
        let (rs, at) = self.propfind(principal, "0", "<cal:schedule-outbox-URL/>").await?;
        let outbox = rs.iter().find_map(|r| r.hrefs.get("schedule-outbox-URL")?.first().cloned()).context("this server doesn't answer free/busy questions")?;
        let url = at.join(&outbox)?;
        let mut extra = vec![("Content-Type", "text/calendar; charset=utf-8".to_string()), ("Originator", format!("mailto:{originator}"))];
        for r in recipients {
            extra.push(("Recipient", format!("mailto:{r}")));
        }
        let r = self.send("POST", url, None, Some(ics.to_string()), &extra).await?;
        check(&r)?;
        Ok(xml::schedule_response(&r.body))
    }

    /// Deletes a whole collection (a calendar or address book) on the server.
    pub async fn delete_collection(&self, url: &str) -> Result<()> {
        let r = self.send("DELETE", self.url(url)?, None, None, &[("Schedule-Reply", "F".to_string())]).await?;
        if !r.status.is_success() && r.status != StatusCode::NOT_FOUND {
            bail!("DELETE {url}: {}", r.status);
        }
        Ok(())
    }

    pub async fn delete(&self, url: &str, etag: Option<&str>) -> Result<()> {
        // Suppress server-generated scheduling replies under RFC 6638.
        let mut extra: Vec<(&str, String)> = vec![("Schedule-Reply", "F".to_string())];
        if let Some(e) = etag {
            extra.push(("If-Match", e.to_string()));
        }
        let r = self.send("DELETE", self.url(url)?, None, None, &extra).await?;
        if r.status == StatusCode::PRECONDITION_FAILED {
            bail!("{url} was changed elsewhere; sync and try again");
        }
        if !r.status.is_success() && r.status != StatusCode::NOT_FOUND {
            bail!("DELETE {url}: {}", r.status);
        }
        Ok(())
    }
}

fn multiget_result(kind: Kind, r: &Reply, requested: &[Url]) -> Result<(Vec<Item>, Vec<String>)> {
    check_multistatus(r)?;
    let mut pending: std::collections::HashSet<_> = requested.iter().collect();
    let mut items = Vec::new();
    let mut gone = Vec::new();
    for x in xml::multistatus(&r.body)?.0 {
        let url = r.url.join(&x.href)?;
        anyhow::ensure!(pending.remove(&url), "Unexpected DAV object {url}");
        if x.status == Some(404) {
            gone.push(url.to_string());
            continue;
        }
        anyhow::ensure!(x.status.is_none_or(|s| (200..300).contains(&s)) && x.failed_props.is_empty(), "DAV object fetch failed for {url}");
        let etag = x.props.get("getetag").filter(|s| !s.is_empty()).with_context(|| format!("Missing ETag for {url}"))?;
        let data = x.props.get(kind.data()).filter(|s| !s.is_empty()).with_context(|| format!("Missing object data for {url}"))?;
        items.push(Item { url: url.to_string(), etag: etag.clone(), data: data.clone() });
    }
    anyhow::ensure!(pending.is_empty(), "DAV multiget omitted {} requested objects", pending.len());
    Ok((items, gone))
}

/// Recognize servers that require a full ETag listing instead of incremental sync.
fn report_fallback(status: StatusCode) -> bool {
    match status.as_u16() {
        401 | 407 | 408 | 429 => false,
        501 => true,
        s => (400..500).contains(&s),
    }
}

/// Resolve relative member names against the collection, including when
/// the server omitted the final slash. Absolute hrefs retain their origin.
fn member_url(collection:&Url,href:&str)->Result<Url>{
    let mut base=collection.clone();
    if !base.path().ends_with('/') {
        base.path_segments_mut().map_err(|_|anyhow::anyhow!("Invalid collection URL"))?.push("");
    }
    Ok(base.join(href)?)
}

fn same_resource(a: &Url, b: &Url) -> bool {
    a.origin() == b.origin() && a.path().trim_end_matches('/') == b.path().trim_end_matches('/') && a.query() == b.query()
}

fn check_property_update(r: &Reply, properties: &[(&str, &str)]) -> Result<()> {
    check(r)?;
    if r.status == StatusCode::MULTI_STATUS {
        let (responses, _) = xml::multistatus(&r.body)?;
        let [response] = responses.as_slice() else {
            bail!("The server returned an incomplete property update for {}", r.url);
        };
        if let Some(status) = response.status.filter(|s| !(200..300).contains(s)) {
            bail!("The server rejected the property update for {} ({status})", r.url);
        }
        for &(property, value) in properties {
            if !value.is_empty() && !response.props.contains_key(property) {
                bail!("The server did not confirm the change to {property} for {}", r.url);
            }
        }
    }
    Ok(())
}

fn check_multistatus(r: &Reply) -> Result<()> {
    check(r)?;
    anyhow::ensure!(r.status == StatusCode::MULTI_STATUS, "Expected DAV multistatus from {}, received {}", r.url, r.status);
    Ok(())
}

fn check(r: &Reply) -> Result<()> {
    match r.status.as_u16() {
        200..=299 => Ok(()),
        401 => bail!("the server refused the sign-in ({}): check the user name and app password", r.url),
        403 => bail!("not allowed: {}", r.url),
        404 => bail!("not found: {}", r.url),
        _ => bail!("{}: DAV request failed ({})", r.url, r.status),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_each_requested_property_in_a_multistatus() {
        let properties = [("displayname", "403"), ("calendar-color", "blue")];
        let mut reply = Reply {
            etag: None,
            status: StatusCode::MULTI_STATUS,
            url: Url::parse("https://example.org/403/").unwrap(),
            body: r#"<d:multistatus xmlns:d="DAV:" xmlns:ic="http://apple.com/ns/ical/"><d:response><d:href>/403/</d:href><d:propstat><d:prop><d:displayname/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat><d:propstat><d:prop><ic:calendar-color/></d:prop><d:status>HTTP/1.1 507 Insufficient Storage</d:status></d:propstat></d:response></d:multistatus>"#.into(),
        };
        assert!(check_property_update(&reply, &properties).unwrap_err().to_string().contains("calendar-color"));
        reply.body = reply.body.replace("507 Insufficient Storage", "200 OK");
        check_property_update(&reply, &properties).unwrap();
        reply.body.clear();
        assert!(check_property_update(&reply, &properties).is_err());
    }

    #[test]
    fn task_report_handles_collection_and_escaped_relative_members() {
        let origin="https://p42-caldav.icloud.com/123/calendars/My%20Tasks";
        let c=Client::new(origin,Auth::Bearer("fixture".into())).unwrap();
        let body=format!("<multistatus xmlns='DAV:'><response><href>{origin}/</href><status>HTTP/1.1 200 OK</status></response><response><href>one%20two.ics</href><propstat><prop><getetag>v1</getetag></prop><status>HTTP/1.1 200 OK</status></propstat></response><response><href>{origin}/gone.ics</href><status>HTTP/1.1 404 Gone</status></response><sync-token>next</sync-token></multistatus>");
        let mut reply=Reply{etag:None,status:StatusCode::MULTI_STATUS,url:origin.parse().unwrap(),body};
        let delta=c.sync_report(&reply,false).unwrap();
        assert_eq!(delta.changed,[(format!("{origin}/one%20two.ics"),"v1".into())]);
        assert_eq!(delta.gone,[format!("{origin}/gone.ics")]);
        reply.body=reply.body.replace("p42-caldav.icloud.com","p42-caldav.icloud.com.invalid");
        assert!(c.sync_report(&reply,false).is_err());
    }

    #[test]
    fn incomplete_sync_reports_never_become_a_full_listing() {
        let c = Client::new("https://dav.example.test/book/", Auth::Bearer("test".into())).unwrap();
        let read = |records: &str| {
            let r = Reply { etag: None, status: StatusCode::MULTI_STATUS, url: c.base.clone(),
                body: format!("<multistatus xmlns='DAV:'>{records}</multistatus>") };
            c.sync_report(&r, true)
        };
        let token = "<sync-token>next</sync-token>";
        assert!(read(token).unwrap().complete);
        assert!(read("").is_err());
        let partial = "<response><href>/book/</href><status>HTTP/1.1 507 Partial</status></response>";
        let page = read(&format!("{partial}{token}")).unwrap();
        assert!(page.truncated && !page.complete);
        assert_eq!(page.token.as_deref(), Some("next"));
        assert!(read(partial).is_err());
        assert!(read(&format!("{partial}<sync-token> </sync-token>")).is_err());
        assert!(read(&format!("{}{token}", partial.replace("/book/", "/book/a"))).is_err());
        assert!(read(&format!("{}{token}", partial.replace("507", "404"))).is_err());
        assert!(read(&format!("{}{token}", partial.replace("/book/", "/book/a").replace("507", "500"))).is_err());
        assert!(read(&format!("{}{token}", partial.replace("/book/", "https://elsewhere.test/").replace("507", "404"))).is_err());
        assert!(read(&format!("<response><href>a</href><propstat><prop><getetag/></prop><status>HTTP/1.1 404 Missing</status></propstat></response>{token}")).is_err());
        let gone = "<response><href>a</href><status>HTTP/1.1 404 Gone</status></response>";
        assert!(read(&format!("{gone}{gone}{token}")).is_err());
        assert_eq!(read(&format!("{gone}{token}")).unwrap().gone, [c.base.join("a").unwrap().to_string()]);
    }

    /// A local server answering REPORT and PROPFIND with fixed replies.
    fn serve(report: u16, propfind: (u16, &'static str)) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut first, mut line, mut length) = (String::new(), String::new(), 0);
                reader.read_line(&mut first).unwrap();
                let mut depth = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("depth:") { depth = v.trim().into(); }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    line.clear();
                }
                let mut request = vec![0; length];
                reader.read_exact(&mut request).unwrap();
                if first.starts_with("REPORT") {
                    assert_eq!(depth, "0");
                    assert!(String::from_utf8_lossy(&request).contains("<d:sync-level>1</d:sync-level>"));
                } else if String::from_utf8_lossy(&request).contains("getetag") {
                    assert_eq!(depth, "1");
                }
                let (status, body) = if first.starts_with("REPORT") { (report, "") } else { propfind };
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        format!("http://{addr}/book/")
    }

    /// A response is refused once it passes the limit, whether or not it declares its length.
    #[tokio::test]
    async fn oversized_responses_are_refused() {
        let respond = |reply: Vec<u8>| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(&reply);
            });
            format!("http://{addr}/")
        };
        let get = |url: String| async move { reqwest::get(url).await.unwrap() };
        let declared = respond(b"HTTP/1.1 200 OK\r\nContent-Length: 2000000000\r\n\r\nabc".to_vec());
        let err = read_limited(get(declared).await, 1 << 20).await.unwrap_err();
        assert!(err.to_string().contains("larger than 1 MiB"), "{err}");
        let mut chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for _ in 0..40 {
            chunked.extend_from_slice(format!("{:x}\r\n", 64 << 10).as_bytes());
            chunked.extend(std::iter::repeat_n(b'x', 64 << 10));
            chunked.extend_from_slice(b"\r\n");
        }
        chunked.extend_from_slice(b"0\r\n\r\n");
        assert!(read_limited(get(respond(chunked)).await, 1 << 20).await.is_err());
        let small = respond(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_vec());
        assert_eq!(read_limited(get(small).await, 1 << 20).await.unwrap(), b"abc");
    }

    /// Google can return 404 for current-user-principal even when the configured principal URL
    /// works.
    #[tokio::test]
    async fn an_answering_address_without_a_named_principal_is_the_principal() {
        let google = "<multistatus xmlns='DAV:'><response><href>/book/</href><propstat><status>HTTP/1.1 404 Not Found</status><prop><current-user-principal/></prop></propstat></response></multistatus>";
        let url = serve(207, (207, google));
        let c = Client::new(&url, Auth::Bearer("t".into())).unwrap();
        assert_eq!(c.principal(Kind::Calendars).await.unwrap().as_str(), url);
        let named = "<multistatus xmlns='DAV:'><response><href>/book/</href><propstat><prop><current-user-principal><href>/principals/me/</href></current-user-principal></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>";
        let url = serve(207, (207, named));
        let c = Client::new(&url, Auth::Bearer("t".into())).unwrap();
        assert!(c.principal(Kind::Calendars).await.unwrap().as_str().ends_with("/principals/me/"));
        // Preserve the initial failure if fallback discovery finds nothing.
        let url = serve(207, (401, ""));
        let c = Client::new(&url, Auth::Bearer("t".into())).unwrap();
        let e = format!("{:#}", c.principal(Kind::Calendars).await.unwrap_err());
        assert!(!e.contains("well-known"), "{e}");
    }

    #[tokio::test]
    async fn unsupported_sync_reports_fall_back_to_a_validated_listing() {
        let listing = "<multistatus xmlns='DAV:'><response><href>/book/</href><propstat><prop><resourcetype><collection/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat></response><response><href>/book/a.vcf</href><propstat><prop><getetag>e1</getetag><resourcetype/></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>";
        for report in [400, 403, 404, 405, 409, 412, 415, 422, 501] {
            let url = serve(report, (207, listing));
            let c = Client::new(&url, Auth::Basic("u".into(), "p".into())).unwrap();
            let d = c.sync_step(&url, Some("old")).await.unwrap();
            assert!(d.complete && d.token.is_none(), "{report}");
            assert_eq!(d.changed, [(format!("{url}a.vcf"), "e1".to_string())], "{report}");
        }
        // Preserve cached resources after transient errors or authentication failures.
        for report in [401, 408, 429, 500, 502, 503] {
            let url = serve(report, (207, listing));
            let c = Client::new(&url, Auth::Basic("u".into(), "p".into())).unwrap();
            assert!(c.sync_step(&url, None).await.is_err(), "{report}");
        }
        for propfind in [(404, ""), (401, ""), (503, ""), (207, "<multistatus xmlns='DAV:'/>")] {
            let url = serve(404, propfind);
            let c = Client::new(&url, Auth::Basic("u".into(), "p".into())).unwrap();
            assert!(c.sync_step(&url, None).await.is_err(), "{propfind:?}");
        }
    }

    #[test]
    fn fallback_listing_is_validated_on_its_own() {
        let c = Client::new("https://dav.example.test/book/", Auth::Bearer("test".into())).unwrap();
        let read = |records: &str| {
            let (rs, _) = xml::multistatus(&format!("<multistatus xmlns='DAV:'>{records}</multistatus>")).unwrap();
            c.etag_listing(rs, &c.base)
        };
        let me = "<response><href>/book/</href><propstat><prop><resourcetype><collection/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat></response>";
        let card = "<response><href>a</href><propstat><prop><getetag>e1</getetag></prop><status>HTTP/1.1 200 OK</status></propstat></response>";
        assert_eq!(read(&format!("{me}{card}")).unwrap().changed.len(), 1);
        assert!(read(me).unwrap().complete);
        assert!(read(card).is_err());
        assert!(read(&format!("{me}{card}{card}")).is_err());
        assert!(read(&format!("{me}{}", card.replace("<getetag>e1</getetag>", ""))).is_err());
        assert!(read(&format!("{me}<response><href>b</href><status>HTTP/1.1 500 Broken</status></response>")).is_err());
        assert!(read(&format!("{me}<response><href>https://other.example.test/b</href><propstat><prop><getetag>e</getetag></prop><status>HTTP/1.1 200 OK</status></propstat></response>")).is_err());
    }

    #[test]
    fn shared_credentials_require_both_origin_lists() {
        let base = "https://dav.example.test";
        let other = AllowedOrigins::new(&server_url(base).unwrap(), &["https://contacts.example.test".into(), "https://common.example.test".into()]).unwrap();
        let client = Client::with_origins(base, Auth::Bearer("test".into()), &["https://cal.example.test".into(), "https://common.example.test".into()], Some(other)).unwrap();
        assert!(client.url("https://common.example.test/book").is_ok());
        assert!(client.url("https://contacts.example.test/book").is_err());
        assert!(client.url("https://cal.example.test/book").is_err());
    }

    #[test]
    fn multiget_requires_data_or_an_explicit_resource_deletion() {
        let base = Url::parse("https://dav.example.test/book/").unwrap();
        let requested = [base.join("a").unwrap(), base.join("b").unwrap()];
        let card = "<response><href>a</href><propstat><status>HTTP/1.1 200 OK</status><prop><getetag>v1</getetag><C:address-data>card</C:address-data></prop></propstat></response>";
        let gone = "<response><href>b</href><status>HTTP/1.1 404 Gone</status></response>";
        let missing_property = "<response><href>b</href><propstat><prop><C:address-data/></prop><status>HTTP/1.1 404 Missing</status></propstat></response>";
        let read = |records: &str| {
            let r = Reply { etag: None, url: base.clone(), status: StatusCode::MULTI_STATUS,
                body: format!("<multistatus xmlns='DAV:' xmlns:C='urn:ietf:params:xml:ns:carddav'>{records}</multistatus>") };
            multiget_result(Kind::Contacts, &r, &requested)
        };
        let (items, deleted) = read(&format!("{card}{gone}")).unwrap();
        assert_eq!(items[0].data, "card");
        assert_eq!(deleted, [requested[1].to_string()]);
        assert!(read(card).is_err());
        assert!(read(&format!("{card}{card}{gone}")).is_err());
        assert!(read(&format!("{card}{missing_property}")).is_err());
        assert!(read(&format!("{}{gone}", card.replace("<getetag>v1</getetag>", ""))).is_err());
    }

    #[tokio::test]
    async fn rejects_unapproved_destinations_before_sending() {
        let c = Client::with_origins("https://dav.example.test", Auth::Bearer("test".into()), &["https://storage.example.test:8443".into()], None).unwrap();
        assert!(c.url("https://storage.example.test:8443/book").is_ok());
        for target in ["http://dav.example.test/book", "https://dav.example.test:8443/book", "https://other.example.test/book"] {
            assert!(c.url(target).is_err());
            assert!(c.put(Kind::Contacts, target, "card", None).await.unwrap_err().is::<origins::UnapprovedOrigin>());
            // Redirects and discovery both pass their resolved URL to send.
            assert!(c.send("PROPFIND", c.base.join(target).unwrap(), Some("0"), None, &[]).await.unwrap_err().is::<origins::UnapprovedOrigin>());
        }
    }

    #[test]
    fn bare_host_is_https() {
        let c = Client::new("carddav.fastmail.com", Auth::Basic("u".into(), "p".into())).unwrap();
        assert_eq!(c.base.as_str(), "https://carddav.fastmail.com/");
        let c = Client::new(" http://127.0.0.1:31232 ", Auth::Basic("u".into(), "p".into())).unwrap();
        assert_eq!(c.base.as_str(), "http://127.0.0.1:31232/");
    }

    #[test]
    fn presets() {
        assert_eq!(preset("a@fastmail.com", Kind::Contacts).as_deref(), Some("https://carddav.fastmail.com/"));
        assert!(preset("a@gmail.com", Kind::Calendars).unwrap().contains("a@gmail.com"));
        for address in ["a@ICLOUD.com", "a@me.com", "a@mac.com", "imap.mail.me.com"] {
            assert_eq!(preset(address, Kind::Contacts).as_deref(), Some("https://contacts.icloud.com/"));
            assert_eq!(preset(address, Kind::Calendars).as_deref(), Some("https://caldav.icloud.com/"));
        }
        assert!(preset("a@other.icloud.com", Kind::Contacts).is_none());
        assert!(preset("a@example.org", Kind::Contacts).is_none());
    }
}
