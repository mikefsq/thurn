use crate::{Paths, config::Account};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// Largest listing of contacts or calendar events kept in memory.
const MAX_OBJECTS: usize = 500_000;

pub(crate) struct CollectionApi {
    capability: &'static str,
    pub(crate) client: super::Client,
    pub(crate) account: String,
}

pub(crate) fn pointer_escape(key: &str) -> String { key.replace('~', "~0").replace('/', "~1") }
pub(crate) fn pointer_unescape(key: &str) -> String { key.replace("~1", "/").replace("~0", "~") }

pub(crate) fn set_result(result: &Value, kind: &str, op: &str, key: &str) -> Result<String> {
    let (ok, failed) = match op {
        "create" => ("created", "notCreated"),
        "update" => ("updated", "notUpdated"),
        "destroy" => ("destroyed", "notDestroyed"),
        _ => unreachable!(),
    };
    if let Some(error) = result[failed].get(key) {
        let reason = error["type"].as_str().unwrap_or("unknown");
        let detail = error["description"].as_str().map(str::to_owned)
            .or_else(|| error["properties"].as_array().map(|v| v.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")))
            .filter(|s| !s.is_empty()).map(|s| format!(" {s}")).unwrap_or_default();
        anyhow::bail!("{kind} {op} failed: {reason}{detail}");
    }
    if op == "create" {
        return Ok(field(&result[ok][key], "id")?.into());
    }
    ensure!(
        if op == "update" {
            result[ok].get(key).is_some()
        } else {
            array(result, ok)?.iter().any(|v| v == key)
        },
        "Missing {kind} {op} result"
    );
    Ok(key.into())
}

impl CollectionApi {
    pub(crate) async fn current(&self, kind: &str, id: &str, etag: &str, label: &str) -> Result<(Value, String)> {
        let page = self.call(&format!("{kind}/get"), json!({"ids":[id]})).await?;
        let item = array(&page, "list")?.first().with_context(|| format!("{label} no longer exists"))?;
        ensure!(field(item, "id")? == id && revision(item) == etag, "{label} changed on the server. Sync and reopen it before editing.");
        Ok((item.clone(), field(&page, "state")?.into()))
    }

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
        client: &crate::jmap::Client,
        capability: &'static str,
    ) -> Result<Self> {
        let session = client.session();
        let account = session.primary_accounts().find(|(cap, _)| cap.as_str() == capability)
            .map(|(_, id)| id.clone()).with_context(|| format!("No primary account advertises {capability}. Check the account permissions or choose a DAV service."))?;
        Self::for_account(acct, client, capability, account)
    }

    pub(crate) fn for_account(
        acct: &Account,
        client: &crate::jmap::Client,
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
        Ok(Self { capability, client: client.clone(), account })
    }

    pub(crate) async fn page(&self) -> Result<usize> {
        Ok(self.client.current().await?.core_capabilities().unwrap().max_objects_in_get().clamp(1, 256))
    }

    pub(crate) fn read_only(&self) -> bool {
        self.client.session().account(&self.account).is_none_or(|a| a.is_read_only())
    }

    fn checked(&self, method: &str, result: Value) -> Result<Value> {
        ensure!(result["accountId"] == self.account.as_str(), "Unexpected account in {method} response");
        Ok(result)
    }

    pub(crate) async fn call(&self, method: &str, mut args: Value) -> Result<Value> {
        args["accountId"] = json!(self.account);
        let result = self.client.single(self.capability, &self.account, method, args, super::transport::TIMEOUT).await?;
        self.checked(method, result)
    }

    // The collection list and the current object state are independent.
    pub(crate) async fn list_and_state(&self, list: &str, objects: &str) -> Result<(Value, Value)> {
        let (books, state) = self.client.get_pair(self.capability, &self.account,
            (list, json!({"accountId":self.account})),
            (objects, json!({"accountId":self.account, "ids":[]}))).await?;
        Ok((self.checked(list, books)?, self.checked(objects, state)?))
    }

    pub(crate) async fn snapshot(&self, kind: &str, state: &str) -> Result<Vec<Value>> {
        let mut objects = vec![];
        let mut seen = HashSet::new();
        let mut query_state = None;
        let mut last_id = None;
        let mut use_anchor = false;
        loop {
            let limit = self.page().await?;
            let args = if use_anchor {
                json!({"anchor":last_id, "anchorOffset":1, "limit":limit})
            } else {
                json!({"position":objects.len(), "limit":limit})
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
            ensure!(seen.len() + ids.len() <= MAX_OBJECTS,
                "The server lists more than {MAX_OBJECTS} {kind} objects; stopped listing them");
            let mut pending = HashSet::new();
            for id in ids {
                let id = id.as_str().context("Invalid object ID")?;
                ensure!(seen.insert(id.to_owned()), "Repeated object ID in query");
                pending.insert(id);
            }
            last_id = ids.last().and_then(Value::as_str).map(str::to_owned);
            ensure!(ids.len() <= self.page().await?, "JMAP page limit changed during query; retry sync");
            let mut page = self
                .call(&format!("{kind}/get"), json!({"ids":ids}))
                .await?;
            ensure!(
                field(&page, "state")? == state,
                "Collection changed during sync; retry sync"
            );
            for item in take_array(&mut page, "list")? {
                ensure!(
                    pending.remove(field(&item, "id")?),
                    "Unexpected object in JMAP response"
                );
                objects.push(item);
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

/// Transfer a validated response array without cloning its object bodies.
pub(crate) fn take_array(v: &mut Value, k: &str) -> Result<Vec<Value>> {
    let items = v.get_mut(k).and_then(Value::as_array_mut)
        .with_context(|| format!("Missing {k} array"))?;
    Ok(std::mem::take(items))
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

#[test]
fn pointer_escape_round_trips() {
    assert_eq!(pointer_escape("a/b~c"), "a~1b~0c");
    assert_eq!(pointer_unescape(&pointer_escape("a/b~c~1")), "a/b~c~1");
}

#[test]
fn set_result_reports_not_updated_type() {
    let mut result = serde_json::json!({"notUpdated":{"x":{"type":"stateMismatch"}}});
    let message = |v: &Value| set_result(v,"Contact","update","x").unwrap_err().to_string();
    assert_eq!(message(&result), "Contact update failed: stateMismatch");
    result["notUpdated"]["x"]["description"] = "Try again".into();
    assert_eq!(message(&result), "Contact update failed: stateMismatch Try again");
}

#[cfg(test)]
#[tokio::test]
async fn calendar_share_rechecks_directory_state_and_server_result() -> Result<()> {
    use super::test_support::{account, mock_server};
    use crate::calendar::{self, Access};
    const CAL: &str = "urn:ietf:params:jmap:calendars";
    const DIR: &str = "urn:ietf:params:jmap:principals";
    let mut version = 1;
    let mut grant = json!({"mayReadItems":true,"mayUpdatePrivate":false});
    let (tx, mut writes) = tokio::sync::mpsc::unbounded_channel();
    let port = mock_server(move |method, args| {
        assert_eq!(args["accountId"], "a");
        match method {
            "Calendar/get" => Ok(json!({"accountId":"a", "state":version.to_string(), "list":[{
                "id":"work", "name":"Work", "myRights":{"mayReadItems":true,"mayShare":true,"mayWriteAll":true,
                    "mayWriteOwn":true,"mayRSVP":true}, "shareWith":{"alex":grant,"admin":{"mayShare":true}}
            }]})),
            "Principal/get" => Ok(json!({"accountId":"a","list":args["ids"].as_array().unwrap().iter()
                .map(|id| json!({"id":id,"type":"individual","name":id,"email":format!("{}@example.org",id.as_str().unwrap())}))
                .collect::<Vec<_>>()})),
            "Calendar/set" => {
                assert_eq!(args["ifInState"],version.to_string());
                let patch = &args["update"]["work"];
                assert_eq!(patch.as_object().unwrap().len(),1);
                tx.send(patch.clone()).unwrap();
                // A second request is acknowledged but deliberately ignored.
                if version == 1 { grant = patch["shareWith/alex"].clone(); }
                version += 1;
                Ok(json!({"accountId":"a","updated":{"work":null}}))
            }
            _ => panic!("unexpected {method}"),
        }
    }, |path, reply| {
        if path != "/jmap/session" { return; }
        for cap in [CAL,DIR] {
            reply["capabilities"][cap] = json!({});
            reply["primaryAccounts"][cap] = json!("a");
        }
        let caps = &mut reply["accounts"]["a"]["accountCapabilities"];
        caps[CAL] = json!({});
        caps[DIR] = json!({"currentUserPrincipalId":"me"});
        caps["urn:ietf:params:jmap:principals:owner"] = json!({"principalId":"me","accountIdForPrincipal":"a"});
    }).await;
    let mut a = account(port);
    a.cal = Some(crate::config::Dav { jmap:true, ..Default::default() });
    let (_dir, ctx, db, ..) = crate::sync::maildir_tests::fixture();
    let paths = &ctx.paths;
    let row = calendar::browse(&a, paths).await?.pop().unwrap();
    db.discover_calendar("a", &row, "")?;
    let c = calendar::calendars(&db)?.pop().unwrap();
    let list = calendar::sharing(&a, paths, &c).await?;
    let admin = list.people.iter().find(|p| p.name == "admin").unwrap();
    assert!(calendar::change_share(&a, paths, &list, Some(admin), "", None).await.is_err());
    let alex = list.people.iter().find(|p| p.name == "alex").unwrap();
    calendar::change_share(&a, paths, &list, Some(alex), "", Some(Access::Edit)).await?;
    let patch = writes.try_recv()?["shareWith/alex"].clone();
    assert_eq!(patch["mayWriteAll"], true);
    assert_eq!(patch["mayUpdatePrivate"], false);
    assert!(calendar::change_share(&a, paths, &list, Some(alex), "", None).await.is_err());
    assert!(writes.try_recv().is_err());
    let fresh = calendar::sharing(&a, paths, &c).await?;
    let err = calendar::change_share(&a, paths, &fresh, Some(alex), "", None).await.unwrap_err();
    assert!(err.to_string().contains("did not confirm"), "{err:#}");
    assert_eq!(writes.try_recv()?,json!({"shareWith/alex":null}));
    Ok(())
}
