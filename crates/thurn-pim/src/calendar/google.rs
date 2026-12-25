//! Google CalendarList membership and ACLs are distinct from CalDAV data access.
use super::*;
use anyhow::ensure;
use permissions::segment;
use serde_json::{Value, json};

const API: &str = "https://www.googleapis.com/calendar/v3/";
const LIST: &str = "users/me/calendarList";

pub(super) struct Api {
    base: &'static str,
    http: reqwest::Client,
    token: String,
    gate: Option<thurn_net::request_gate::Gate>,
}

pub(super) fn id(href: &str) -> Result<String> {
    let url = reqwest::Url::parse(href)?;
    ensure!(
        url.scheme() == "https" && matches!(url.host_str(), Some("apidata.googleusercontent.com" | "www.googleapis.com")),
        "Unexpected Google calendar server"
    );
    let raw = url
        .path()
        .trim_end_matches('/')
        .strip_prefix("/caldav/v2/")
        .and_then(|s| s.strip_suffix("/events"))
        .context("Unknown Google calendar location")?;
    ensure!(!raw.contains('/'), "Invalid calendar identifier");
    // Decode percent escapes without interpreting '+' as a space.
    let id = reqwest::Url::parse(&format!("https://example.invalid/?id={}", raw.replace('+', "%2B").replace('&', "%26")))?
        .query_pairs()
        .next()
        .context("Missing calendar ID")?
        .1
        .into_owned();
    segment(&id)?;
    Ok(id)
}

/// Google's explanation for a refused request. Its wording is the server's, so
/// callers must classify the failure by status and never by this text.
#[derive(Debug)]
pub(super) struct Refusal(String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

fn refusal(service: &str, status: reqwest::StatusCode, body: &[u8]) -> String {
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    let error = &body["error"];
    // The current format puts the reason in details, the older one in errors.
    let rows = |key: &str| error[key].as_array().map(Vec::as_slice).unwrap_or_default();
    let reasons: Vec<&str> = rows("details").iter().chain(rows("errors")).filter_map(|r| r["reason"].as_str()).collect();
    let has = |known: &[&str]| reasons.iter().any(|r| known.contains(r));
    if has(&["SERVICE_DISABLED", "accessNotConfigured"]) {
        let project = rows("details").iter().find_map(|d| d["metadata"]["consumer"].as_str()?.strip_prefix("projects/"))
            .filter(|p| !p.is_empty() && p.len() <= 64 && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
            .map(|p| format!(" {p}")).unwrap_or_default();
        return format!("The Google {service} API is turned off for the Google Cloud project{project} behind this sign-in. \
            Its owner must enable the API there. This can take a few minutes to apply");
    }
    if has(&["ACCESS_TOKEN_SCOPE_INSUFFICIENT", "insufficientPermissions"]) {
        return format!("This account's sign-in doesn't allow access to Google {service}. Sign in again and allow it");
    }
    let message: String = error["message"].as_str().unwrap_or_default().chars()
        .map(|c| if c.is_control() { ' ' } else { c }).take(300).collect();
    if message.trim().is_empty() {
        return format!("Google {service} returned {status}. Check access and refresh.");
    }
    format!("Google {service} refused the request: {}", message.trim())
}

fn location(key: &str) -> Result<String> {
    Ok(format!("https://apidata.googleusercontent.com/caldav/v2/{}/events/", segment(key)?))
}

impl Api {
    pub(super) async fn new(acct: &Account, paths: &Paths) -> Result<Self> {
        ensure!(google_dav(acct), "Choose a Google calendar account");
        let dav = acct.cal.as_ref().filter(|d| d.enabled != Some(false)).context("Enable calendars first")?;
        let cfg;
        let source = if let Some(key) = &dav.oauth_account {
            cfg = Config::load(&paths.config_file)?;
            cfg.account(key)?
        } else {
            acct
        };
        ensure!(source.oauth_provider() == Some(crate::config::Provider::Google), "Use Google sign-in to manage calendars");
        ensure!(dav.password.is_none() && dav.password_cmd.is_none(), "Use Google sign-in to manage calendars");
        crate::config::endpoints::check_bearer(source, dav.url.as_deref().unwrap_or(API), dav, Kind::Calendars)?;
        let token = crate::oauth::access_token(source, paths).await?;
        Self::connect(API,token).map(|g| g.for_account(&source.name))
    }

    pub(super) fn connect(base:&'static str,token:String)->Result<Self> {
        let http = thurn_net::dav::service_http(&reqwest::Url::parse(base)?)?
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(40))
            .build()?;
        Ok(Self { base,http, token, gate: None })
    }

    pub(super) fn for_account(mut self, account: &str) -> Self {
        self.gate = Some(thurn_net::request_gate::Gate::shared("Google",account,""));
        self
    }

    pub(super) async fn request(&self, method: &str, path: &str, body: Option<Value>, tag: Option<&str>) -> Result<Value> {
        let mut req = self.http.request(method.parse()?, format!("{}{path}",self.base)).bearer_auth(&self.token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        if let Some(tag) = tag {
            req = req.header("If-Match", tag);
        }
        let _slot = match &self.gate { Some(g) => Some(g.acquire().await), None => None };
        let res = req.send().await.map_err(|e| e.without_url())?;
        if let Some(g) = &self.gate { g.observe(&res, 0); }
        if !res.status().is_success() {
            if res.status().as_u16()==429 && self.base!=API {
                let min=res.headers().get("retry-after").and_then(|h|h.to_str().ok()).and_then(|s|s.parse::<u32>().ok())
                    .map_or_else(||crate::sync::retry::retry_after(res.headers(),0).as_secs() as i64,i64::from);
                return Err(anyhow::Error::msg(res.status()).context(tasks::queue::RetryTask(min)))
            }
            let service=if self.base==API {"Calendar"}else{"Tasks"};
            let status = res.status();
            let body = thurn_net::dav::read_limited(res, 64 << 10).await.unwrap_or_default();
            return Err(anyhow::Error::msg(status).context(Refusal(refusal(service, status, &body))));
        }
        let bytes = thurn_net::dav::read_limited(res, 8 << 20).await?;
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub(super) async fn list(&self, path: &str) -> Result<Vec<Value>> {
        let mut next = path.to_string();
        let mut rows = vec![];
        for _ in 0..100 {
            let page = self.request("GET", &next, None, None).await?;
            rows.extend(page["items"].as_array().context("Incomplete Google listing")?.iter().cloned());
            let Some(token) = page["nextPageToken"].as_str() else { return Ok(rows) };
            let mut url = reqwest::Url::parse(API)?;
            url.query_pairs_mut().append_pair("pageToken", token);
            next = format!("{path}?{}", url.query().unwrap());
        }
        bail!("Incomplete Google listing")
    }

    pub(super) async fn entry(&self, key: &str) -> Result<Value> {
        let row = self.request("GET", &format!("{LIST}/{}", segment(key)?), None, None).await?;
        ensure!(row["id"] == key, "Unexpected Google calendar");
        Ok(row)
    }

    pub(super) async fn create(&self, name: &str) -> Result<String> {
        let row = self.request("POST", "calendars", Some(json!({"summary":name})), None).await?;
        location(row["id"].as_str().context("Missing Google calendar ID")?)
    }

    pub(super) async fn browse(&self, rows: &mut Vec<AvailableCalendar>) -> Result<()> {
        for entry in self.list(LIST).await? {
            let key = entry["id"].as_str().context("Missing Google calendar ID")?;
            if let Some(c) = rows.iter_mut().find(|c| id(&c.url).is_ok_and(|v| v == key)) {
                c.details.subscribed = Some(true);
                c.details.server_visible = entry["selected"].as_bool();
                c.may_share = entry["accessRole"] == "owner";
                c.details.owned = Some(c.may_share);
                c.delegated = !c.may_share;
                continue;
            }
            if !matches!(entry["accessRole"].as_str(), Some("owner" | "writer" | "reader")) {
                continue;
            }
            let owner = entry["accessRole"] == "owner";
            let readonly = entry["accessRole"] == "reader";
            rows.push(AvailableCalendar {
                url: location(key)?,
                name: entry["summary"].as_str().unwrap_or(key).into(),
                owner: key.into(),
                subscribed: true,
                delegated: !owner,
                readonly,
                may_share: owner,
                components: vec!["VEVENT".into()],
                details: Details {
                    service: Service::CalDav,
                    subscribed: Some(true),
                    owned: Some(owner),
                    server_visible: entry["selected"].as_bool(),
                    rights: Rights { read: Some(true), share: Some(owner), ..Default::default() },
                    ..Default::default()
                },
            });
        }
        Ok(())
    }
}

/// Remove CalendarList membership only. The calendar and its ACL remain intact.
pub async fn google_membership(acct: &Account, paths: &Paths, key: &str, join: bool) -> Result<()> {
    ensure!(!key.contains('/') && !key.contains(char::is_whitespace), "Enter a Google calendar ID");
    let path = format!("{LIST}/{}", segment(key)?);
    let api = Api::new(acct, paths).await?;
    if join {
        api.request("POST", LIST, Some(json!({"id":key})), None).await?;
        api.entry(key).await?;
    } else {
        let row = api.entry(key).await?;
        ensure!(
            row["primary"] != true && matches!(row["accessRole"].as_str(), Some("reader" | "writer" | "freeBusyReader")),
            "Only shared calendars can be removed here"
        );
        api.request("DELETE", &path, None, Some(row["etag"].as_str().context("No Google CalendarList revision")?)).await?;
        ensure!(!api.list(LIST).await?.iter().any(|item| item["id"] == key), "CalendarList removal not confirmed");
    }
    sync(acct, paths).await.context("CalendarList changed. Refresh Google calendars.")?;
    if join {
        ensure!(
            calendars(&Store::open(paths)?)?.iter().any(|c| c.account == acct.name && id(&c.url).is_ok_and(|k| k == key)),
            "Added to Google Calendar. Enable this calendar in Google’s calendar sync settings, then refresh."
        );
    }
    Ok(())
}

pub fn google_subscription(cal: &AvailableCalendar, account: &Account) -> Option<String> {
    if cal.details.subscribed != Some(true) || cal.details.owned != Some(false) || !google_dav(account) {
        return None;
    }
    id(&cal.url).ok()
}

pub(super) fn google_calendar_id(acct: &Account, c: &Calendar) -> Option<String> {
    (acct.name == c.account && google_dav(acct)).then(|| id(&c.url).ok()).flatten()
}

#[test]
fn google_refusals_keep_the_reason() {
    use reqwest::StatusCode;
    let explain = |body: Value| refusal("Tasks", StatusCode::FORBIDDEN, body.to_string().as_bytes());
    let disabled = explain(json!({"error":{"code":403,"message":"Google Tasks API has not been used in project 123 before","status":"PERMISSION_DENIED",
        "errors":[{"reason":"accessNotConfigured"}],
        "details":[{"reason":"SERVICE_DISABLED","metadata":{"consumer":"projects/123","service":"tasks.googleapis.com"}}]}}));
    assert!(disabled.contains("Tasks API is turned off") && disabled.contains("project 123 "), "{disabled}");
    // The older format, and a project name that isn't one.
    let old = explain(json!({"error":{"errors":[{"reason":"accessNotConfigured"}],"details":[{"metadata":{"consumer":"projects/a b"}}]}}));
    assert!(old.contains("turned off for the Google Cloud project behind"), "{old}");
    for reason in ["ACCESS_TOKEN_SCOPE_INSUFFICIENT", "insufficientPermissions"] {
        let scope = explain(json!({"error":{"errors":[{"reason":reason}]}}));
        assert!(scope.contains("Sign in again"), "{scope}");
    }
    let other = explain(json!({"error":{"message":"Quota\nexceeded"}}));
    assert_eq!(other, "Google Tasks refused the request: Quota exceeded");
    assert!(explain(json!({"error":{"message":"x".repeat(5000)}})).len() < 400);
    for body in [&b""[..], b"<html>", b"[]"] {
        assert_eq!(refusal("Tasks", StatusCode::FORBIDDEN, body), "Google Tasks returned 403 Forbidden. Check access and refresh.");
    }
}

#[tokio::test]
async fn google_refusals_keep_the_status() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let api = Api::connect(format!("http://{}/", listener.local_addr()?).leak(), "fixture".into())?;
    let server = async {
        let (mut stream, _) = listener.accept().await?;
        let mut request = [0; 4096];
        ensure!(stream.read(&mut request).await? > 0);
        let body = r#"{"error":{"message":"The list changed","errors":[{"reason":"forbidden"}]}}"#;
        let head = format!("HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        stream.write_all(format!("{head}{body}").as_bytes()).await?;
        Ok(())
    };
    let (sent, reply) = tokio::join!(server, api.request("GET", "users/@me/lists", None, None));
    sent?;
    let e = reply.unwrap_err();
    assert_eq!(format!("{e:#}"), "Google Tasks refused the request: The list changed: 403 Forbidden");
    assert_eq!(e.downcast_ref::<reqwest::StatusCode>(), Some(&reqwest::StatusCode::FORBIDDEN));
    assert!(e.downcast_ref::<Refusal>().is_some());
    Ok(())
}

#[test]
fn google_ids_are_single_path_segments() -> Result<()> {
    let key = "room+test#123@group.calendar.google.com";
    assert_eq!(id(&location(key)?)?, key);
    assert_eq!(id("https://apidata.googleusercontent.com/caldav/v2/a%40example.org/events")?, "a@example.org");
    assert!(id("https://example.org/caldav/v2/x/events/").is_err());
    assert!(segment("..").is_err());
    Ok(())
}
