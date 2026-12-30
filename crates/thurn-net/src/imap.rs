//! Connect and authenticate to IMAP using TLS or STARTTLS and password or XOAUTH2
//! authentication.

pub mod object_ids;
pub mod replies;
pub mod activity;
mod nesting;
use std::time::Duration;

use crate::config::{Account, Auth, Security};
use crate::{Paths, oauth};
use anyhow::{Context, Result, anyhow, bail};
use async_imap::{Client, Session};
use std::fmt::Debug;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send + Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Debug> Io for T {}

pub type Conn = Session<Box<dyn Io>>;

pub struct Connected {
    pub session: Conn,
    pub condstore: bool,
    pub qresync: bool,
    pub objectid: bool,
    pub idle: bool,
    /// Fall back to COPY and expunge when the server lacks RFC 6851 MOVE.
    pub move_cmd: bool,
    /// UIDPLUS: UID EXPUNGE removes just one message.
    pub uidplus: bool,
}

fn tls() -> TlsConnector {
    TlsConnector::from(Arc::new(crate::webpki_tls_config()))
}

async fn wrap_tls(host: &str, tcp: activity::Watched<TcpStream>) -> Result<Box<dyn Io>> {
    let name = ServerName::try_from(host.to_string())?;
    Ok(Box::new(tls().connect(name, tcp).await?))
}

pub async fn connect(acct: &Account, paths: &Paths) -> Result<Connected> {
    acct.require_mail()?;
    let im = acct.imap.as_ref().with_context(|| format!("account {} is not an IMAP account", acct.name))?;
    acct.check_oauth_mail()?;
    let host = im.security.connect_host(&im.host, "IMAP")?;
    let login = credentials(acct, paths).await?;
    tokio::time::timeout(Duration::from_secs(30), async {
        let tcp = activity::connect_socket(host, im.port())
            .await
            .with_context(|| format!("connecting to {}:{}", im.host, im.port()))?;
        let tcp = activity::Watched::new(tcp);
        let stream: Box<dyn Io> = match im.security {
            Security::Tls => wrap_tls(&im.host, tcp).await?,
            Security::Plain => Box::new(tcp),
            Security::Starttls => {
                let (tcp, _) = nesting::Nesting::new(tcp);
                let mut c = Client::new(tcp);
                c.read_response().await?.ok_or_else(|| anyhow!("no greeting"))?;
                c.run_command_and_check_ok("STARTTLS", None).await?;
                wrap_tls(&im.host, c.into_inner().into_inner()).await?
            }
        };
        let (stream, guard) = nesting::Nesting::new(stream);
        let mut client = Client::new(Box::new(stream) as Box<dyn Io>);
        if im.security != Security::Starttls {
            client.read_response().await?.ok_or_else(|| anyhow!("no greeting from {}", im.host))?;
        }

        authenticate_guarded(acct, login, client, Some(guard)).await
    }).await.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "IMAP connection timed out"))?
}

pub async fn credentials(acct: &Account, paths: &Paths) -> Result<String> {
    match &acct.auth {
        Auth::Password { .. } => password(acct).await,
        Auth::Token { .. } => bail!("account {}: token sign-in is for JMAP accounts", acct.name),
        Auth::Oauth2 { mail_password: true, .. } => password(acct).await,
        Auth::Oauth2 { .. } => oauth::access_token(acct, paths).await,
    }
}

#[cfg(any(test, feature = "test-support"))]
pub async fn authenticate(acct: &Account, login: String, client: Client<Box<dyn Io>>) -> Result<Connected> {
    authenticate_guarded(acct, login, client, None).await
}

fn login_error(error: async_imap::error::Error) -> anyhow::Error {
    if let async_imap::error::Error::No(detail) = &error {
        let detail = detail.to_ascii_lowercase();
        if ["authenticationfailed", "authentication failed", "invalid credentials", "login failed",
            "invalid password", "invalid login", "authenticate failed", "authorizationfailed"]
            .iter().any(|s| detail.contains(s))
        {
            return anyhow::Error::new(error).context(crate::oauth::SignInRequired("IMAP rejected the sign-in".into()));
        }
    }
    anyhow::Error::new(error).context("IMAP login failed")
}

#[test]
fn only_rejected_imap_credentials_require_sign_in() {
    use async_imap::error::Error;
    use crate::retry::needs_sign_in;
    assert!(needs_sign_in(&login_error(Error::No("[AUTHENTICATIONFAILED] Incorrect credentials".into()))));
    assert!(!needs_sign_in(&login_error(Error::No("[UNAVAILABLE] Try later".into()))));
    assert!(!needs_sign_in(&login_error(Error::ConnectionLost)));
}

/// `guard` watches the stream below `client`. COMPRESS moves the watch above decompression.
async fn authenticate_guarded(acct: &Account, login: String, client: Client<Box<dyn Io>>, guard: Option<nesting::Handle>) -> Result<Connected> {
    let im = acct.imap.as_ref().context("Missing IMAP settings")?;
    let mut session = if acct.mail_oauth().is_some() {
        client.authenticate("XOAUTH2", XOauth2 { user: im.user.clone(), token: login })
            .await.map_err(|(e, _)| login_error(e))?
    } else {
        client.login(&im.user, login).await.map_err(|(e, _)| login_error(e))?
    };
    log::trace!("IMAP sign-in succeeded ({})", if acct.mail_oauth().is_some() { "XOAUTH2" } else { "password" });
    let mut caps = session.capabilities().await?;
    // RFC 4978 compression reduces bandwidth for text-heavy mailboxes.
    if caps.has_str("COMPRESS=DEFLATE") && std::env::var_os("THURN_NO_COMPRESS").is_none() {
        session = session.compress(|s| {
            if let Some(guard) = &guard {
                guard.release();
            }
            Box::new(nesting::Nesting::new(s).0) as Box<dyn Io>
        }).await.context("COMPRESS DEFLATE")?;
        caps = session.capabilities().await?;
    }
    Ok(Connected {
        condstore: caps.has_str("CONDSTORE") || caps.has_str("QRESYNC"),
        qresync: caps.has_str("QRESYNC") && caps.has_str("ENABLE"),
        objectid: caps.has_str("OBJECTID"),
        idle: caps.has_str("IDLE"),
        move_cmd: caps.has_str("MOVE"),
        uidplus: caps.has_str("UIDPLUS"),
        session,
    })
}

/// The account's password: from password_cmd, the config, or the keyring.
pub async fn password(acct: &Account) -> Result<String> {
    let mut value = match &acct.auth {
        Auth::Oauth2 { mail_password: false, .. } => bail!("account {} signs in with OAuth, not a password", acct.name),
        Auth::Password { password_cmd: Some(cmd), .. } | Auth::Oauth2 { password_cmd: Some(cmd), .. } => run_password_cmd(cmd).await,
        Auth::Password { password: Some(p), .. } | Auth::Oauth2 { password: Some(p), .. } => Ok(p.clone()),
        Auth::Token { token_cmd: Some(cmd), .. } => run_password_cmd(cmd).await,
        Auth::Token { token: Some(t), .. } => Ok(t.clone()),
        Auth::Password { .. } | Auth::Oauth2 { .. } | Auth::Token { .. } => {
            let name = acct.name.clone();
            tokio::task::spawn_blocking(move || crate::secrets::lookup("password", &name))
                .await??
                .with_context(|| format!("account {}: no password (enter it in Account Settings, or set password_cmd)", acct.name))
        }
    }?;
    if acct.icloud_server() {
        normalize_icloud_password(&mut value)?;
    }
    Ok(value)
}

// A pasted Apple app-specific password may include a trailing line break.
// Apply this on read too, so existing keyring entries work without rewriting them.
pub fn normalize_icloud_password(value: &mut String) -> Result<()> {
    let trimmed = value.trim();
    anyhow::ensure!(!trimmed.is_empty() && !trimmed.contains(char::is_whitespace),
        "Enter the Apple app-specific password without spaces or line breaks.");
    if trimmed.len() != value.len() {
        *value = trimmed.to_owned();
    }
    Ok(())
}

pub(crate) async fn run_password_cmd(cmd: &str) -> Result<String> {
    let out = tokio::process::Command::from(crate::configured_command(cmd)?).output().await?;
    if !out.status.success() {
        bail!("password_cmd failed with {}", out.status);
    }
    let s = String::from_utf8(out.stdout)?;
    Ok(s.lines().next().unwrap_or("").to_string())
}

struct XOauth2 {
    user: String,
    token: String,
}

impl async_imap::Authenticator for XOauth2 {
    type Response = String;
    fn process(&mut self, _challenge: &[u8]) -> String {
        format!("user={}\x01auth=Bearer {}\x01\x01", self.user, self.token)
    }
}

/// Compress sorted UIDs into an IMAP sequence set: 1:5,7,9:12
pub fn uid_set(uids: &[u32]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < uids.len() {
        let start = uids[i];
        while i + 1 < uids.len() && uids[i + 1] == uids[i] + 1 {
            i += 1;
        }
        if !out.is_empty() {
            out.push(',');
        }
        if uids[i] == start {
            out.push_str(&start.to_string());
        } else {
            out.push_str(&format!("{start}:{}", uids[i]));
        }
        i += 1;
    }
    out
}

#[test]
fn tls_config_builds() {
    let _ = tls();
}

#[test]
fn uid_sets() {
    assert_eq!(uid_set(&[1, 2, 3, 5, 7, 8]), "1:3,5,7:8");
    assert_eq!(uid_set(&[4]), "4");
}
