use crate::{Paths, config::Account};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Debug)]
pub(crate) struct MethodError {
    method: String,
    pub(crate) kind: String,
}
impl std::fmt::Display for MethodError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.method, self.kind)
    }
}
impl std::error::Error for MethodError {}

pub(crate) struct CollectionApi {
    capability: &'static str,
    http: reqwest::Client,
    api: String,
    pub(crate) account: String,
    pub(crate) page: usize,
    pub(crate) read_only: bool,
}

impl CollectionApi {
    pub(crate) async fn connect(
        acct: &Account,
        paths: &Paths,
        capability: &'static str,
    ) -> Result<Self> {
        let client = crate::jmap::session(acct, paths).await?;
        Self::from_session(acct, &client, capability)
    }

    pub(crate) fn from_session(
        acct: &Account,
        client: &jmap_client::client::Client,
        capability: &'static str,
    ) -> Result<Self> {
        let session = client.session();
        let account = session.primary_accounts().find(|(cap, _)| cap.as_str() == capability)
            .map(|(_, id)| id.clone()).with_context(|| format!("No primary account advertises {capability}. Check the account permissions or choose a DAV service."))?;
        Self::for_account(acct, client, capability, account)
    }

    pub(crate) fn for_account(
        acct: &Account,
        client: &jmap_client::client::Client,
        capability: &'static str,
        account: String,
    ) -> Result<Self> {
        let session = client.session();
        ensure!(
            session.capability(capability).is_some()
                && session
                    .account(&account)
                    .is_some_and(|a| a.capability(capability).is_some()),
            "JMAP account does not advertise {capability}"
        );
        let api = reqwest::Url::parse(session.api_url())?;
        let base = reqwest::Url::parse(acct.jmap_base().context("No JMAP server")?)?;
        // The authenticated session can advertise a regional HTTPS API host.
        ensure!(
            api.origin() == base.origin()
                || (base.scheme() == "https"
                    && api.scheme() == "https"
                    && api.username().is_empty()
                    && api.password().is_none()),
            "Unexpected origin for JMAP API"
        );
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(client.timeout())
            .default_headers(client.headers().clone())
            .build()?;
        let page = session
            .core_capabilities()
            .context("Missing JMAP core capabilities")?
            .max_objects_in_get()
            .clamp(1, 256);
        Ok(Self {
            capability,
            http,
            api: api.into(),
            read_only: session.account(&account).unwrap().is_read_only(),
            account,
            page,
        })
    }

    pub(crate) async fn call(&self, method: &str, mut args: Value) -> Result<Value> {
        args["accountId"] = json!(self.account);
        let body = json!({"using":["urn:ietf:params:jmap:core", self.capability], "methodCalls":[[method,args,"c"]]});
        let res: Value = self
            .http
            .post(&self.api)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let response = &res["methodResponses"][0];
        ensure!(response[2] == "c", "Missing {method} response");
        if response[0] == "error" {
            return Err(MethodError {
                method: method.into(),
                kind: response[1]["type"].as_str().unwrap_or("unknown").into(),
            }
            .into());
        }
        ensure!(
            response[0] == method && response[1]["accountId"] == self.account.as_str(),
            "Unexpected {method} response"
        );
        Ok(response[1].clone())
    }

    pub(crate) async fn snapshot(&self, kind: &str, state: &str) -> Result<Vec<Value>> {
        let mut objects = vec![];
        let mut seen = HashSet::new();
        let mut query_state = None;
        let mut last_id = None;
        let mut use_anchor = false;
        loop {
            let args = if use_anchor {
                json!({"anchor":last_id, "anchorOffset":1, "limit":self.page})
            } else {
                json!({"position":objects.len(), "limit":self.page})
            };
            let query = self.call(&format!("{kind}/query"), args).await?;
            let now = field(&query, "queryState")?;
            ensure!(
                query_state.get_or_insert_with(|| now.to_owned()) == now,
                "Collection changed during listing; retry sync"
            );
            let ids = array(&query, "ids")?;
            if ids.is_empty() {
                break;
            }
            // Fastmail can return the requested slice with position zero. An
            // anchored query reports its absolute position; verify it before use.
            if query["position"].as_u64() == Some(0) && last_id.is_some() && !use_anchor {
                use_anchor = true;
                continue;
            }
            ensure!(
                query["position"].as_u64() == Some(objects.len() as u64),
                "Unexpected query position"
            );
            let mut pending = HashSet::new();
            for id in ids {
                let id = id.as_str().context("Invalid object ID")?;
                ensure!(seen.insert(id.to_owned()), "Repeated object ID in query");
                pending.insert(id);
            }
            last_id = ids.last().and_then(Value::as_str).map(str::to_owned);
            let page = self
                .call(&format!("{kind}/get"), json!({"ids":ids}))
                .await?;
            ensure!(
                field(&page, "state")? == state,
                "Collection changed during sync; retry sync"
            );
            for item in array(&page, "list")? {
                ensure!(
                    pending.remove(field(item, "id")?),
                    "Unexpected object in JMAP response"
                );
                objects.push(item.clone());
            }
            ensure!(
                pending.is_empty(),
                "Object disappeared during sync; retry sync"
            );
        }
        Ok(objects)
    }
}

pub(crate) fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().with_context(|| format!("Missing JMAP {k}"))
}

pub(crate) fn array<'a>(v: &'a Value, k: &str) -> Result<&'a Vec<Value>> {
    v[k].as_array()
        .with_context(|| format!("Missing JMAP {k} list"))
}

pub(crate) fn revision(item: &Value) -> String {
    let mut canonical = item.clone();
    canonical.sort_all_objects();
    URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.to_string().as_bytes()))
}
