//! Sign in to mail providers with PKCE. Require secure storage for refresh tokens.

use crate::Paths;
use crate::config::{Account, Auth, Provider};
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{BufRead, Read};
use store_key::Key;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Instant;

mod callback;
pub mod credentials;
pub(crate) mod revoke;
pub(crate) mod secret_file;
pub use revoke::notice as sign_out_notice;
pub(crate) mod store_key;
pub use store_key::migrate;

/// Mark rejected credentials at the protocol boundary. A timeout during login or
/// a server response containing words like "sign in" must not trigger a prompt.
#[derive(Debug)]
pub(crate) struct SignInRequired(pub String);

impl std::fmt::Display for SignInRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

/// Tokens must not be printable by diagnostic logging.
/// ```compile_fail,E0277
/// fn token_cannot_be_debug_printed(token: &thurn_core::oauth::Token) {
///     let _ = format!("{token:?}");
/// }
/// ```
#[derive(Clone, Serialize, Deserialize)]
pub struct Token {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<Provider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip)]
    denied: Denied,
    access_token: String,
    refresh_token: String,
    expires_at: i64,
}

#[derive(Deserialize)]
struct TokenResponse {
    scope: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

struct Endpoints {
    auth: String,
    token: String,
    scope: String,
}

fn endpoints(provider: Provider, tenant: &str) -> Endpoints {
    match provider {
        Provider::Fastmail => Endpoints {
            auth: "https://api.fastmail.com/oauth/authorize".into(),
            token: "https://api.fastmail.com/oauth/refresh".into(),
            scope: "urn:ietf:params:oauth:scope:mail offline_access".into(),
        },
        Provider::Microsoft => Endpoints {
            auth: format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/authorize"),
            token: format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"),
            scope: "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access".into(),
        },
        Provider::Google => Endpoints {
            auth: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
            scope: "https://mail.google.com/".into(),
        },
    }
}

// Defaults belong to the build, never to the account file. A custom ID
// must never receive the built-in Google secret, even if it matches our ID.
fn build_registration(provider: Provider) -> Option<(&'static str, Option<&'static str>)> {
    let value = |s: Option<&'static str>| s.map(str::trim).filter(|s| !s.is_empty());
    match provider {
        Provider::Microsoft => Some((value(option_env!("THURN_MICROSOFT_CLIENT_ID"))?, None)),
        Provider::Google => Some((
            value(option_env!("THURN_GOOGLE_CLIENT_ID"))?,
            Some(value(option_env!("THURN_GOOGLE_CLIENT_SECRET"))?),
        )),
        Provider::Fastmail => Some((fastmail_client_id(), None)),
    }
}

pub fn default_client_id(provider: Provider) -> Option<&'static str> {
    build_registration(provider).map(|(id, _)| id)
}

/// Whether sign-in needs a client ID from the user before it can start.
pub fn missing_registration(acct: &Account) -> bool {
    matches!(&acct.auth, Auth::Oauth2 { provider, client_id, .. }
        if client_id.as_deref().is_none_or(|id| id.trim().is_empty())
            && build_registration(*provider).is_none())
}

pub fn require_registration(provider: Provider) -> Result<()> {
    anyhow::ensure!(build_registration(provider).is_some(),
        "This build has no {provider:?} OAuth registration. Enter your own OAuth credentials.");
    Ok(())
}

/// Publisher-supplied Fastmail client identity. A metadata document's HTTPS URL
/// is itself the OAuth client ID. Inline metadata uses dynamic registration.
const FASTMAIL_METADATA_URL: Option<&str> = option_env!("THURN_FASTMAIL_CLIENT_METADATA_URL");
const FASTMAIL_METADATA: Option<&str> = option_env!("THURN_FASTMAIL_CLIENT_METADATA");

/// URL-based clients use the published Thurn registration unless the packager
/// supplies another URL or explicitly opts into dynamic registration.
pub fn fastmail_client_id() -> &'static str {
    FASTMAIL_METADATA_URL.unwrap_or_else(|| if FASTMAIL_METADATA.is_some() { "" } else {
        "https://raw.githubusercontent.com/mikefsq/thurn/main/oauth/fastmail.json"
    })
}

struct OAuthCfg<'a> {
    ep: Endpoints,
    client_id: &'a str,
    client_secret: Option<String>,
}

// Bind saved secrets to a registration so a manual config edit cannot
// forward one provider's secret to a different provider or client ID.
fn registration(acct: &Account) -> Result<(Provider, &str)> {
    match &acct.auth {
        Auth::Oauth2 { provider, client_id: Some(id), .. } if !id.trim().is_empty() => Ok((*provider, id)),
        _ => bail!("An OAuth client secret requires a custom client ID."),
    }
}

pub(crate) fn encode_client_secret(acct: &Account, secret: &str) -> Result<String> {
    anyhow::ensure!(!secret.trim().is_empty(), "Enter the OAuth client secret.");
    Ok(serde_json::to_string(&(registration(acct)?, secret))?)
}

pub(crate) fn decode_client_secret(acct: &Account, value: &str) -> Result<String> {
    let ((provider, id), secret): ((Provider, String), String) = serde_json::from_str(value)
        .map_err(|_| anyhow::anyhow!("Invalid stored OAuth client secret."))?;
    anyhow::ensure!((provider, id.as_str()) == registration(acct)? && !secret.trim().is_empty(),
        "OAuth registration changed. Enter the client secret again.");
    Ok(secret)
}

pub(crate) fn stored_client_secret(acct: &Account) -> Result<String> {
    let value = crate::secrets::lookup("client_secret", &acct.name)?
        .context("OAuth client secret unavailable. Unlock secure storage or enter the secret again.")?;
    decode_client_secret(acct, &value)
}

fn oauth_cfg(acct: &Account) -> Result<OAuthCfg<'_>> {
    match &acct.auth {
        Auth::Oauth2 { provider, client_id, client_secret, client_secret_stored, tenant, .. } => {
            let mut ep = endpoints(*provider, tenant);
            if *provider == Provider::Microsoft && !acct.mail_enabled {
                let mut scopes = graph_scopes(acct);
                if acct.tasks_enabled() { scopes.push(GRAPH_TASKS); }
                if !scopes.is_empty() { scopes.push("offline_access"); }
                ep.scope = scopes.join(" ");
            } else if acct.receives_graph() {
                ep.scope = format!("{GRAPH_MAIL_RW} offline_access");
            }
            let (client_id, client_secret) = match client_id.as_deref().filter(|id| !id.trim().is_empty()) {
                Some(id) => (id, match client_secret {
                    Some(secret) => Some(secret.clone()),
                    None if *client_secret_stored => Some(stored_client_secret(acct)?),
                    None => None,
                }),
                None => build_registration(*provider).map(|(id, secret)| (id, secret.map(str::to_owned)))
                    .with_context(|| SignInRequired(format!(
                    "This build has no {provider:?} OAuth registration. Set your credentials in Account Settings → Servers → Sign-in."
                )))?,
            };
            Ok(OAuthCfg { ep, client_id, client_secret })
        }
        _ => bail!("account {} does not use oauth2", acct.name),
    }
}

pub fn requires_sign_out(acct: &Account, paths: &Paths) -> bool {
    acct.oauth_provider() == Some(Provider::Google) && signed_in(acct, paths)
}

/// Whether a saved Google sign-in lacks access for a service that now uses it.
pub fn needs_consent(acct: &Account, paths: &Paths, config: &crate::config::Config) -> bool {
    if acct.oauth_provider() != Some(Provider::Google) { return false; }
    let Ok(Some(store_key::Entry { token: Token { scope: Some(granted), .. }, .. })) = store_key::read(paths, &Key::primary(&acct.name)) else { return false };
    consent_scope(acct, &endpoints(Provider::Google, "").scope, config).split_whitespace()
        .any(|s| !granted.split_whitespace().any(|g| g == s))
}

pub fn signed_in(acct: &Account, paths: &Paths) -> bool {
    store_key::read(paths, &Key::primary(&acct.name)).is_ok_and(|t| t.is_some())
}

#[cfg(windows)]
pub(crate) use crate::platform::dpapi::{encode as encode_token, decode as decode_token};
#[cfg(unix)]
pub(crate) fn decode_token(bytes: &[u8]) -> std::io::Result<impl AsRef<[u8]>> { Ok(bytes) }
#[cfg(all(unix, test))]
pub(crate) use decode_token as encode_token;

fn random_b64(n: usize) -> Result<String> {
    let mut buf = vec![0u8; n];
    crate::platform::random::fill(&mut buf)?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// Interactive sign-in is synchronous. The sync workers refresh tokens in
// spawn_blocking, under the refresh lock. Never forward credentials on a redirect.
fn oauth_client() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .tls_backend_preconfigured(crate::webpki_tls_config())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()?)
}

fn oauth_response(response: reqwest::blocking::Response) -> Result<serde_json::Value> {
    const LIMIT: u64 = 10 * 1024 * 1024;
    let status = response.status();
    let mut bytes = Vec::new();
    response.take(LIMIT + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= LIMIT, "OAuth response too large");
    // Microsoft returns consent and sign-in diagnostics in HTTP 400 responses.
    let json = serde_json::from_slice::<serde_json::Value>(&bytes);
    if let Ok(body) = &json && let Some(error) = body["error"].as_str() {
        return Err(callback::provider_error(error, body["error_description"].as_str().unwrap_or_default()));
    }
    anyhow::ensure!(status.is_success(), "OAuth request failed: {status}");
    Ok(json?)
}

#[cfg(test)]
static ROTATION_TEST: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

fn post_token(cfg: &OAuthCfg, mut form: Vec<(&str, String)>) -> Result<Token> {
    form.push(("client_id", cfg.client_id.to_string()));
    if let Some(s) = &cfg.client_secret {
        form.push(("client_secret", s.to_string()));
    }
    let body = form_urlencoded::Serializer::new(String::new()).extend_pairs(form).finish();
    let endpoint = &cfg.ep.token;
    #[cfg(test)]
    let endpoint = ROTATION_TEST.get().map(|port| format!("http://127.0.0.1:{port}/rotate")).unwrap_or_else(|| endpoint.clone());
    let response = oauth_client()?
        .post(endpoint)
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .context("token request failed")?;
    let r: TokenResponse = serde_json::from_value(oauth_response(response)?)
        .map_err(|_| anyhow::anyhow!("Invalid OAuth token response"))?;
    Ok(Token {
        client_id: None, provider: None, scope: r.scope, denied: Denied::default(),
        access_token: r.access_token.context("no access_token in response")?,
        refresh_token: r.refresh_token.unwrap_or_default(),
        expires_at: jiff::Timestamp::now().as_second() + r.expires_in.unwrap_or(3600),
    })
}

/// Shared with the UI while a worker is waiting for the browser.
#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool { self.0.load(Ordering::Acquire) }

    pub(crate) fn check(&self) -> Result<()> {
        anyhow::ensure!(!self.is_cancelled(), "Sign-in cancelled");
        Ok(())
    }
}

/// Pending sign-in. Open `url` in a browser, then call `finish`.
pub struct SignIn {
    pub url: String,
    /// True when the caller must supply the redirect URL. Otherwise a loopback listener receives it.
    pub paste: bool,
    client_id: String,
    listener: Option<std::net::TcpListener>,
    redirect: String,
    verifier: String,
    state: String,
    deadline: Instant,
    pub(crate) cancellation: Cancellation,
    account: String,
    provider: Provider,
    requested: String,
}

/// A published native build can supply its public registration metadata. A
/// deployment with an existing client registration can set auth.client_id.
fn register_fastmail(scope: &str) -> Result<String> {
    let metadata = FASTMAIL_METADATA.context("This build has no Thurn OAuth metadata for Fastmail. Set Thurn’s published client metadata URL in Account Settings, or use a JMAP API token or an IMAP app password.")?;
    register_client("https://api.fastmail.com/oauth/register", metadata, scope)
}

fn register_client(endpoint: &str, metadata: &str, scope: &str) -> Result<String> {
    let mut request: serde_json::Value = serde_json::from_str(metadata)?;
    anyhow::ensure!(request.is_object(), "invalid Fastmail client metadata");
    request["client_name"] = "Thurn".into();
    request["software_id"] = "7dc0a9aa-a318-4e10-a2b0-c87940d28adc".into();
    request["software_version"] = env!("CARGO_PKG_VERSION").into();
    request["redirect_uris"] = serde_json::json!(["http://127.0.0.1/oauth/fastmail"]);
    request["token_endpoint_auth_method"] = "none".into();
    request["grant_types"] = serde_json::json!(["authorization_code", "refresh_token"]);
    request["response_types"] = serde_json::json!(["code"]);
    request["scope"] = scope.into();
    let result = oauth_response(oauth_client()?.post(endpoint).json(&request).send()?)?;
    let allowed = result["scope"].as_str().context("missing registered scopes")?;
    anyhow::ensure!(scope.split_whitespace().all(|s| allowed.split_whitespace().any(|a| a == s)), "Fastmail declined required scopes");
    anyhow::ensure!(result["redirect_uris"].as_array().is_some_and(|a| a.iter().any(|v| v == "http://127.0.0.1/oauth/fastmail")), "Fastmail declined loopback redirect");
    Ok(result["client_id"].as_str().context("missing registered client ID")?.to_owned())
}

/// Begin a PKCE sign-in with a loopback listener unless manual redirect capture was requested.
pub fn begin(acct: &Account, paste: bool, config: &crate::config::Config) -> Result<SignIn> {
    let provider = acct.oauth_provider().context("Expected an OAuth account")?;
    anyhow::ensure!(!paste || provider == Provider::Microsoft, "{provider:?} sign-in uses a browser callback on this computer. Omit --paste.");
    acct.check_oauth_mail()?;
    let cfg = oauth_cfg(acct)?;
    #[cfg(unix)]
    anyhow::ensure!(crate::secrets::available(), "Secure token storage is unavailable. Unlock the keyring or create a credential vault before signing in.");
    let fastmail = provider == Provider::Fastmail;
    let listener = if paste { None } else { Some(std::net::TcpListener::bind("127.0.0.1:0")?) };
    let redirect = match &listener {
        Some(l) if fastmail => format!("http://127.0.0.1:{}/oauth/fastmail", l.local_addr()?.port()),
        Some(l) if provider == Provider::Google => format!("http://{}/", l.local_addr()?),
        Some(l) => format!("http://localhost:{}/", l.local_addr()?.port()),
        None => "https://localhost".to_string(),
    };
    let verifier = random_b64(48)?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_b64(16)?;
    // Request Graph consent during mail sign-in. Microsoft issues tokens for one resource at a time.
    let scope = consent_scope(acct, &cfg.ep.scope, config);
    anyhow::ensure!(!scope.is_empty(), "Enable a service for this account before signing in.");
    let client_id = if fastmail && cfg.client_id.is_empty() { register_fastmail(&scope)? } else { cfg.client_id.to_owned() };
    let mut url = format!(
        "{}?client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}&login_hint={}",
        cfg.ep.auth,
        pct(&client_id),
        pct(&redirect),
        pct(&scope),
        challenge,
        state,
        pct(acct.user()),
    );
    if fastmail {
        url += "&prompt=consent";
        let mut resources = Vec::new();
        if (acct.is_jmap() && acct.mail_enabled) || (acct.jmap_contacts() && contacts_on(acct)) || (acct.jmap_calendars() && calendars_on(acct)) { resources.push("https://api.fastmail.com/jmap/session"); }
        if acct.mail_enabled && acct.imap.is_some() { resources.push("imap.fastmail.com"); }
        if acct.mail_enabled && acct.smtp.is_some() { resources.push("smtp.fastmail.com"); }
        if contacts_on(acct) && !acct.jmap_contacts() { resources.push("https://carddav.fastmail.com"); }
        if (calendars_on(acct) && !acct.jmap_calendars()) || acct.tasks_enabled() { resources.push("https://caldav.fastmail.com"); }
        for resource in resources { url += &format!("&resource={}", pct(resource)); }
    } else {
        // Google may otherwise return no refresh token after a previous consent.
        url += if provider == Provider::Google { "&prompt=select_account%20consent&access_type=offline" }
            else { "&prompt=select_account&access_type=offline" };
    }
    Ok(SignIn {
        client_id, url, paste, listener, redirect, verifier, state,
        deadline: Instant::now() + callback::SIGN_IN_TIMEOUT,
        cancellation: Cancellation::default(),
        account: acct.name.clone(), provider, requested: scope,
    })
}

impl SignIn {
    /// Closing the sign-in dialog invalidates its pending browser callback.
    pub fn cancellation(&self) -> Cancellation {
        self.cancellation.clone()
    }

    /// Redirect URI sent to the provider for this sign-in.
    pub fn redirect(&self) -> &str {
        &self.redirect
    }
}

pub fn open_browser(url: &str) {
    if let Err(err) = crate::platform::launch::open_browser(url) {
        log::warn!("Could not open the sign-in page: {err:#}");
    }
}

/// Exchange the captured redirect or loopback response for tokens and save them.
pub fn finish(acct: &Account, paths: &Paths, s: SignIn, pasted: Option<&str>) -> Result<Option<&'static str>> {
    let cancellation = s.cancellation();
    let token = exchange(acct, s, pasted)?;
    cancellation.check()?;
    token.store(acct, paths)
}

#[derive(Clone, Default)]
struct Denied {
    tasks: bool,
    contacts: bool,
    calendar: bool,
}

impl Token {
    fn check_scopes(&mut self, provider: Provider, requested: &str) -> Result<()> {
        self.provider = Some(provider);
        let Some(granted) = &self.scope else { return Ok(()) };
        let missing = |scope: &str| requested.split_whitespace().any(|s| s == scope)
            && !granted.split_whitespace().any(|s| s == scope || (provider == Provider::Microsoft
                && scope.rsplit('/').next().is_some_and(|short| short.eq_ignore_ascii_case(s))));
        let (contacts, calendar) = match provider {
            Provider::Google => {
                anyhow::ensure!(!missing("https://mail.google.com/"),
                    "Thurn needs access to Gmail to read and send mail. Sign in again and keep the Gmail permission selected, or use an app password for mail.");
                ("https://www.googleapis.com/auth/carddav", "https://www.googleapis.com/auth/calendar")
            }
            Provider::Fastmail => {
                anyhow::ensure!(!missing("urn:ietf:params:oauth:scope:mail"), "Sign in again and allow Fastmail mail access.");
                ("urn:ietf:params:oauth:scope:contacts", "urn:ietf:params:oauth:scope:calendars")
            }
            Provider::Microsoft => {
                for scope in [GRAPH_MAIL_RW, GRAPH_MAIL_SEND, "https://outlook.office.com/IMAP.AccessAsUser.All", SMTP_SEND] {
                    anyhow::ensure!(!missing(scope), "Sign in again and allow Microsoft mail access ({scope}).");
                }
                (GRAPH_CONTACTS, GRAPH_CALENDARS)
            }
        };
        let tasks = match provider {
            Provider::Google => missing(GOOGLE_TASKS),
            Provider::Microsoft => missing(GRAPH_TASKS),
            Provider::Fastmail => missing(calendar),
        };
        self.denied = Denied { tasks, contacts: missing(contacts), calendar: missing(calendar) };
        Ok(())
    }

    fn refreshed(mut self, previous: Self) -> Self {
        if self.refresh_token.is_empty() { self.refresh_token = previous.refresh_token; }
        if self.scope.is_none() { self.scope = previous.scope; }
        self.client_id = previous.client_id;
        self.provider = previous.provider;
        self
    }

    pub fn store(&self, acct: &Account, paths: &Paths) -> Result<Option<&'static str>> {
        let file = crate::config::edit::ConfigEdit::lock(&paths.config_file)?;
        let held = store_key::lock(paths)?;
        held.sign_in(acct, self.clone())?;
        let tasks = self.denied.tasks && acct.tasks_enabled();
        let warning = match (self.denied.contacts, self.denied.calendar) {
            (false,false) if tasks => "Tasks were turned off. Enable Tasks in Settings and sign in again to grant access.",
            _ if tasks => "Tasks and other services denied access were turned off. Enable them in Settings and sign in again.",
            (true, true) => "Contacts and Calendar were turned off. Enable them in Settings and sign in again to grant access.",
            (true, false) => "Contact sync was turned off. Enable Contacts in Settings and sign in again to grant access.",
            (false, true) => "Calendar was turned off. Enable Calendar in Settings and sign in again to grant access.",
            _ => return Ok(None),
        };
        file.disable_denied(&acct.name, self.denied.contacts, self.denied.calendar, tasks)?;
        log::warn!("{warning}");
        Ok(Some(warning))
    }

    pub(crate) fn calendar_granted(&self) -> bool { !self.denied.calendar }

    pub(crate) fn bearer(&self) -> &str { &self.access_token }
}

pub(crate) fn exchange(acct: &Account, s: SignIn, pasted: Option<&str>) -> Result<Token> {
    exchange_with_config(acct, oauth_cfg(acct)?, s, pasted)
}

fn exchange_with_config(acct: &Account, cfg: OAuthCfg<'_>, s: SignIn, pasted: Option<&str>) -> Result<Token> {
    let dynamic = s.provider == Provider::Fastmail && cfg.client_id.is_empty() && cfg.client_secret.is_none();
    anyhow::ensure!(s.account == acct.name
        && matches!(acct.auth, Auth::Oauth2 { provider, .. } if provider == s.provider)
        && (cfg.client_id == s.client_id || dynamic),
        "OAuth registration changed during sign-in. Sign in again.");
    let cfg = OAuthCfg { client_id: &s.client_id, ..cfg };
    let code = match (pasted, s.listener) {
        (Some(p), None) => callback::pasted(p, &s.state)?,
        (Some(_), Some(_)) => bail!("This sign-in requires a browser callback"),
        (None, None) => bail!("Paste the address the browser ended on"),
        (None, Some(listener)) => callback::receive(listener, &s.redirect, &s.state, s.deadline, &s.cancellation.0)?,
    };
    callback::check_active(s.deadline, &s.cancellation.0)?;
    let mut form = vec![
        ("grant_type", "authorization_code".into()), ("code", code),
        ("redirect_uri", s.redirect), ("code_verifier", s.verifier),
    ];
    let fastmail = matches!(acct.auth, Auth::Oauth2 { provider: Provider::Fastmail, .. });
    // Microsoft issues a token for one resource. Compare only the scopes
    // requested for this token, never Graph consent against an Outlook token.
    let mut requested = s.requested;
    if s.provider == Provider::Microsoft {
        if acct.receives_graph() {
            requested = requested.split_whitespace().filter(|scope| *scope != SMTP_SEND).collect::<Vec<_>>().join(" ");
        } else {
            requested = cfg.ep.scope.clone();
        }
        form.push(("scope", requested.clone()));
    }
    let mut tok = post_token(&cfg, form)?;
    tok.check_scopes(s.provider, &requested)?;
    if fastmail { tok.client_id = Some(s.client_id); }
    if tok.refresh_token.is_empty() {
        bail!("provider returned no refresh token");
    }
    Ok(tok)
}

pub fn authorize(acct: &Account, paths: &Paths, paste: bool) -> Result<()> {
    let config = crate::config::Config::load(&paths.config_file)?;
    let s = begin(acct, paste, &config)?;
    if requires_sign_out(acct, paths) {
        bail!("Sign out first with thurn-cli account sign-out ACCOUNT. {}", sign_out_notice(Provider::Google));
    }
    println!("Open this URL to sign in as {}:\n\n{}\n", crate::terminal_text(acct.user(), false), crate::terminal_text(&s.url, false));
    open_browser(&s.url);
    let pasted = if s.paste {
        println!("After signing in, the browser redirects to https://localhost/….");
        println!("Paste the full redirect URL here, even if the browser shows an error:");
        let mut line = String::new();
        std::io::stdin().lock().take(callback::MAX_REQUEST as u64 + 1).read_line(&mut line)?;
        Some(line)
    } else {
        None
    };
    if let Some(warning) = finish(acct, paths, s, pasted.as_deref())? { eprintln!("{warning}"); }
    println!("Saved token for {}.", crate::terminal_text(&acct.name, false));
    Ok(())
}

const GRAPH_TASKS: &str = "https://graph.microsoft.com/Tasks.ReadWrite";
const GOOGLE_TASKS: &str = "https://www.googleapis.com/auth/tasks";

pub(crate) async fn graph_tasks_token(acct:&Account, paths:&Paths) -> Result<String> {
    graph_token_for(acct,paths,vec![GRAPH_TASKS],"tasks",None).await
}

const GRAPH_CONTACTS: &str = "https://graph.microsoft.com/Contacts.ReadWrite";
const GRAPH_CALENDARS: &str = "https://graph.microsoft.com/Calendars.ReadWrite";
static REFRESH: std::sync::Mutex<()> = std::sync::Mutex::new(());
const SMTP_SEND: &str = "https://outlook.office.com/SMTP.Send";
const GRAPH_MAIL_RW: &str = "https://graph.microsoft.com/Mail.ReadWrite";

pub async fn graph_mail_token(acct: &Account, paths: &Paths) -> Result<String> {
    graph_token_for(acct, paths, vec![GRAPH_MAIL_RW], "mail sync", None).await
}
pub(crate) async fn graph_mail_token_except(acct: &Account, paths: &Paths, rejected: &str) -> Result<String> {
    graph_token_for(acct, paths, vec![GRAPH_MAIL_RW], "mail sync", Some(rejected)).await
}
const GRAPH_MAIL_SEND: &str = "https://graph.microsoft.com/Mail.Send";

fn calendars_on(acct: &Account) -> bool {
    acct.cal.as_ref().is_some_and(|d| d.enabled != Some(false))
}

/// Graph scopes for the account’s enabled contacts and calendars.
fn graph_scopes(acct: &Account) -> Vec<&'static str> {
    let mut v = vec![];
    if contacts_on(acct) {
        v.push(GRAPH_CONTACTS);
    }
    if calendars_on(acct) {
        v.push(GRAPH_CALENDARS);
    }
    v
}

/// Request consent for enabled services together so Graph can obtain its own token later.
fn consent_scope(acct: &Account, base: &str, config: &crate::config::Config) -> String {
    let mut s = base.to_owned();
    match &acct.auth {
        Auth::Oauth2 { provider: Provider::Microsoft, .. } => {
            if !acct.mail_enabled { return s; }
            // Request Mail.Send only for Graph submission. Tenant policy may block unnecessary scopes.
            if acct.receives_graph() && !acct.sends_through_graph() { s += &format!(" {SMTP_SEND}"); }
            if acct.tasks_enabled() { s += &format!(" {GRAPH_TASKS}"); }
            let send = acct.sends_through_graph().then_some(GRAPH_MAIL_SEND);
            for g in graph_scopes(acct).into_iter().chain(send) {
                s += &format!(" {g}");
            }
        }
        Auth::Oauth2 { provider: Provider::Fastmail, .. } => {
            if !acct.mail_enabled { s = "offline_access".into(); }
            if contacts_on(acct) { s += " urn:ietf:params:oauth:scope:contacts"; }
            if calendars_on(acct) || acct.tasks_enabled() { s += " urn:ietf:params:oauth:scope:calendars"; }
        }
        Auth::Oauth2 { provider: Provider::Google, .. } => {
            // A DAV account can also use this registration for its own sign-in.
            let linked = |kind| config.dav.iter().any(|d| d.kind == kind && d.enabled != Some(false)
                && d.oauth_account.as_deref() == Some(acct.name.as_str()));
            let uses = |dav: &crate::config::Dav| dav.enabled != Some(false)
                && dav.oauth_account.as_deref() == Some(acct.name.as_str());
            let mut scopes = vec![];
            if acct.mail_enabled && acct.mail_oauth().is_some() { scopes.push(base); }
            if contacts_on(acct) || linked(crate::config::DavKind::Carddav) || config.accounts.iter().any(|a| a.dav.as_ref().is_some_and(uses)) {
                scopes.push("https://www.googleapis.com/auth/carddav");
            }
            if calendars_on(acct) || linked(crate::config::DavKind::Caldav) || config.accounts.iter().any(|a| a.cal.as_ref().is_some_and(uses)) {
                scopes.push("https://www.googleapis.com/auth/calendar");
            }
            if acct.tasks_enabled() { scopes.push(GOOGLE_TASKS); }
            s = scopes.join(" ");
        }
        _ => {}
    }
    s
}

fn contacts_on(acct: &Account) -> bool {
    acct.dav.as_ref().is_some_and(|d| d.enabled != Some(false))
}

/// Exchange the account refresh token for a Graph token scoped to contacts and calendars.
pub async fn graph_token(acct: &Account, paths: &Paths) -> Result<String> {
    graph_token_for(acct, paths, graph_scopes(acct), "contacts/calendar", None).await
}

/// Keep the sending token separate so older grants without Mail.Send still work for contacts and calendars.
pub async fn graph_send_token(acct: &Account, paths: &Paths) -> Result<String> {
    graph_token_for(acct, paths, vec![GRAPH_MAIL_SEND], "sending", None).await
}

async fn graph_token_for(acct: &Account, paths: &Paths, scopes: Vec<&'static str>, what: &'static str, rejected: Option<&str>) -> Result<String> {
    if let Some(t) = crate::config::graph_endpoint::fixture_token()? {
        return Ok(t);
    }
    anyhow::ensure!(acct.is_microsoft(), "Graph requires Microsoft OAuth");
    let rejected = rejected.map(str::to_owned);
    let acct = acct.clone();
    let paths = paths.clone();
    tokio::task::spawn_blocking(move || {
        let held = store_key::lock(&paths)?;
        let main = Key::primary(&acct.name);
        let tag: String = scopes
            .iter()
            .map(|s| match *s {
                GRAPH_TASKS => 'd',
                GRAPH_CONTACTS => 'k',
                GRAPH_MAIL_SEND => 's',
                GRAPH_MAIL_RW => 'm',
                SMTP_SEND => 't',
                _ => 'c',
            })
            .collect();
        let cache = main.graph(&tag)?;
        if let Some(store_key::Entry { token: t, .. }) = store_key::read(&paths, &cache)?
            && t.expires_at > jiff::Timestamp::now().as_second() + 120
            && rejected.as_ref() != Some(&t.access_token)
        {
            return Ok(t.access_token);
        }
        let mut tok = held.load(&acct.name, &main).with_context(|| format!("no OAuth token for {}: sign in first", acct.name))?;
        anyhow::ensure!(tok.provider.is_none_or(|p| p == Provider::Microsoft) && tok.client_id.is_none(), "Sign in again with Microsoft.");
        let cfg = oauth_cfg(&acct)?;
        let new = post_token(
            &cfg,
            vec![
                ("grant_type", "refresh_token".into()),
                ("refresh_token", tok.refresh_token.clone()),
                ("scope", format!("{} offline_access", scopes.join(" "))),
            ],
        )
        .map_err(|e| {
            let s = format!("{e:#}");
            if s.contains("AADSTS65001") || s.contains("consent_required") {
                let first = if scopes.contains(&GRAPH_MAIL_SEND) && !acct.sends_through_graph() {
                    "turn on Send through Microsoft Graph for it (Account Settings → Servers), then "
                } else {
                    ""
                };
                // Preserve the AADSTS code so users can distinguish missing consent from required admin approval.
                e.context(format!("{} hasn't allowed {what} through Microsoft Graph yet: {first}sign in again (Account Settings → Servers → Sign In Again; if Microsoft says \"Approval required\", an administrator of your organization has to approve it first)", acct.name))
            } else if e.is::<SignInRequired>() {
                e.context(format!("Microsoft could not renew access for {what}. Please sign in again in Account Settings → Servers."))
            } else {
                e.context(format!("getting a Microsoft 365 token for {}", acct.name))
            }
        })?;
        // A rotated refresh token must also be saved for subsequent mail requests.
        if !new.refresh_token.is_empty() && new.refresh_token != tok.refresh_token {
            tok.refresh_token = new.refresh_token.clone();
            held.save(&main, tok)?;
        }
        held.save(&cache, Token { provider: Some(Provider::Microsoft), refresh_token: String::new(), ..new.clone() })?;
        Ok(new.access_token)
    })
    .await?
}

/// Rotate and persist the refresh token when renewing an expired access token.
pub async fn access_token(acct: &Account, paths: &Paths) -> Result<String> {
    if acct.receives_graph() { return graph_token_for(acct, paths, vec![SMTP_SEND], "SMTP submission", None).await; }
    access_token_except(acct, paths, None).await
}

/// If another worker already renewed the rejected token, reuse its replacement.
pub(crate) async fn access_token_except(acct: &Account, paths: &Paths, rejected: Option<&str>) -> Result<String> {
    let rejected = rejected.map(str::to_owned);
    let acct = acct.clone();
    let paths = paths.clone();
    tokio::task::spawn_blocking(move || {
        // A provider may rotate a refresh token on use. Concurrent mail and DAV
        // workers must re-read it after any in-flight refresh completes.
        let held = store_key::lock(&paths)?;
        let key = Key::primary(&acct.name);
        let tok = held.load(&acct.name, &key).with_context(|| format!("no OAuth token for {}: sign in (Account Settings, or `thurn-cli auth {}`)", acct.name, acct.name))?;
        let fastmail = matches!(acct.auth, Auth::Oauth2 { provider: Provider::Fastmail, .. });
        anyhow::ensure!(tok.provider.is_none_or(|p| Some(p) == acct.oauth_provider()) && fastmail == tok.client_id.is_some(), "sign in again with the configured provider");
        if tok.expires_at > jiff::Timestamp::now().as_second() + 120 && rejected.as_ref() != Some(&tok.access_token) {
            return Ok(tok.access_token);
        }
        let mut cfg = oauth_cfg(&acct)?;
        if let Some(id) = &tok.client_id {
            anyhow::ensure!(cfg.client_secret.is_none() || cfg.client_id == id, "OAuth registration changed. Sign in again.");
            cfg.client_id = id;
        }
        let mut form = vec![("grant_type", "refresh_token".to_string()), ("refresh_token", tok.refresh_token.clone())];
        // Omit scopes on Google refresh to retain prior grants. Microsoft needs a resource-specific scope.
        if matches!(acct.auth, Auth::Oauth2 { provider: Provider::Microsoft, .. }) {
            form.push(("scope", cfg.ep.scope.clone()));
        }
        let new = post_token(&cfg, form)
        .with_context(|| format!("refreshing token for {} (run `thurn-cli auth {}`?)", acct.name, acct.name))?;
        let new = new.refreshed(tok);
        held.save(&key, new.clone())?;
        Ok(new.access_token)
    })
    .await?
}

#[cfg(test)]
mod grant_tests;

#[cfg(test)]
mod http_tests {
    use super::*;
    use std::io::{BufReader, Write};

    #[test]
    fn graph_overrides_precede_credential_io() -> Result<()> {
        // Each case needs a fresh process for the immutable endpoint. Poll with no Tokio
        // runtime: entering the blocking token loader (file/keyring/vault/refresh) would panic.
        const CASE: &str = "THURN_TEST_GRAPH_CASE";
        const CONFIG: &str = r#"
            [[account]]
            name = "test"
            [[account.identity]]
            address = "me@example.test"
            [account.graph]
            receive = true
            [account.auth]
            method = "oauth2"
            provider = "microsoft"
            client_id = "test-client"
        "#;
        let Ok(case) = std::env::var(CASE) else {
            let home = crate::platform::permissions::temp_dir(&std::env::temp_dir(), "thurn-graph-")?;
            std::fs::write(home.path().join(".thurn-fixture-profile"), [])?;
            std::fs::write(home.path().join("config.toml"), CONFIG)?;
            for case in ["url", "token", "both"] {
                let mut cmd = std::process::Command::new(std::env::current_exe()?);
                cmd.args(["--exact", "oauth::http_tests::graph_overrides_precede_credential_io"])
                    .env(CASE, case).env("THURN_HOME", home.path())
                    .env_remove("THURN_GRAPH_URL").env_remove("THURN_GRAPH_TOKEN");
                if case != "token" { cmd.env("THURN_GRAPH_URL", "http://localhost:8888/v1.0"); }
                if case != "url" { cmd.env("THURN_GRAPH_TOKEN", "test-only"); }
                let run = cmd.output()?;
                assert!(run.status.success() && String::from_utf8_lossy(&run.stdout).contains("1 passed"), "{run:?}");
            }
            return Ok(());
        };
        let cfg: crate::config::Config = toml::from_str(CONFIG)?;
        let acct = &cfg.accounts[0];
        let paths = Paths::discover()?;
        fn immediate<T>(f: impl Future<Output = Result<T>>) -> Result<T> {
            use std::task::{Context, Poll, Waker};
            match std::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
                Poll::Ready(r) => r, Poll::Pending => panic!("unexpected credential I/O"),
            }
        }
        let valid = case == "both";
        for result in [immediate(graph_token(acct, &paths)), immediate(graph_mail_token(acct, &paths)),
                       immediate(graph_send_token(acct, &paths)), immediate(access_token(acct, &paths))] {
            if valid { assert_eq!(result?, "test-only"); } else { assert!(result.is_err()); }
        }
        assert_eq!(crate::graph::client::Graph::new("unused".into()).is_ok(), valid);
        assert_eq!(immediate(crate::graph::client::Graph::for_mail(acct, &paths)).is_ok(), valid);
        // A synchronous lookup can complete on the first poll, even without Tokio.
        assert_eq!(migrate(&paths).is_ok(), valid);
        assert!(!crate::secrets::credentials_read());
        assert!(!paths.data_dir.join("credentials.lock").try_exists()?);
        Ok(())
    }

    pub(super) fn endpoint(status: &'static str, body: &'static str) -> (String, std::thread::JoinHandle<(String, String)>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/oauth", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /oauth ") || line.starts_with("POST /rotate "));
            let mut length = None;
            let mut content_type = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" { break; }
                let (name, value) = line.split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = Some(value.trim().parse::<usize>().unwrap()),
                    "content-type" => content_type = value.trim().to_owned(),
                    _ => {}
                }
            }
            let mut request = vec![0; length.unwrap()];
            reader.read_exact(&mut request).unwrap();
            write!(socket, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            (content_type, String::from_utf8(request).unwrap())
        });
        (url, server)
    }

    fn config(token: String) -> OAuthCfg<'static> {
        let mut ep = endpoints(Provider::Google, "");
        ep.token = token;
        OAuthCfg { ep, client_id: "desktop", client_secret: Some("a+b&c=d".into()) }
    }

    #[tokio::test]
    async fn refresh_encodes_form_and_returns_rotated_token() {
        let (url, server) = endpoint("200 OK", r#"{"access_token":"new","refresh_token":"rotated","expires_in":3600}"#);
        let token = tokio::task::spawn_blocking(move || post_token(&config(url), vec![
            ("grant_type", "refresh_token".into()), ("refresh_token", "ré +/%".into()),
        ])).await.unwrap().unwrap();
        assert_eq!(token.bearer(), "new");
        assert_eq!(token.refresh_token, "rotated");
        let (mime, body) = server.join().unwrap();
        assert_eq!(mime, "application/x-www-form-urlencoded");
        assert_eq!(body, "grant_type=refresh_token&refresh_token=r%C3%A9+%2B%2F%25&client_id=desktop&client_secret=a%2Bb%26c%3Dd");
    }

    #[test]
    fn microsoft_browser_callback_uses_localhost_and_listener_port() {
        let mut config: crate::config::Config = toml::from_str(r#"[[account]]
name="work"
[[account.identity]]
address="me@example.org"
[account.graph]
receive=true
[account.auth]
method="oauth2"
provider="microsoft"
"#).unwrap();
        for id in [None, Some("custom")] {
            if let Auth::Oauth2 { client_id, .. } = &mut config.accounts[0].auth { *client_id = id.map(str::to_owned); }
            if let Some(expected) = id.or_else(|| default_client_id(Provider::Microsoft)) {
                check_browser_callback(&config, expected, None);
            } else {
                assert!(begin(&config.accounts[0], false, &config).is_err());
            }
        }
    }

    #[test]
    fn google_redirect_is_loopback_ip() {
        let config: crate::config::Config = toml::from_str(r#"[[account]]
name="gmail"
[[account.identity]]
address="me@example.org"
[account.imap]
host="imap.gmail.com"
user="me@example.org"
[account.auth]
method="oauth2"
provider="google"
client_id="desktop-client"
client_secret="test-secret"
"#).unwrap();
        assert!(begin(&config.accounts[0], true, &config).err().unwrap().to_string().contains("--paste"));
        check_browser_callback(&config, "desktop-client", Some("test-secret"));
        let mut config = config;
        let acct = &mut config.accounts[0];
        crate::secrets::set("client_secret", &acct.name, &encode_client_secret(acct, "stored-secret").unwrap()).unwrap();
        if let Auth::Oauth2 { client_secret, client_secret_stored, .. } = &mut acct.auth {
            *client_secret = None;
            *client_secret_stored = true;
        }
        check_browser_callback(&config, "desktop-client", Some("stored-secret"));
        let acct = &mut config.accounts[0];
        if let Auth::Oauth2 { client_id, .. } = &mut acct.auth {
            *client_id = Some("other-client".into());
        }
        assert!(oauth_cfg(acct).is_err());
        if let Auth::Oauth2 { client_id, provider, .. } = &mut acct.auth {
            *client_id = Some("desktop-client".into());
            *provider = Provider::Microsoft;
        }
        assert!(oauth_cfg(acct).is_err());
        crate::secrets::delete("client_secret", &acct.name).unwrap();
        assert!(oauth_cfg(acct).is_err());
    }

    fn check_browser_callback(config: &crate::config::Config, expected_id: &str, expected_secret: Option<&str>) {
        let acct = &config.accounts[0];
        let sign = begin(acct, false, config).unwrap();
        check_authorization(config, &sign, expected_secret);
        assert!(!sign.paste);
        let addr = sign.listener.as_ref().unwrap().local_addr().unwrap();
        assert!(addr.ip().is_loopback() && addr.port() != 0);
        let host = if acct.is_microsoft() { "localhost" } else { "127.0.0.1" };
        let redirect = format!("http://{host}:{}/", addr.port());
        let url = reqwest::Url::parse(&sign.url).unwrap();
        assert!(url.query_pairs().any(|(k, v)| k == "redirect_uri" && v == redirect));
        assert!(url.query_pairs().any(|(k, v)| k == "client_id" && v == expected_id));

        assert!(!url.query_pairs().any(|(k, _)| k == "client_secret"));
        let (token_url, server) = endpoint("200 OK", r#"{"access_token":"access","refresh_token":"refresh","expires_in":3600}"#);
        let mut cfg = oauth_cfg(acct).unwrap();
        cfg.ep.token = token_url;
        let mut browser = std::net::TcpStream::connect(addr).unwrap();
        write!(browser, "GET /?code=sample&state={} HTTP/1.1\r\nHost: {host}:{}\r\n\r\n", sign.state, addr.port()).unwrap();
        let token = exchange_with_config(acct, cfg, sign, None).unwrap();
        assert_eq!(token.bearer(), "access");
        let (mime, body) = server.join().unwrap();
        assert_eq!(mime, "application/x-www-form-urlencoded");
        let form: std::collections::HashMap<_, _> = form_urlencoded::parse(body.as_bytes()).collect();
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["redirect_uri"], redirect);
        assert_eq!(form["code"], "sample");
        assert_eq!(form.get("client_secret").map(|v| v.as_ref()), expected_secret);
        assert_eq!(form["client_id"], expected_id);
        assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
            url.query_pairs().find(|(k, _)| k == "code_challenge").unwrap().1);
    }

    #[test]
    fn token_errors_keep_consent_codes_and_reject_redirects() {
        let (url, server) = endpoint("400 Bad Request", r#"{"error":"invalid_grant","error_description":"AADSTS65001"}"#);
        let err = post_token(&config(url), vec![("code", "test".into())]).err().unwrap();
        assert_eq!(err.to_string(), "invalid_grant: AADSTS65001");
        server.join().unwrap();

        let (url, server) = endpoint("307 Temporary Redirect\r\nLocation: /other", r#"{"access_token":"unexpected"}"#);
        let err = post_token(&config(url), vec![("code", "test".into())]).err().unwrap();
        assert!(err.to_string().contains("307"));
        server.join().unwrap();
    }

    #[test]
    fn fastmail_registration_sends_metadata_as_json() {
        let (url, server) = endpoint("201 Created", r#"{"scope":"mail offline_access","client_id":"registered","redirect_uris":["http://127.0.0.1/oauth/fastmail"]}"#);
        assert_eq!(register_client(&url, "{}", "mail offline_access").unwrap(), "registered");
        let (mime, body) = server.join().unwrap();
        assert_eq!(mime, "application/json");
        let request: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(request["scope"], "mail offline_access");
        assert_eq!(request["token_endpoint_auth_method"], "none");
        assert_eq!(request["redirect_uris"][0], "http://127.0.0.1/oauth/fastmail");
    }
}

#[test]
fn google_accounts_without_an_override_use_only_complete_build_credentials() {
    let cfg: crate::config::Config = toml::from_str(r#"[[account]]
name="gmail"
[[account.identity]]
address="me@example.org"
[account.imap]
host="imap.gmail.com"
user="me@example.org"
[account.auth]
method="oauth2"
provider="google"
"#).unwrap();
    let mut acct = cfg.accounts[0].clone();
    let built_in = option_env!("THURN_GOOGLE_CLIENT_ID").is_some_and(|s| !s.trim().is_empty())
        && option_env!("THURN_GOOGLE_CLIENT_SECRET").is_some_and(|s| !s.trim().is_empty());
    assert_eq!(default_client_id(Provider::Google).is_some(), built_in);
    for id in [None, Some("  ")] {
        if let Auth::Oauth2 { client_id, .. } = &mut acct.auth { *client_id = id.map(str::to_owned); }
        let resolved = oauth_cfg(&acct);
        assert_eq!(missing_registration(&acct), !built_in);
        if let Some(id) = default_client_id(Provider::Google) {
            let resolved = resolved.unwrap();
            assert!(resolved.client_id == id);
            assert!(resolved.client_secret.as_deref() == option_env!("THURN_GOOGLE_CLIENT_SECRET").map(str::trim));
        } else {
            let error = resolved.err().unwrap().context("connecting to IMAP");
            assert!(crate::sync::retry::needs_sign_in(&error));
        }
    }
    // A custom ID can never borrow the build's client secret.
    if let Auth::Oauth2 { client_id, .. } = &mut acct.auth { *client_id = Some("custom".into()); }
    let custom = oauth_cfg(&acct).unwrap();
    assert!(!missing_registration(&acct));
    assert_eq!(custom.client_id, "custom");
    assert!(custom.client_secret.is_none());
}

#[cfg(test)]
fn check_authorization(cfg: &crate::config::Config, sign: &SignIn, secret: Option<&str>) {
    let url = reqwest::Url::parse(&sign.url).unwrap();
    assert_eq!(url.scheme(), "https");
    assert!(url.fragment().is_none() && url.username().is_empty() && url.password().is_none());
    assert_eq!(sign.listener.as_ref().unwrap().local_addr().unwrap().ip(), std::net::Ipv4Addr::LOCALHOST);
    for (key, value) in url.query_pairs() {
        assert!(matches!(&*key, "client_id" | "response_type" | "redirect_uri" | "scope" | "code_challenge"
            | "code_challenge_method" | "state" | "login_hint" | "prompt" | "access_type" | "resource"));
        assert!(!value.contains(&sign.verifier));
        assert!(!secret.is_some_and(|s| value.contains(s)));
    }
    let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(params["response_type"], "code");
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["code_challenge"].len(), 43);
    assert_eq!(params["code_challenge"], URL_SAFE_NO_PAD.encode(Sha256::digest(sign.verifier.as_bytes())));
    assert_eq!(params["state"], sign.state);
    let next = begin(&cfg.accounts[0], false, cfg).unwrap();
    assert!(next.state != sign.state && next.verifier != sign.verifier);
}

#[cfg(test)]
pub(crate) fn test_tls(url: &str) -> Result<()> {
    oauth_client()?.get(url).send()?;
    Ok(())
}

#[test]
fn fastmail_sign_in_uses_loopback_pkce_and_enabled_resources() {
    let cfg: crate::config::Config = toml::from_str(r#"[[account]]
name="fm"
[[account.identity]]
address="me@custom.example"
[account.jmap]
url="https://api.fastmail.com"
user="me@custom.example"
[account.auth]
method="oauth2"
provider="fastmail"
client_id="https://thurn.example/oauth/client.json"
[account.cal]
enabled=true
"#).unwrap();
    let signin = begin(&cfg.accounts[0], false, &cfg).unwrap();
    check_authorization(&cfg, &signin, None);
    assert!(signin.redirect().starts_with("http://127.0.0.1:"));
    let url = reqwest::Url::parse(&signin.url).unwrap();
    assert_eq!(url.host_str(), Some("api.fastmail.com"));
    let get = |k: &str| url.query_pairs().find(|(key, _)| key == k).unwrap().1.into_owned();
    assert!(!signin.paste);
    assert_eq!(get("client_id"), "https://thurn.example/oauth/client.json");
    assert_eq!(get("redirect_uri"), signin.redirect());
    assert_eq!(get("code_challenge_method"), "S256");
    assert!(get("scope").contains("scope:calendars"));
    assert!(!get("scope").contains("scope:contacts"));
    assert_eq!(url.query_pairs().filter(|(k, _)| k == "resource").count(), 2);

    let mut account = cfg.accounts[0].clone();
    if let Auth::Oauth2 { client_id, .. } = &mut account.auth { *client_id = None; }
    let defaults = oauth_cfg(&account).unwrap();
    assert!(defaults.client_secret.is_none());
    let metadata_url = fastmail_client_id();
    if FASTMAIL_METADATA.is_none() && FASTMAIL_METADATA_URL.is_none() {
        let published: serde_json::Value = serde_json::from_str(include_str!("../../../oauth/fastmail.json")).unwrap();
        assert_eq!(defaults.client_id, published["client_id"].as_str().unwrap());
    }
    if !metadata_url.is_empty() {
        let signin = begin(&account, false, &cfg).unwrap();
        let url = reqwest::Url::parse(&signin.url).unwrap();
        assert!(url.query_pairs().any(|(k, v)| k == "client_id" && v == metadata_url));
    }
}

#[test]
fn redirect_parsing() {
    let ok = "https://localhost/?code=M.C5%2Bxyz&state=abc&session_state=1";
    assert_eq!(callback::pasted(ok, "abc").unwrap(), "M.C5+xyz");
    assert_eq!(callback::pasted("  code=k&state=abc\n", "abc").unwrap(), "k");
    assert!(callback::pasted(ok, "other").is_err(), "state must match");
    let denied = "https://localhost/?error=access_denied&error_description=AADSTS65004%3A+declined&state=abc";
    assert!(callback::pasted(denied, "abc").unwrap_err().to_string().contains("AADSTS65004"));
}

#[test]
fn graph_sending_is_asked_for_when_on() {
    let toml = |send: bool| format!("[[account]]\nname = 'r'\n[[account.identity]]\naddress = 'm@r.example'\n[account.imap]\nhost = 'outlook.office365.com'\nuser = 'm@r.example'\n[account.smtp]\nhost = 'smtp.office365.com'\n[account.auth]\nmethod = 'oauth2'\nprovider = 'microsoft'\nclient_id = 'test-client'\n[account.graph]\nsend = {send}\n");
    for on in [true, false] {
        let mut cfg: crate::config::Config = toml::from_str(&toml(on)).unwrap();
        let url = begin(&cfg.accounts[0], true, &cfg).unwrap().url;
        assert_eq!(url.contains("Mail.Send"), on, "{url}");
        assert!(!url.contains("Mail.ReadWrite"));
        cfg.accounts[0].imap = None;
        cfg.accounts[0].graph.as_mut().unwrap().receive = true;
        let url = begin(&cfg.accounts[0], true, &cfg).unwrap().url;
        assert!(url.contains("Mail.ReadWrite"));
        assert!(!url.contains("IMAP.AccessAsUser.All"));
        assert_eq!(url.contains("Mail.Send"), on);
        assert_eq!(url.contains("SMTP.Send"), !on);
    }
}
