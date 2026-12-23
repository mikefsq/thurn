//! Server-side JMAP calendar subscriptions and per-principal sharing.
use super::*;

const PRINCIPALS: &str = "urn:ietf:params:jmap:principals";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    View,
    Edit,
    Own,
    Custom,
}

impl Access {
    pub fn label(self) -> &'static str {
        match self {
            Self::View => "View Only",
            Self::Edit => "View & Edit",
            Self::Own => "Edit Own Events",
            Self::Custom => "Custom Access",
        }
    }

    fn from_rights(rights: &Value) -> Self {
        if rights["mayReadItems"] != true {
            Self::Custom
        } else if rights["mayWriteAll"] == true {
            Self::Edit
        } else if rights["mayWriteOwn"] == true {
            Self::Own
        } else if rights["mayRSVP"] == true {
            Self::Custom
        } else {
            Self::View
        }
    }

    fn rights(self) -> Result<Value> {
        ensure!(
            matches!(self, Self::View | Self::Edit),
            "Choose View Only or View & Edit"
        );
        let write = self == Self::Edit;
        Ok(json!({
            "mayReadFreeBusy":true, "mayReadItems":true,
            "mayWriteAll":write, "mayWriteOwn":write, "mayRSVP":write,
            "mayUpdatePrivate":true, "mayShare":false, "mayDelete":false
        }))
    }
}

#[derive(Debug, Clone)]
pub struct Share {
    pub name: String,
    pub email: String,
    pub access: Access,
    pub can_reshare: bool,
    pub can_delete: bool,
    pub identified: bool,
    pub editable: bool,
    pub removable: bool,
    pub(crate) id: String,
}

#[derive(Debug, Clone)]
pub struct Sharing {
    pub people: Vec<Share>,
    pub may_share: bool,
    pub has_directory: bool,
    pub listed: bool,
    pub rights: Rights,
    pub owner: String,
    pub access: Access,
    pub(crate) state: String,
    pub(crate) source: Calendar,
    pub(crate) remote: String,
}

pub(super) async fn get_calendar(api: &CollectionApi, url: &str) -> Result<(Value, String)> {
    let id = source(url)?.1;
    let page = api.call("Calendar/get", json!({"ids":[id]})).await?;
    let calendar = array(&page, "list")?
        .first()
        .context("This calendar is no longer available")?;
    ensure!(field(calendar, "id")? == id, "Unexpected calendar returned");
    Ok((calendar.clone(), field(&page, "state")?.into()))
}

fn directory(acct: &Account, api: &CollectionApi) -> Result<CollectionApi> {
    let dir = api.client.calendar_account(&api.account).directory.context("No sharing directory")?;
    CollectionApi::for_account(acct, &api.client, PRINCIPALS, dir)
        .context("Your sign-in does not provide access to the sharing directory")
}

async fn people(api: &CollectionApi, ids: &[String]) -> Result<HashMap<String, Value>> {
    let mut result = HashMap::new();
    // Some sessions advertise principals but reject Principal/get. Check
    // support even before the first share, without listing the directory.
    if ids.is_empty() {
        api.call("Principal/get", json!({"ids":[]})).await?;
    }
    let mut pending = ids;
    while !pending.is_empty() {
        let chunk = &pending[..pending.len().min(api.page().await?)];
        pending = &pending[chunk.len()..];
        let page = api
            .call(
                "Principal/get",
                json!({"ids":chunk,"properties":["id","name","email","type"]}),
            )
            .await?;
        for person in array(&page, "list")? {
            let id = field(person, "id")?.to_owned();
            ensure!(chunk.contains(&id), "Unexpected sharing directory response");
            ensure!(result.insert(id, person.clone()).is_none(), "Duplicate sharing principal");
        }
    }
    Ok(result)
}

pub async fn sharing(acct: &Account, paths: &Paths, cal: &Calendar) -> Result<Sharing> {
    ensure!(
        acct.jmap_calendars() && acct.name == cal.account,
        "This calendar does not use JMAP sharing"
    );
    let client = crate::jmap::session(acct, paths).await?;
    let api = for_url(acct, &client, &cal.url)?;
    let (data, state) = get_calendar(&api, &cal.url).await?;
    let owner = client
        .session()
        .account(&api.account)
        .context("Missing calendar owner")?
        .name()
        .to_owned();
    let may_share = !api.read_only() && data["myRights"]["mayShare"] == true;
    let mut shares = vec![];
    let mut has_directory = false;
    let account = client.calendar_account(&api.account);
    let listed = may_share && (data["shareWith"].is_object() || data.get("shareWith") == Some(&Value::Null));
    let may_share = listed && account.principal.is_some() && account.owner.is_some();
    if listed {
        let empty = serde_json::Map::new();
        let entries = match &data["shareWith"] {
            Value::Null => &empty,
            Value::Object(map) => map,
            _ => anyhow::bail!("Invalid calendar sharing list"),
        };
        let others = |id: &str| account.principal.as_deref() != Some(id) && account.owner.as_deref() != Some(id);
        let ids = entries.keys().filter(|id| others(id)).cloned().collect::<Vec<_>>();
        let names = match directory(acct, &api) {
            Ok(api) => people(&api, &ids).await.ok(),
            Err(_) => None,
        };
        has_directory = names.is_some();
        let names = names.unwrap_or_default();
        for (id, rights) in entries {
            if !others(id) { continue; }
            let person = names.get(id);
            let simple = simple_grant(rights);
            shares.push(Share {
                editable: simple && person.is_some_and(|p| p["type"] == "individual"),
                removable: simple && person.is_some_and(|p| p["type"] == "individual"),
                name: person.and_then(|p| p["name"].as_str()).unwrap_or(id).into(),
                email: person
                    .and_then(|p| p["email"].as_str())
                    .unwrap_or_default()
                    .into(),
                access: if simple { Access::from_rights(rights) } else { Access::Custom },
                can_reshare: rights["mayShare"] == true,
                can_delete: rights["mayDelete"] == true,
                identified: person.is_some_and(|p| p["name"].as_str().is_some_and(|s| !s.is_empty()) || p["email"].as_str().is_some_and(|s| !s.is_empty())),
                id: id.clone(),
            });
        }
    }
    shares.sort_by_key(|p| p.name.to_lowercase());
    let mut source = cal.clone();
    source.details = details(&api, &data);
    Ok(Sharing {
        people: shares, listed,
        rights: rights::effective(api.read_only(), &data, account.may_create),
        may_share,
        has_directory,
        owner,
        access: Access::from_rights(&data["myRights"]),
        state,
        source,
        remote: api.account,
    })
}

async fn resolve(api: &CollectionApi, email: &str) -> Result<String> {
    let result = api
        .call(
            "Principal/query",
            json!({"filter":{"email":email},"limit":50}),
        )
        .await?;
    let ids = array(&result, "ids")?
        .iter()
        .map(|v| v.as_str().map(str::to_owned).context("Invalid person"))
        .collect::<Result<Vec<_>>>()?;
    ensure!(ids.len() < 50 && result["total"].as_u64().is_none_or(|n| n == ids.len() as u64), "Narrow the directory search");
    let matches: Vec<_> = people(api, &ids)
        .await?
        .into_iter()
        .filter(|(_, person)| {
            person["type"] == "individual"
                && person["email"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(email))
        })
        .collect();
    ensure!(
        matches.len() == 1,
        "No unique person with that address was found in the server's sharing directory."
    );
    Ok(matches.into_iter().next().unwrap().0)
}

fn simple_grant(rights: &Value) -> bool {
    let access = Access::from_rights(rights);
    let Ok(standard) = access.rights() else { return false };
    rights.as_object().is_some_and(|map| map.iter().all(|(key, v)| match key.as_str() {
        "mayUpdatePrivate" | "mayReadFreeBusy" => v.is_boolean(),
        _ => standard.get(key) == Some(v),
    })
        && (access != Access::Edit || (rights["mayWriteOwn"] == true && rights["mayRSVP"] == true)))
}

fn grant_value(access: Option<Access>, current: &Value) -> Result<Value> {
    let Some(access) = access else { return Ok(Value::Null) };
    let mut rights = access.rights()?;
    if current.is_object() {
        for key in ["mayReadFreeBusy", "mayUpdatePrivate"] {
            if let Some(value) = current.get(key) {
                rights[key] = value.clone();
            } else {
                rights.as_object_mut().unwrap().remove(key);
            }
        }
    }
    Ok(rights)
}

fn patch(id: &str, access: Option<Access>, existing: &Value) -> Result<Value> {
    let value = grant_value(access, &existing[id])?;
    let key = id.replace('~', "~0").replace('/', "~1");
    Ok(if existing.is_null() {
        ensure!(
            access.is_some(),
            "The sharing list changed. Reopen Sharing."
        );
        json!({"shareWith":{(id):value}})
    } else {
        ensure!(existing.is_object(), "Invalid sharing list");
        json!({(format!("shareWith/{key}")):value})
    })
}

/// Change only the selected person and reject changes against a stale dialog.
pub async fn change_share(
    acct: &Account,
    paths: &Paths,
    original: &Sharing,
    person: Option<&Share>,
    email: &str,
    access: Option<Access>,
) -> Result<()> {
    ensure!(
        original.may_share && original.listed && acct.name == original.source.account && acct.jmap_calendars(),
        "You cannot manage this calendar's sharing"
    );
    let client = crate::jmap::session(acct, paths).await?;
    let api = for_url(acct, &client, &original.source.url)?;
    ensure!(api.account == original.remote, "Calendar account changed");
    let (data, state) = get_calendar(&api, &original.source.url).await?;
    ensure!(
        !api.read_only() && state == original.state && data["myRights"]["mayShare"] == true,
        "Calendar permissions changed. Reopen Sharing."
    );
    let existing = data.get("shareWith").filter(|v| v.is_null() || v.is_object())
        .context("Sharing list unavailable. Reopen Sharing.")?;
    let id = if let Some(person) = person {
        ensure!(
            simple_grant(&existing[&person.id]) && original.people.iter().any(|p| p.id == person.id && p.identified && p.editable),
            "This person no longer has access"
        );
        let dir = directory(acct, &api)?;
        let people = people(&dir, std::slice::from_ref(&person.id)).await?;
        let current = people.get(&person.id).context("Recipient unavailable. Reopen Sharing.")?;
        ensure!(current["type"] == "individual" && current["email"].as_str().unwrap_or_default() == person.email
            && current["name"].as_str().unwrap_or(&person.id) == person.name, "Recipient changed. Reopen Sharing.");
        person.id.clone()
    } else {
        let email = email.trim();
        ensure!(
            access.is_some()
                && email.contains('@')
                && !email.contains(char::is_whitespace)
                && !email.eq_ignore_ascii_case(&original.owner),
            "Enter another person's email address."
        );
        ensure!(
            original.has_directory,
            "This server cannot look up people by email."
        );
        let id = resolve(&directory(acct, &api)?, email).await?;
        ensure!(
            existing.get(&id).is_none(),
            "This person already has access. Edit their permission instead."
        );
        id
    };
    let account = client.calendar_account(&api.account);
    ensure!(account.owner == original.source.details.owner && account.principal == original.source.details.principal,
        "Calendar account changed. Reopen Sharing.");
    ensure!(account.principal.as_ref().is_some_and(|p| *p != id) && account.owner.as_ref().is_some_and(|o| *o != id), "Cannot change owner or your own access");
    let requested = grant_value(access, &existing[&id])?;
    if let Some(rights) = requested.as_object() {
        for (key, value) in rights {
            ensure!(value != true || existing[&id][key] == true || data["myRights"][key] == true, "You cannot grant {key}");
        }
    }
    set(
        &api,
        "Calendar",
        "update",
        source(&original.source.url)?.1,
        patch(&id, access, existing)?,
        Some(&state),
    )
    .await?;
    let (updated, _) = get_calendar(&api, &original.source.url).await.context("Refresh to verify this permission change")?;
    let acl = updated.get("shareWith").context("Sharing list unavailable after update")?;
    let confirmed = if access.is_some() {
        requested.as_object().unwrap().iter().all(|(key, v)| acl[&id][key] == *v || (v == false && acl[&id].get(key).is_none()))
            && simple_grant(&acl[&id])
    } else {
        (acl.is_null() || acl.is_object()) && acl.get(&id).is_none()
    };
    ensure!(confirmed, "Server did not confirm this permission change. Reopen Sharing.");
    Ok(())
}

// Resolve a share by exact email, or revalidate a selected account by ID.
// No principal IDs or addresses are guessed from the account label.
async fn outside(acct: &Account, client: &crate::jmap::Client, email: Option<&str>, target: Option<&str>) -> Result<Vec<Scope>> {
    let primary = CollectionApi::from_session(acct, client, CALENDARS)?;
    let dir = directory(acct, &primary)?;
    let filter = match email {
        Some(email) => json!({"email":email}),
        None => json!({"accountIds":[target.context("Missing account")?]}),
    };
    let result = dir.call("Principal/query", json!({"filter":filter, "limit":50})).await?;
    let ids = array(&result, "ids")?;
    ensure!(ids.len() < 50, "Narrow the search");
    let mut found = vec![];
    let mut seen = HashSet::new();
    for batch in ids.chunks(dir.page().await?) {
        let result = dir.call("Principal/get", json!({"ids":batch, "properties":["id","email","accounts"]})).await?;
        for person in array(&result, "list")? {
            let principal = field(person, "id")?;
            ensure!(batch.iter().any(|id| id == principal), "Unexpected directory response");
            if email.is_some_and(|addr| !person["email"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(addr))) { continue; }
            for (id, account) in person["accounts"].as_object().into_iter().flatten() {
                if target.is_some_and(|t| id != t) || client.session().account(id).is_some()
                    || !account["accountCapabilities"][CALENDARS].is_object() { continue; }
                ensure!(seen.insert(id.clone()) && found.len() < 50, "Ambiguous calendar directory");
                let scoped = client.directory_calendar(&dir.account, principal, id, account)?;
                let api = CollectionApi::for_account(acct, &scoped, CALENDARS, id.clone())?;
                found.push(Scope { api, owner:field(account, "name")?.into(), shared:true });
            }
        }
    }
    Ok(found)
}

pub async fn find_shared(acct: &Account, paths: &Paths, email: &str) -> Result<Vec<AvailableCalendar>> {
    ensure!(acct.jmap_calendars() && email.contains('@') && !email.contains(char::is_whitespace), "Enter an email address");
    let client = crate::jmap::session(acct, paths).await?;
    let scopes = outside(acct, &client, Some(email), None).await
        .context("Directory unavailable. Use your provider’s calendar settings to add shared calendars.")?;
    let mut result = vec![];
    for scope in scopes {
        let page = scope.api.call("Calendar/get", json!({})).await?;
        for c in array(&page, "list")?.iter().filter(|c| readable(c)) {
            result.push(available(&scope, c)?);
        }
    }
    Ok(result)
}

pub async fn membership(acct: &Account, paths: &Paths, calendar: &AvailableCalendar, join: bool) -> Result<()> {
    ensure!(acct.jmap_calendars() && calendar.details.service == Service::Jmap, "Choose a JMAP calendar");
    let client = crate::jmap::session(acct, paths).await?;
    let (target, id) = source(&calendar.url)?;
    let mut accounts = scopes(acct, &client)?;
    if join && client.session().account(target).is_none() {
        accounts.extend(outside(acct, &client, None, Some(target)).await?);
    }
    let scope = accounts.into_iter().find(|s| s.api.account == target).context("Account unavailable. Browse again.")?;
    let api = &scope.api;
    let (data, state) = get_calendar(api, &calendar.url).await?;
    ensure!(!api.read_only() && readable(&data) && data["name"] == calendar.name && scope.owner == calendar.owner
        && calendar.details.remote_account.as_deref() == Some(target) && calendar.details.owner == details(api, &data).owner,
        "Calendar or permissions changed. Browse again.");
    if data["isSubscribed"] != join {
        ensure!(data["isSubscribed"] == !join, "Subscription state unavailable");
        set(api, "Calendar", "update", id, json!({"isSubscribed":join}), Some(&state)).await?;
    }
    // The last unsubscribe may remove a secondary account from the session.
    let refreshed = crate::jmap::session(acct, paths).await.context("Refresh your account to verify subscription")?;
    ensure!(client.session().username() == refreshed.session().username()
        && CollectionApi::from_session(acct, &client, CALENDARS)?.account == CollectionApi::from_session(acct, &refreshed, CALENDARS)?.account,
        "JMAP account changed");
    if refreshed.session().account(target).is_some() {
        let api = for_url(acct, &refreshed, &calendar.url)?;
        let (current, _) = get_calendar(&api, &calendar.url).await?;
        ensure!(current["isSubscribed"] == join, "Server did not confirm subscription change");
    } else {
        ensure!(scope.shared && !join, "Shared account is missing. Check your provider’s calendar settings.");
    }
    sync_with(acct, paths, &refreshed).await.context("Subscription changed. Refresh the calendar list.")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_grants_are_protected_and_private_settings_survive() -> Result<()> {
        for extra in ["mayDelete", "mayShare", "mayWriteOwn", "mayRSVP", "unknown"] {
            assert!(!simple_grant(&json!({"mayReadItems":true, (extra):true})));
        }
        let r = json!({"mayReadItems":true, "mayUpdatePrivate":false});
        assert!(simple_grant(&r));
        let next = grant_value(Some(Access::Edit), &r)?;
        assert_eq!(next["mayUpdatePrivate"], false);
        assert!(next.get("mayReadFreeBusy").is_none() && simple_grant(&next));
        Ok(())
    }

    #[test]
    fn permissions_target_one_principal_and_never_grant_administration() -> Result<()> {
        let acl = json!({"other":{"mayShare":true}});
        for role in [Access::View, Access::Edit] {
            let update = patch("joe~/work", Some(role), &acl)?;
            let rights = &update["shareWith/joe~0~1work"];
            assert_eq!(update.as_object().unwrap().len(), 1);
            assert_eq!(Access::from_rights(rights), role);
            assert_eq!(rights["mayDelete"], false);
            assert_eq!(rights["mayShare"], false);
            assert_eq!(rights["mayWriteAll"], role == Access::Edit);
            assert_eq!(rights["mayRSVP"], role == Access::Edit);
        }
        assert_eq!(patch("other", None, &acl)?, json!({"shareWith/other":null}));
        assert!(patch("other", None, &Value::Null).is_err());
        let first = patch("first", Some(Access::View), &Value::Null)?;
        assert_eq!(first["shareWith"]["first"]["mayReadItems"], true);
        Ok(())
    }
}
