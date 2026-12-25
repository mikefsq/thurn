//! Sync mail with JMAP (RFC 8620 and RFC 8621). One connection covers all folders. State
//! tokens identify changes and EventSource delivers notifications. A message in multiple
//! mailboxes has one index row and one hard link per mailbox, with folder-local
//! numbering.

pub use thurn_net::jmap::{Client, connect};
pub use thurn_net::jmap::{collections, require_capability, server_url, session, session_with_credentials, sign_in_error};
use thurn_net::jmap::{bearer, transport::{self, PING}};
use crate::sync::retry::unauthorized;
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
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod submit_tests;
#[cfg(test)]
mod mail_sync_tests;
#[cfg(test)]
mod worker_tests;
#[cfg(test)]
mod remote_tests;

mod metadata;


use crate::config::{Account, Auth, Window};
use crate::store::{self, Header, Store};
use crate::sync::body_batch::{Body, BodyBatch};
use crate::store::{CapturedTarget, EditDelta, IdentityKind};
#[cfg(test)] use crate::sync::Cmd;
use crate::sync::{Ctx, Event, Kick, OfflineProgress, Remote, push, push_local};
use crate::{Paths, oauth};
use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
#[cfg(test)] use jmap_client::client::Credentials;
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
use tokio::time::{Instant, sleep_until};
#[cfg(test)] use tokio::time::sleep;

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
