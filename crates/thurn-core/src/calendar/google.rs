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
        crate::dav_client::check_bearer(source, dav.url.as_deref().unwrap_or(API), dav, Kind::Calendars)?;
        let token = crate::oauth::access_token(source, paths).await?;
        Self::connect(API,token)
    }

    pub(super) fn connect(base:&'static str,token:String)->Result<Self> {
        let http = thurn_dav::service_http(&reqwest::Url::parse(base)?)?
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(40))
            .build()?;
        Ok(Self { base,http, token })
    }

    pub(super) async fn request(&self, method: &str, path: &str, body: Option<Value>, tag: Option<&str>) -> Result<Value> {
        let mut req = self.http.request(method.parse()?, format!("{}{path}",self.base)).bearer_auth(&self.token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        if let Some(tag) = tag {
            req = req.header("If-Match", tag);
        }
        let res = req.send().await.map_err(|e| e.without_url())?;
        if !res.status().is_success() {
            if res.status().as_u16()==429 && self.base!=API {
                let min=res.headers().get("retry-after").and_then(|h|h.to_str().ok()).and_then(|s|s.parse::<u32>().ok())
                    .map_or_else(||crate::sync::retry::retry_after(res.headers(),0).as_secs() as i64,i64::from);
                return Err(anyhow::Error::msg(res.status()).context(tasks::queue::RetryTask(min)))
            }
            let service=if self.base==API {"Calendar"}else{"Tasks"};
            return Err(anyhow::Error::msg(res.status()).context(format!("Google {service} returned {}. Check access and refresh.",res.status())));
        }
        let bytes = thurn_dav::read_limited(res, 8 << 20).await?;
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

impl AvailableCalendar {
    pub fn google_subscription(&self, account: &Account) -> Option<String> {
        if self.details.subscribed != Some(true) || self.details.owned != Some(false) || !google_dav(account) {
            return None;
        }
        id(&self.url).ok()
    }
}

pub(super) fn google_calendar_id(acct: &Account, c: &Calendar) -> Option<String> {
    (acct.name == c.account && google_dav(acct)).then(|| id(&c.url).ok()).flatten()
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
