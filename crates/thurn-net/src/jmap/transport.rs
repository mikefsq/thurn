//! Keep authenticated JMAP traffic on Thurn's HTTP policy. jmap-client's
//! built-in transport only lets callers restrict redirects by hostname.
use anyhow::{Context, Result};
use jmap_client::blob::upload::UploadResponse;
use jmap_client::client::{Client as Jmap, Credentials};
use jmap_client::core::RequestParams;
use jmap_client::core::response::{Response, SingleMethodResponse};
use jmap_client::core::session::Session;
use jmap_client::{Error, Method};
use reqwest::{Url, header};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;

pub const MAIL: &str = "urn:ietf:params:jmap:mail";
pub const SUBMISSION: &str = "urn:ietf:params:jmap:submission";
const CORE: &str = "urn:ietf:params:jmap:core";
pub const CALENDARS: &str = "urn:ietf:params:jmap:calendars";
/// Seconds between server pings on the event stream.
pub const PING: u64 = 60;

// jmap-client's untagged Empty capability loses extension fields. Capture
// the account-scoped subset from the same response, including on refresh.
#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize)]
pub struct CalendarAccount {
    pub directory: Option<String>,
    pub principal: Option<String>,
    pub owner: Option<String>,
    pub may_create: Option<bool>,
    pub may_create_task_list: Option<bool>,
    pub unsupported_task_version: bool,
}

fn calendar_accounts(raw: &Value) -> std::collections::HashMap<String, CalendarAccount> {
    const PRINCIPALS: &str = "urn:ietf:params:jmap:principals";
    const CAL: &str = "urn:ietf:params:jmap:calendars";
    let accounts = &raw["accounts"];
    accounts.as_object().into_iter().flatten().filter_map(|(id, data)| {
        let caps = &data["accountCapabilities"];
        const TASKS:&str="urn:ietf:params:jmap:tasks";
        caps.get(CAL).or_else(||caps.get(TASKS))?;
        // The draft has no mandatory version field. Reject explicitly
        // incompatible versions and validate the required shape on each read.
        let unsupported_task_version = [&raw["capabilities"][TASKS], &caps[TASKS]].iter()
            .any(|cap|cap.get("version").is_some_and(|v|v!="07" && v!="draft-ietf-jmap-tasks-07"));
        let owner = &caps["urn:ietf:params:jmap:principals:owner"];
        let directory = owner["accountIdForPrincipal"].as_str()
            .or_else(|| caps.get(PRINCIPALS).map(|_| id.as_str()))
            .or_else(|| raw["primaryAccounts"][PRINCIPALS].as_str());
        let principal = directory.and_then(|key| accounts[key]["accountCapabilities"][PRINCIPALS]["currentUserPrincipalId"].as_str());
        Some((id.clone(), CalendarAccount {
            directory: directory.map(str::to_owned), principal: principal.map(str::to_owned),
            owner: owner["principalId"].as_str().filter(|_| owner["accountIdForPrincipal"].is_string()).map(str::to_owned),
            may_create: caps[CAL]["mayCreateCalendar"].as_bool(),
            may_create_task_list:caps[TASKS]["mayCreateTaskList"].as_bool(), unsupported_task_version,
        }))
    }).collect()
}

struct Snapshot {
    calendars: std::collections::HashMap<String, CalendarAccount>,
    session: Arc<Session>,
    stale: bool,
}

struct Cache {
    snapshot: RwLock<Snapshot>,
    refresh: Mutex<()>,
}

pub const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub struct Client {
    pub(super) http: reqwest::Client,
    pub headers: header::HeaderMap,
    pub base: Url,
    pub account: String,
    cache: Arc<Cache>,
    pub gate: crate::request_gate::Gate,
}

impl Client {
    pub(super) async fn discover(base: Url, creds: Credentials, account_name: &str) -> Result<Self> {
        let auth = match creds {
            Credentials::Basic(value) => format!("Basic {value}"),
            Credentials::Bearer(value) => format!("Bearer {value}"),
        };
        let mut auth = header::HeaderValue::from_str(&auth)?;
        auth.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, auth);

        // Fastmail redirects /.well-known/jmap to /jmap/session. Scope that
        // exception to discovery and keep the scheme, host and port fixed.
        let discovery = base.join("/.well-known/jmap")?;
        let start = discovery.clone();
        let http = crate::dav::service_http(&base)?
            .default_headers(headers.clone())
            .tcp_keepalive(Duration::from_secs(60))
            .connect_timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() <= 5
                    && attempt.previous().first() == Some(&start)
                    && attempt.url().origin() == start.origin()
                    && crate::dav::require_https(attempt.url()).is_ok()
                {
                    attempt.follow()
                } else {
                    attempt.error("Refusing JMAP redirect")
                }
            }))
            .build()?;
        let gate = crate::request_gate::Gate::shared("JMAP", account_name, &base.origin().ascii_serialization());
        let (session, calendars) = load_session(&http, &base, &gate)
            .await
            .with_context(|| format!("connecting to JMAP server {base}"))?;
        let account = primary(&session, MAIL).unwrap_or_default().to_owned();
        Ok(Self {
            http,
            headers,
            base,
            account,
            gate,
            cache: Arc::new(Cache {
                snapshot: RwLock::new(Snapshot {
                    calendars,
                    session: Arc::new(session),
                    stale: false,
                }),
                refresh: Mutex::new(()),
            }),
        })
    }

    pub fn calendar_account(&self, id: &str) -> CalendarAccount {
        self.cache.snapshot.read().unwrap().calendars.get(id).cloned().unwrap_or_default()
    }

    /// A Principal/get account is valid only for this calendar lookup.
    /// Never import server URLs, other capabilities or primary mappings.
    pub fn directory_calendar(&self, directory: &str, principal: &str, id: &str, account: &Value) -> Result<Self> {
        const CAP: &str = "urn:ietf:params:jmap:calendars";
        const DIR: &str = "urn:ietf:params:jmap:principals";
        let snapshot = self.cache.snapshot.read().unwrap();
        let session = &snapshot.session;
        anyhow::ensure!(!snapshot.stale && session.account(id).is_none() && session.capability(CAP).is_some()
            && session.account(directory).is_some_and(|a| a.capability(DIR).is_some())
            && !id.is_empty() && !id.contains(':') && account["accountCapabilities"][CAP].is_object(),
            "Calendar directory changed. Search again.");
        if let Some(owner) = account["accountCapabilities"].get("urn:ietf:params:jmap:principals:owner") {
            anyhow::ensure!(owner["principalId"] == principal && owner["accountIdForPrincipal"] == directory, "Unexpected directory owner");
        }
        let mut raw = serde_json::to_value(&**session)?;
        raw["accounts"][id] = serde_json::json!({"name": account["name"], "isPersonal":false,
            "isReadOnly":account["isReadOnly"], "accountCapabilities":{(CAP):{}}});
        let mut calendars = snapshot.calendars.clone();
        calendars.insert(id.into(), CalendarAccount {
            directory: Some(directory.into()), owner: Some(principal.into()),
            principal: calendars.values().find(|c| c.directory.as_deref() == Some(directory)).and_then(|c| c.principal.clone()),
            may_create: Some(false), ..Default::default()
        });
        let mut scoped = self.clone();
        scoped.cache = Arc::new(Cache { snapshot: RwLock::new(Snapshot {
            session: Arc::new(serde_json::from_value(raw)?), calendars, stale: false,
        }), refresh: Mutex::new(()) });
        Ok(scoped)
    }

    pub fn session(&self) -> Arc<Session> {
        self.cache.snapshot.read().unwrap().session.clone()
    }

    // Refresh before the next operation. A successful write stays successful
    // even if discovery later fails. Concurrent downloads share the same GET.
    pub async fn current(&self) -> jmap_client::Result<Arc<Session>> {
        let fresh = || {
            let cached = self.cache.snapshot.read().unwrap();
            (!cached.stale).then(|| cached.session.clone())
        };
        if let Some(session) = fresh() {
            return Ok(session);
        }
        let _guard = self.cache.refresh.lock().await;
        if let Some(session) = fresh() {
            return Ok(session);
        }
        let old = self.session();
        let (new, calendars) = load_session(&self.http, &self.base, &self.gate).await?;
        if old.username() != new.username()
            || old
                .primary_accounts()
                .any(|(cap, id)| primary(&new, cap) != Some(id.as_str()))
        {
            return Err(Error::Internal(
                "JMAP primary account changed during refresh".into(),
            ));
        }
        let session = Arc::new(new);
        *self.cache.snapshot.write().unwrap() = Snapshot {
            calendars,
            session: session.clone(),
            stale: false,
        };
        Ok(session)
    }

    fn observe(&self, sent: &Arc<Session>, state: &str) {
        if sent.state() != state {
            let mut cached = self.cache.snapshot.write().unwrap();
            // Late replies from a previous session must not invalidate its replacement.
            if Arc::ptr_eq(&cached.session, sent) {
                cached.stale = true;
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn mock_transfer(&self, field: &str, template: &str, parallel: usize) {
        let mut session = serde_json::to_value(&*self.session()).unwrap();
        session[field] = template.into();
        session["capabilities"][CORE]["maxConcurrentRequests"] = parallel.into();
        self.cache.snapshot.write().unwrap().session =
            Arc::new(serde_json::from_value(session).unwrap());
    }

    pub fn request<T>(
        &self,
        method: Method,
        init: impl FnOnce(RequestParams) -> T,
    ) -> Call<'_, T> {
        Call {
            client: self,
            method,
            args: init(RequestParams::new(&self.account, method, 0)),
        }
    }

    pub async fn upload(&self, raw: Vec<u8>) -> Result<UploadResponse> {
        let session = self.current().await?;
        check_access(&session, MAIL, &self.account, "Email/import")?;
        let url = session.upload_url().replace("{accountId}", &self.account);
        use crate::transfer::{self, UPLOAD_STALL, RESPONSE_WAIT};
        let req = self.http.post(url).header(header::CONTENT_TYPE, "application/octet-stream");
        let _slot = self.gate.acquire().await;
        let response = transfer::send_upload(req, raw.into(), UPLOAD_STALL, RESPONSE_WAIT).await?;
        self.gate.observe(&response, 0);
        // Error responses can also stall while jmap-client reads their details.
        let response = tokio::time::timeout(TIMEOUT, Jmap::handle_error(response)).await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "Upload error response timed out"))??;
        let body = transfer::read_body(response, TIMEOUT, 10 << 20).await.context("Reading JMAP upload response")?
            .context("Upload response too large")?;
        Ok(serde_json::from_slice(&body)?)
    }

    pub async fn events(&self, calendars: bool) -> jmap_client::Result<reqwest::Response> {
        let session = self.current().await?;
        check_access(&session, MAIL, &self.account, "Email/get")?;
        let url = session.event_source_url()
            .replace("{closeafter}", "no")
            .replace("{ping}", &PING.to_string());
        // A long-lived event stream only holds a slot during setup.
        let subscribe = async |types: &str| {
            let _slot = self.gate.acquire().await;
            let response = self.http.get(url.replace("{types}", types))
                .header(header::ACCEPT, "text/event-stream").send().await?;
            self.gate.observe(&response, 0);
            Ok::<_, reqwest::Error>(response)
        };
        let cap = CALENDARS;
        if calendars && url.contains("{types}") && session.capability(cap).is_some()
            && session.accounts().any(|id| session.account(id).is_some_and(|a| a.capability(cap).is_some()))
        {
            let response = subscribe("Email,Mailbox,Calendar,CalendarEvent").await?;
            // A server may support calendars without supporting their push types.
            if !matches!(response.status().as_u16(), 400 | 403 | 422) {
                return Jmap::handle_error(response).await;
            }
        }
        Jmap::handle_error(subscribe("Email,Mailbox").await?).await
    }
}

fn primary<'a>(session: &'a Session, capability: &str) -> Option<&'a str> {
    session
        .primary_accounts()
        .find(|(cap, _)| *cap == capability)
        .map(|(_, id)| id.as_str())
}

async fn load_session(http: &reqwest::Client, base: &Url, gate: &crate::request_gate::Gate) -> jmap_client::Result<(Session, std::collections::HashMap<String, CalendarAccount>)> {
    let mut url = base.clone();
    url.set_path("/.well-known/jmap");
    let raw: Value = fetch(http.get(url),gate).await?;
    let calendars = calendar_accounts(&raw);
    let session: Session = serde_json::from_value(raw)?;
    for (name, endpoint) in [
        ("apiUrl", session.api_url()),
        ("downloadUrl", session.download_url()),
        ("uploadUrl", session.upload_url()),
        ("eventSourceUrl", session.event_source_url()),
    ] {
        super::check_endpoint(base, endpoint)
            .map_err(|_| Error::Internal(format!("Invalid JMAP {name}")))?;
    }
    if session.core_capabilities().is_none() {
        return Err(Error::Internal("Missing JMAP core capabilities".into()));
    }
    Ok((session, calendars))
}

async fn fetch<T: DeserializeOwned>(request: reqwest::RequestBuilder, gate: &crate::request_gate::Gate) -> jmap_client::Result<T> {
    let _slot = gate.acquire().await;
    let response = request.timeout(TIMEOUT).send().await?;
    gate.observe(&response, 0);
    let response = Jmap::handle_error(response).await?;
    Ok(serde_json::from_slice(&limited(response).await?)?)
}

/// Largest JMAP session or method response read into memory.
const MAX_RESPONSE: usize = 128 << 20;

async fn limited(response: reqwest::Response) -> jmap_client::Result<Vec<u8>> {
    crate::dav::read_limited(response, MAX_RESPONSE).await.map_err(|e| Error::Internal(format!("{e:#}")))
}

fn check_access(
    session: &Session,
    capability: &str,
    account: &str,
    method: &str,
) -> jmap_client::Result<()> {
    let Some(acct) = session
        .account(account)
        .filter(|a| session.capability(capability).is_some() && a.capability(capability).is_some())
    else {
        return Err(Error::Internal(format!(
            "JMAP account no longer supports {capability}"
        )));
    };
    if acct.is_read_only() && (method.ends_with("/set") || method.ends_with("/import")) {
        return Err(Error::Internal("JMAP account is read only".into()));
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Request<'a, T> {
    using: &'a [&'a str],
    method_calls: &'a [(&'a str, T, &'a str)],
}

impl Client {
    // Single path for typed mail, body metadata, contacts and calendars.
    async fn post<T: Serialize, R: DeserializeOwned>(
        &self,
        session: &Arc<Session>,
        capability: &str,
        account: &str,
        calls: &[(&str, T, &str)],
        timeout: Duration,
    ) -> jmap_client::Result<Option<Vec<R>>> {
        for (method, _, _) in calls {
            check_access(session, capability, account, method)?;
        }
        let using: &[&str] = if capability == SUBMISSION {
            &[CORE, MAIL, SUBMISSION]
        } else {
            &[CORE, capability]
        };
        let payload = serde_json::to_vec(&Request {
            using,
            method_calls: calls,
        })?;
        let core = session.core_capabilities().unwrap();
        if calls.len() > core.max_calls_in_request() || payload.len() > core.max_size_request() {
            return Ok(None);
        }
        let _slot = self.gate.acquire().await;
        let response = self.http.post(session.api_url())
            .header(header::CONTENT_TYPE, "application/json")
            .body(payload).timeout(timeout).send().await?;
        self.gate.observe(&response, 0);
        let response = Jmap::handle_error(response).await?;
        let reply: Response<SingleMethodResponse<R>> =
            serde_json::from_slice(&limited(response).await?)?;
        self.observe(session, reply.session_state());
        let mut responses = reply.unwrap_method_responses();
        if responses.len() != calls.len() {
            return Err(Error::Internal("Unexpected JMAP response count".into()));
        }
        calls
            .iter()
            .map(|(method, _, id)| {
                let index = responses
                    .iter()
                    .position(|r| match r {
                        SingleMethodResponse::Ok((_, _, tag))
                        | SingleMethodResponse::Error((_, _, tag)) => tag == id,
                    })
                    .ok_or_else(|| {
                        Error::Internal(format!("Missing JMAP response for {method}"))
                    })?;
                match responses.swap_remove(index) {
                    SingleMethodResponse::Ok((name, result, _)) if name == *method => Ok(result),
                    SingleMethodResponse::Error((_, error, _)) => Err(error.into()),
                    _ => Err(Error::Internal(format!(
                        "Unexpected JMAP response for {method}"
                    ))),
                }
            })
            .collect::<jmap_client::Result<Vec<_>>>()
            .map(Some)
    }

    pub async fn single<T: Serialize, R: DeserializeOwned>(
        &self,
        capability: &str,
        account: &str,
        method: &str,
        args: T,
        timeout: Duration,
    ) -> jmap_client::Result<R> {
        let session = self.current().await?;
        let mut results = self
            .post(
                &session,
                capability,
                account,
                &[(method, args, "s0")],
                timeout,
            )
            .await?
            .ok_or_else(|| Error::Internal(format!("{method} exceeds the JMAP request limit")))?;
        Ok(results.pop().unwrap())
    }

    // Only independent reads are eligible. Split before sending if either
    // advertised bound would be exceeded. Never retry a partially executed batch.
    pub async fn get_pair<T: Serialize, R: DeserializeOwned>(
        &self,
        capability: &str,
        account: &str,
        first: (&str, T),
        second: (&str, T),
    ) -> jmap_client::Result<(R, R)> {
        let session = self.current().await?;
        let calls = [(first.0, &first.1, "s0"), (second.0, &second.1, "s1")];
        if !calls.iter().all(|(m, _, _)| m.ends_with("/get")) {
            return Err(Error::Internal("Only get calls can be batched".into()));
        }
        let Some(mut results) = self
            .post(&session, capability, account, &calls, TIMEOUT)
            .await?
        else {
            let a = self
                .single(capability, account, first.0, first.1, TIMEOUT)
                .await?;
            let b = self
                .single(capability, account, second.0, second.1, TIMEOUT)
                .await?;
            return Ok((a, b));
        };
        let b = results.pop().unwrap();
        Ok((results.pop().unwrap(), b))
    }
}

pub struct Call<'a, T> {
    client: &'a Client,
    method: Method,
    pub args: T,
}

impl<T: Serialize> Call<'_, T> {
    pub async fn send_single<R: DeserializeOwned>(self) -> jmap_client::Result<R> {
        let name = serde_json::to_value(self.method)?;
        let Value::String(method) = name else {
            return Err(Error::Internal("Invalid method".into()));
        };
        let cap = if method.starts_with("Identity/") || method.starts_with("EmailSubmission/") {
            SUBMISSION
        } else {
            MAIL
        };
        self.client
            .single(cap, &self.client.account, &method, self.args, TIMEOUT)
            .await
    }
}
