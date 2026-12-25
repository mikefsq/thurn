//! JMAP sessions, sign-in and method calls.
pub mod collections;
pub mod transport;
pub use crate::config::endpoints::jmap_url as server_url;
pub use transport::Client;
use crate::config::{Account, Auth};
use crate::retry::unauthorized;
use crate::{Paths, oauth};
use anyhow::{Context, Result};
use jmap_client::client::Credentials;

pub async fn connect(acct: &Account, paths: &Paths) -> Result<Client> {
    acct.require_mail()?;
    let client = session(acct, paths).await?;
    anyhow::ensure!(!client.account.is_empty(), "JMAP session has no primary mail account");
    require_capability(&client, "urn:ietf:params:jmap:mail")?;
    Ok(client)
}

pub fn bearer(client: &Client) -> Option<&str> {
    client.headers.get(reqwest::header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

pub fn sign_in_error(error: anyhow::Error) -> anyhow::Error {
    if unauthorized(&error) {
        error.context("JMAP rejected the credentials. Check the account sign-in in Settings.")
    } else { error }
}

fn check_endpoint(base: &reqwest::Url, endpoint: &str) -> Result<()> {
    // An authenticated session may advertise regional HTTPS endpoints.
    // Plain HTTP must stay on the original loopback server.
    let url = reqwest::Url::parse(endpoint)?;
    thurn_base::origins::require_https(&url)?;
    anyhow::ensure!(url.scheme() == "https" || url.origin() == base.origin(), "Insecure JMAP endpoint");
    Ok(())
}

pub async fn session(acct: &Account, paths: &Paths) -> Result<Client> {
    acct.check_oauth_mail()?;
    server_url(acct.jmap_base().context("No JMAP server configured")?)?;
    let creds = match &acct.auth {
        Auth::Password { .. } => Credentials::basic(acct.user(), &crate::imap::password(acct).await?),
        Auth::Token { .. } => Credentials::bearer(crate::imap::password(acct).await?),
        Auth::Oauth2 { .. } => {
            let token = oauth::access_token(acct, paths).await?;
            match session_with_credentials(acct, Credentials::bearer(token.clone())).await {
                Err(e) if unauthorized(&e) => {
                    let fresh = oauth::access_token_except(acct, paths, Some(&token)).await?;
                    return session_with_credentials(acct, Credentials::bearer(fresh)).await.map_err(sign_in_error);
                }
                result => return result,
            }
        }
    };
    session_with_credentials(acct, creds).await
}

pub async fn session_with_credentials(acct: &Account, creds: Credentials) -> Result<Client> {
    crate::ensure_crypto();
    let base = server_url(acct.jmap_base().context("No JMAP server configured")?)?;
    Client::discover(base, creds, &acct.name).await
}

pub fn require_capability(client: &Client, capability: &str) -> Result<()> {
    let session = client.session();
    let supported = session.account(&client.account)
        .is_some_and(|account| account.capability(capability).is_some());
    anyhow::ensure!(supported, "JMAP account does not advertise {capability}");
    Ok(())
}

#[test]
fn jmap_session_may_use_regional_https_servers_but_cannot_downgrade() {
    let base = server_url("https://api.example.org").unwrap();
    check_endpoint(&base, "https://regional.example.org/d/{accountId}/{blobId}").unwrap();
    assert!(check_endpoint(&base, "http://api.example.org/api").is_err());
    assert!(check_endpoint(&base, "http://localhost/events").is_err());
    let local = server_url("http://[::1]:1234").unwrap();
    check_endpoint(&local, "http://[::1]:1234/u/{accountId}").unwrap();
    assert!(check_endpoint(&local, "http://[::1]:1235/u").is_err());
}
