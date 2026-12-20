//! Sync mail with JMAP (RFC 8620 and RFC 8621). One connection covers all folders. State
//! tokens identify changes and EventSource delivers notifications. A message in multiple
//! mailboxes has one index row and one hard link per mailbox, with folder-local
//! numbering.

pub(crate) mod collections;
mod mail_sync;
pub(crate) use mail_sync::*;
mod remote;
pub(crate) use remote::*;
mod bodies;
pub(crate) use bodies::*;
mod worker;
pub(crate) use worker::*;
mod submit;
pub use submit::*;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod calendar_tests;
#[cfg(test)]
mod submit_tests;
#[cfg(test)]
mod mail_sync_tests;
#[cfg(test)]
mod worker_tests;
#[cfg(test)]
mod remote_tests;

mod metadata;
mod transport;

pub use transport::Client;

use crate::config::{Account, Auth, Window};
use crate::store::{self, Header, Store};
use crate::sync::body_batch::{Body, BodyBatch};
use crate::store::{CapturedTarget, EditDelta, IdentityKind};
#[cfg(test)] use crate::sync::Cmd;
use crate::sync::{Ctx, Event, Kick, OfflineProgress, Remote, push, push_local};
use crate::{Paths, oauth};
use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use jmap_client::client::Credentials;
use jmap_client::core::{changes::ChangesRequest, get::GetRequest, query::QueryRequest, set::SetRequest};
use jmap_client::{email::import::EmailImportRequest, email_submission::EmailSubmission, identity::Identity, mailbox::Mailbox};
use jmap_client::core::query::{Filter, QueryResponse};
use jmap_client::core::response::{EmailGetResponse, EmailSetResponse, IdentityGetResponse, MailboxGetResponse, MailboxSetResponse};
use jmap_client::email::{Email, EmailAddress, Header as MailHeader, HeaderValue, Property};
use jmap_client::event_source::PushNotification;
use jmap_client::mailbox::Role;
use jmap_client::{Get, Method, Set};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::{Instant, sleep, sleep_until};

const GET_CHUNK: usize = 400;
const QUERY_PAGE: usize = 1000;
const BODY_BATCH: usize = 200;
/// Upper bound for concurrent blob downloads (JMAP has one request per
/// message); the server's advertised maxConcurrentRequests wins if lower.
const PARALLEL_DOWNLOADS: usize = 16;
const STATE_KEY: &str = "jmap.email";
const VERIFIED_KEY: &str = "jmap.membership_verified";

static PRIORITY_HEADERS: LazyLock<[MailHeader; 3]> = LazyLock::new(||
    ["X-Priority", "Importance", "Priority"].map(|name| MailHeader::as_text(name, false)));
static HEADER_PROPS: LazyLock<Vec<Property>> = LazyLock::new(|| [
    Property::Id,
    Property::MailboxIds,
    Property::Keywords,
    Property::ReceivedAt,
    Property::SentAt,
    Property::Size,
    Property::From,
    Property::To,
    Property::Cc,
    Property::Subject,
    Property::MessageId,
    Property::InReplyTo,
    Property::References,
    Property::Attachments,
].into_iter().chain(PRIORITY_HEADERS.iter().cloned().map(Property::Header)).collect());

pub async fn connect(acct: &Account, paths: &Paths) -> Result<Client> {
    acct.require_mail()?;
    let client = session(acct, paths).await?;
    anyhow::ensure!(!client.account.is_empty(), "JMAP session has no primary mail account");
    require_capability(&client, "urn:ietf:params:jmap:mail")?;
    Ok(client)
}

use crate::sync::retry::unauthorized;

fn bearer(client: &Client) -> Option<&str> {
    client.headers.get(reqwest::header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

pub(crate) fn sign_in_error(error: anyhow::Error) -> anyhow::Error {
    if unauthorized(&error) {
        error.context("JMAP rejected the credentials. Check the account sign-in in Settings.")
    } else { error }
}

pub(crate) fn server_url(base: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(base).context("Invalid JMAP server URL")?;
    thurn_dav::require_https(&url)?;
    anyhow::ensure!(url.path().trim_end_matches('/').is_empty() && url.query().is_none() && url.fragment().is_none(),
        "Enter the JMAP server base URL, e.g. https://api.fastmail.com");
    Ok(url)
}

fn check_endpoint(base: &reqwest::Url, endpoint: &str) -> Result<()> {
    // An authenticated session may advertise regional HTTPS endpoints.
    // Plain HTTP must stay on the original loopback server.
    let url = reqwest::Url::parse(endpoint)?;
    thurn_dav::require_https(&url)?;
    anyhow::ensure!(url.scheme() == "https" || url.origin() == base.origin(), "Insecure JMAP endpoint");
    Ok(())
}

pub(crate) async fn session(acct: &Account, paths: &Paths) -> Result<Client> {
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

pub(crate) async fn session_with_credentials(acct: &Account, creds: Credentials) -> Result<Client> {
    crate::ensure_crypto();
    let base = server_url(acct.jmap_base().context("No JMAP server configured")?)?;
    Client::discover(base, creds).await
}

pub(crate) fn require_capability(client: &Client, capability: &str) -> Result<()> {
    let session = client.session();
    let supported = session.account(&client.account)
        .is_some_and(|account| account.capability(capability).is_some());
    anyhow::ensure!(supported, "JMAP account does not advertise {capability}");
    Ok(())
}

async fn import(client: &Client, raw: Vec<u8>, mailbox: &str, keywords: &[&str], received_at: Option<i64>) -> Result<String> {
    let blob = client.upload(raw).await?.take_blob_id();
    let mut r = client.request(Method::ImportEmail, EmailImportRequest::new);
    let i = r.args.email(blob).mailbox_ids([mailbox]).keywords(keywords.iter().copied());
    if let Some(t) = received_at {
        i.received_at(t);
    }
    let id = i.create_id();
    let e = r.send_single::<jmap_client::email::import::EmailImportResponse>().await?.created(&id)?;
    Ok(e.id().context("server returned no email id")?.to_string())
}

async fn email_one(client: &Client, id: &str, props: &[Property]) -> Result<Option<Email<Get>>> {
    Ok(get_emails(client, &[id.to_string()], props).await?.pop())
}

async fn email_destroy(client: &Client, id: &str) -> Result<()> {
    let mut r = client.request(Method::SetEmail, SetRequest::<Email<Set>>::new);
    r.args.destroy([id]);
    Ok(r.send_single::<EmailSetResponse>().await?.destroyed(id)?)
}

/// Email ids whose text contains all the words (Email/query, server-side).
pub(crate) async fn search_text(acct: &Account, paths: &Paths, words: &[String]) -> Result<Vec<String>> {
    use jmap_client::email::query::Filter as F;
    let client = connect(acct, paths).await?;
    let mut ids = vec![];
    loop {
        let mut r = client.request(Method::QueryEmail, QueryRequest::<Email<Set>>::new);
        r.args
            .filter(Filter::and(words.iter().map(|w| F::text(w.clone()))))
            .position(ids.len() as i32)
            .limit(QUERY_PAGE);
        let resp = r.send_single::<QueryResponse>().await?;
        if resp.ids().is_empty() {
            break;
        }
        ids.extend(resp.ids().iter().cloned());
        if ids.len() >= 5000 {
            break;
        }
    }
    Ok(ids)
}
