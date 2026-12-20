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
    id: String,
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
    state: String,
    account: String,
    url: String,
    remote: String,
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
            result.insert(id, person.clone());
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
    let listed = data["shareWith"].is_object() || (may_share && data.get("shareWith") == Some(&Value::Null));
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
            shares.push(Share {
                name: person.and_then(|p| p["name"].as_str()).unwrap_or(id).into(),
                email: person
                    .and_then(|p| p["email"].as_str())
                    .unwrap_or_default()
                    .into(),
                access: Access::from_rights(rights),
                can_reshare: rights["mayShare"] == true,
                can_delete: rights["mayDelete"] == true,
                identified: person.is_some_and(|p| p["name"].as_str().is_some_and(|s| !s.is_empty()) || p["email"].as_str().is_some_and(|s| !s.is_empty())),
                id: id.clone(),
            });
        }
    }
    shares.sort_by_key(|p| p.name.to_lowercase());
    Ok(Sharing {
        people: shares, listed,
        rights: rights::effective(api.read_only(), &data, account.may_create),
        may_share,
        has_directory,
        owner,
        access: Access::from_rights(&data["myRights"]),
        state,
        account: acct.name.clone(),
        url: cal.url.clone(),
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

fn patch(id: &str, access: Option<Access>, existing: &Value) -> Result<Value> {
    let value = match access {
        Some(a) => a.rights()?,
        None => Value::Null,
    };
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
        original.may_share && original.listed && acct.name == original.account && acct.jmap_calendars(),
        "You cannot manage this calendar's sharing"
    );
    let client = crate::jmap::session(acct, paths).await?;
    let api = for_url(acct, &client, &original.url)?;
    ensure!(api.account == original.remote, "Calendar account changed");
    let (data, state) = get_calendar(&api, &original.url).await?;
    ensure!(
        state == original.state && data["myRights"]["mayShare"] == true,
        "Calendar permissions changed. Reopen Sharing."
    );
    let existing = &data["shareWith"];
    let id = if let Some(person) = person {
        ensure!(
            existing.get(&person.id).is_some() && original.people.iter().any(|p| p.id == person.id && p.identified),
            "This person no longer has access"
        );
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
    ensure!(account.principal.as_ref() != Some(&id) && account.owner.as_ref() != Some(&id), "Cannot change owner or your own access");
    if let Some(role) = access {
        for (key, value) in role.rights()?.as_object().unwrap() {
            ensure!(value != true || existing[&id][key] == true || data["myRights"][key] == true, "You cannot grant {key}");
        }
    }
    set(
        &api,
        "Calendar",
        "update",
        source(&original.url)?.1,
        patch(&id, access, existing)?,
        Some(&state),
    )
    .await?;
    Ok(())
}

pub async fn subscribe(
    acct: &Account,
    paths: &Paths,
    calendar: &crate::calendar::AvailableCalendar,
) -> Result<()> {
    ensure!(
        acct.jmap_calendars(),
        "This account syncs all available calendars automatically"
    );
    let client = crate::jmap::session(acct, paths).await?;
    let api = for_url(acct, &client, &calendar.url)?;
    let (data, state) = get_calendar(&api, &calendar.url).await?;
    ensure!(
        readable(&data)
            && data["name"] == calendar.name
            && client
                .session()
                .account(&api.account)
                .is_some_and(|a| a.name() == calendar.owner),
        "The calendar changed. Browse again."
    );
    if data["isSubscribed"] == false {
        set(
            &api,
            "Calendar",
            "update",
            source(&calendar.url)?.1,
            json!({"isSubscribed":true}),
            Some(&state),
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
