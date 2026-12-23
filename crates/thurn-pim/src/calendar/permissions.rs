//! Sharing is a provider operation. A share snapshot is bound to its account
//! and collection. Refresh it before changing a single identified recipient.
use super::*;
use crate::graph::client::Operation;
use crate::graph_calendar as graph;
use anyhow::ensure;
use serde_json::{Value, json};

impl Sharing {
    fn unlisted(c: &Calendar, d: Details) -> Self {
        let access = if d.rights.edit == Some(true) {
            Access::Edit
        } else if d.rights.write_own == Some(true) {
            Access::Own
        } else if d.rights.read == Some(true) {
            Access::View
        } else {
            Access::Custom
        };
        Self {
            people: vec![],
            may_share: false,
            has_directory: false,
            listed: false,
            rights: d.rights,
            owner: d.owner.unwrap_or_else(|| "Unknown".into()),
            access,
            state: String::new(),
            source: c.clone(),
            remote: String::new(),
        }
    }
}

// Encode a single path segment. Never accept a URL or path from a permission.
pub(super) fn segment(id: &str) -> Result<String> {
    ensure!(!matches!(id, "" | "." | "..") && !id.chars().any(char::is_control), "Invalid provider identifier");
    let mut url = reqwest::Url::parse("https://example.invalid/")?;
    url.path_segments_mut().unwrap().push(id);
    Ok(url.path()[1..].into())
}

fn grant(id: &str, name: &str, email: &str, access: Access, edit: bool, remove: bool) -> Share {
    Share {
        id: id.into(),
        name: if name.is_empty() { id.into() } else { name.into() },
        email: email.into(),
        access,
        can_reshare: false,
        can_delete: false,
        identified: !id.is_empty() && (!name.is_empty() || !email.is_empty()),
        editable: edit,
        removable: remove,
    }
}

fn graph_grant(row: &Value) -> Share {
    let address = &row["emailAddress"];
    let email = address["address"].as_str().unwrap_or_default();
    let access = match row["role"].as_str() {
        Some("read") => Access::View,
        Some("write") => Access::Edit,
        _ => Access::Custom,
    };
    let direct = email.contains('@') && access != Access::Custom && row["isRemovable"] == true;
    let role = if access == Access::View { "write" } else { "read" };
    let edit = direct && row["allowedRoles"].as_array().is_some_and(|roles| roles.iter().any(|r| r == role));
    grant(row["id"].as_str().unwrap_or_default(), address["name"].as_str().unwrap_or(email), email, access, edit, direct)
}

fn google_grant(row: &Value) -> Share {
    let scope = &row["scope"];
    let email = scope["value"].as_str().unwrap_or_default();
    let access = match row["role"].as_str() {
        Some("reader") => Access::View,
        Some("writer") => Access::Edit,
        _ => Access::Custom,
    };
    let direct = scope["type"] == "user" && email.contains('@') && access != Access::Custom && row["etag"].is_string();
    grant(row["id"].as_str().unwrap_or_default(), scope["type"].as_str().unwrap_or("Unknown"), email, access, direct, direct)
}

fn dav_grants(xml: &str, list: &mut Sharing) -> Result<()> {
    const DAV: &str = "DAV:";
    const CS: &str = "http://calendarserver.org/ns/";
    let doc =
        roxmltree::Document::parse_with_options(xml, roxmltree::ParsingOptions { nodes_limit: 100_000, ..Default::default() })?;
    let mut responses = doc.root_element().children().filter(|n| n.has_tag_name((DAV, "response")));
    let response = responses.next().context("No permissions response")?;
    let base = reqwest::Url::parse(&list.source.url)?;
    let href = response.children().find(|n| n.has_tag_name((DAV, "href"))).and_then(|n| n.text()).context("Missing href")?;
    ensure!(responses.next().is_none() && base.join(href)? == base, "Unexpected permissions response");
    let props: Vec<_> = response
        .children()
        .filter(|n| {
            n.has_tag_name((DAV, "propstat"))
                && n.children()
                    .any(|s| s.has_tag_name((DAV, "status")) && s.text().and_then(|t| t.split_whitespace().nth(1)) == Some("200"))
        })
        .flat_map(|s| s.children().filter(|n| n.has_tag_name((DAV, "prop"))))
        .flat_map(|p| p.children())
        .collect();
    if let Some(invite) = props.iter().find(|n| n.has_tag_name((CS, "invite"))) {
        list.listed = list.source.details.owned == Some(true);
        list.may_share = list.listed
            && list.rights.share == Some(true)
            && props.iter().any(|n| {
                n.has_tag_name((CS, "allowed-sharing-modes")) && n.descendants().any(|c| c.has_tag_name((CS, "can-be-shared")))
            });
        list.has_directory = list.may_share;
        for user in invite.children().filter(|n| n.has_tag_name((CS, "user"))) {
            let id = user.children().find(|n| n.has_tag_name((DAV, "href"))).and_then(|n| n.text()).unwrap_or_default();
            let email = id.strip_prefix("mailto:").unwrap_or_default();
            let name = user.children().find(|n| n.has_tag_name((CS, "common-name"))).and_then(|n| n.text()).unwrap_or(email);
            let access = if user.descendants().any(|n| n.has_tag_name((CS, "read-write"))) {
                Access::Edit
            } else if user.descendants().any(|n| n.has_tag_name((CS, "read"))) {
                Access::View
            } else {
                Access::Custom
            };
            let edit = access != Access::Custom && email.contains('@');
            list.people.push(grant(id, name, email, access, edit, edit));
        }
    } else if list.rights.read_acl == Some(true)
        && let Some(acl) = props.iter().find(|n| n.has_tag_name((DAV, "acl")))
    {
        // ACEs can be inherited, denied or protected. Never synthesize a
        // replacement ACL from two UI roles.
        list.listed = true;
        for ace in acl.children().filter(|n| n.has_tag_name((DAV, "ace"))) {
            let principal =
                ace.children().find(|n| n.has_tag_name((DAV, "principal"))).and_then(|n| n.children().find(|x| x.is_element()));
            let name = principal.map(|p| p.text().unwrap_or(p.tag_name().name())).unwrap_or("Unknown");
            let rights = ace
                .descendants()
                .filter(|n| n.has_tag_name((DAV, "privilege")))
                .filter_map(|n| n.children().find(|x| x.is_element()))
                .map(|p| p.tag_name().name())
                .collect::<Vec<_>>()
                .join(", ");
            let mode = if ace.children().any(|n| n.has_tag_name((DAV, "deny"))) { "Deny" } else { "Grant" };
            list.people.push(grant(name, &format!("{name} · {mode} {rights}"), "", Access::Custom, false, false));
        }
    }
    list.state = crate::store::digest(format!("{:?}", list.people).as_bytes());
    Ok(())
}

pub async fn sharing(acct: &Account, paths: &Paths, cal: &Calendar) -> Result<Sharing> {
    ensure!(!cal.details.service.native_tasks(),"Manage task list sharing in the provider’s app.");
    ensure!(acct.name == cal.account && !cal.is_local() && !cal.is_subscription(), "Choose a server collection");
    match Backend::of(acct, Some(cal)) {
        Backend::Jmap => crate::jmap_calendar::sharing(acct, paths, cal).await,
        Backend::Graph => {
            let g = graph::graph(acct, paths).await?;
            let d = graph::current_calendar(&g, acct, cal).await?;
            let owner = d.owned == Some(true);
            let mut list = Sharing::unlisted(cal, d);
            if owner && let Ok(rows) = g.pages(format!("{}/calendarPermissions", cal.url)).await {
                list.listed = true;
                list.has_directory = true;
                list.may_share = list.rights.share == Some(true);
                list.people = rows.iter().map(graph_grant).collect();
                list.state = crate::store::digest(&serde_json::to_vec(&rows)?);
            }
            Ok(list)
        }
        Backend::CalDav if google_dav(acct) => {
            let api = google::Api::new(acct, paths).await?;
            let id = google::id(&cal.url)?;
            let entry = api.entry(&id).await?;
            let owner = entry["accessRole"] == "owner";
            let mut d = cal.details.clone();
            let write = Some(owner || entry["accessRole"] == "writer");
            d.rights = Rights {
                read: Some(matches!(entry["accessRole"].as_str(), Some("reader" | "writer" | "owner"))),
                share: Some(owner),
                edit: write,
                add: write,
                remove: write,
                ..Default::default()
            };
            let mut list = Sharing::unlisted(cal, d);
            list.owner = id.clone();
            if owner && let Ok(rows) = api.list(&format!("calendars/{}/acl", segment(&id)?)).await {
                list.people = rows.iter().map(google_grant).collect();
                list.listed = true;
                list.may_share = true;
                list.has_directory = true;
                list.state = crate::store::digest(&serde_json::to_vec(&rows)?);
                list.remote = serde_json::to_string(&rows)?;
            }
            Ok(list)
        }
        Backend::CalDav => {
            let dav = client(acct, paths).await?;
            let d = discovery::current(&dav, acct, cal).await?;
            let owner = d.owned == Some(true) && d.owner == cal.details.owner;
            let mut list = Sharing::unlisted(cal, d);
            if (list.rights.read_acl == Some(true) || owner)
                && let Ok(xml) = dav.calendar_permissions(&cal.url).await
            {
                if dav_grants(&xml, &mut list).is_err() {
                    return Ok(list);
                }
                list.may_share &= owner;
            }
            Ok(list)
        }
        Backend::Local => unreachable!(),
    }
}

pub async fn change_share(
    acct: &Account,
    paths: &Paths,
    original: &Sharing,
    person: Option<&Share>,
    email: &str,
    access: Option<Access>,
) -> Result<()> {
    let c = &original.source;
    ensure!(original.may_share && original.listed && acct.name == c.account, "Sharing is unavailable");
    ensure!(!matches!(access, Some(Access::Custom | Access::Own)), "Unsupported permission");
    if c.details.service == Service::Jmap {
        return crate::jmap_calendar::change_share(acct, paths, original, person, email, access).await;
    }
    let fresh = sharing(acct, paths, c).await?;
    ensure!(
        fresh.listed && fresh.may_share && fresh.state == original.state && fresh.owner == original.owner,
        "Calendar permissions changed. Reopen Sharing."
    );
    let p = if let Some(person) = person {
        let mut matches = fresh.people.iter().filter(|p| p.id == person.id && p.email == person.email && p.identified);
        let p = matches.next().context("Recipient changed")?;
        ensure!(matches.next().is_none() && if access.is_some() { p.editable } else { p.removable }, "Protected permission");
        Some(p)
    } else {
        ensure!(
            fresh.has_directory
                && access.is_some()
                && email.contains('@')
                && !email.contains(char::is_whitespace)
                && !email.contains(['/', '?', '#', ',', ';'])
                && !email.chars().any(char::is_control)
                && !email.eq_ignore_ascii_case(acct.user())
                && !fresh.people.iter().any(|p| email.eq_ignore_ascii_case(&p.email)),
            "Enter another person’s email address without existing access"
        );
        None
    };
    match Backend::of(acct, Some(c)) {
        Backend::Graph => {
            let g = graph::graph(acct, paths).await?;
            let url = format!("{}/calendarPermissions", c.url);
            let role = if access == Some(Access::Edit) { "write" } else { "read" };
            if let Some(p) = p {
                let url = format!("{url}/{}", segment(&p.id)?);
                if access.is_none() {
                    g.call(Operation::Delete, &url, None, None).await?;
                } else {
                    g.call(Operation::Patch, &url, Some(&json!({"role":role})), None).await?;
                }
            } else {
                g.call(Operation::Post, &url, Some(&json!({"emailAddress":{"address":email},"role":role})), None).await?;
            }
        }
        Backend::CalDav if google_dav(acct) => {
            let api = google::Api::new(acct, paths).await?;
            let url = format!("calendars/{}/acl", segment(&google::id(&c.url)?)?);
            let role = if access == Some(Access::Edit) { "writer" } else { "reader" };
            if let Some(p) = p {
                let rows: Vec<Value> = serde_json::from_str(&fresh.remote)?;
                let row = rows.iter().find(|r| r["id"] == p.id).context("Missing grant")?;
                let url = format!("{url}/{}", segment(&p.id)?);
                let tag = row["etag"].as_str().context("Missing ACL revision")?;
                if access.is_none() {
                    api.request("DELETE", &url, None, Some(tag)).await?;
                } else {
                    api.request("PUT", &url, Some(json!({"scope":row["scope"],"role":role})), Some(tag)).await?;
                }
            } else {
                api.request("POST", &url, Some(json!({"scope":{"type":"user","value":email},"role":role})), None).await?;
            }
        }
        Backend::CalDav => {
            let dav = client(acct, paths).await?;
            let href = p.map_or_else(|| format!("mailto:{email}"), |p| p.id.clone());
            dav.change_calendar_invite(&c.url, &href, access.map(|a| a == Access::Edit)).await?;
        }
        _ => bail!("Sharing unavailable"),
    }
    let updated = sharing(acct, paths, c).await.context("Refresh to verify permission change")?;
    let recipient = |other: &&Share| p.map_or_else(|| other.email.eq_ignore_ascii_case(email), |p| p.id == other.id);
    let mut matches = updated.people.iter().filter(recipient);
    ensure!(
        updated.listed && updated.owner == fresh.owner && matches.next().map(|g| g.access) == access && matches.next().is_none(),
        "Provider did not confirm this permission change. Reopen Sharing."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restrict_edits_to_standard_individual_roles() {
        let mut row = json!({"id":"id", "role":"read", "emailAddress":{"address":"a@example.org"},
            "isRemovable":true, "allowedRoles":["read"]});
        let p = graph_grant(&row);
        assert!(p.removable && !p.editable);
        row["allowedRoles"] = json!(["read", "write"]);
        assert!(graph_grant(&row).editable);
        row["isRemovable"] = json!(false);
        assert!(!graph_grant(&row).editable);
        row["isRemovable"] = json!(true);
        for role in ["delegateWithPrivateEventAccess", "custom", "freeBusyRead"] {
            row["role"] = json!(role);
            let p = graph_grant(&row);
            assert!(!p.editable && !p.removable);
        }
        let mut acl = json!({"scope":{"type":"user","value":"a@example.org"},"id":"user:a@example.org","role":"writer"});
        assert!(!google_grant(&acl).editable);
        acl["etag"] = json!("rev");
        assert!(google_grant(&acl).editable);
        for kind in ["group", "default", "domain"] {
            acl["scope"]["type"] = json!(kind);
            assert!(!google_grant(&acl).removable);
        }
        acl["scope"]["type"] = json!("user");
        acl["role"] = json!("owner");
        assert!(!google_grant(&acl).removable);
    }

    #[test]
    fn dav_requires_matching_collection_and_advertised_sharing() -> Result<()> {
        let c = Calendar {
            id: 1,
            account: "a".into(),
            url: "https://dav.example/test/".into(),
            name: "Work".into(),
            color: String::new(),
            readonly: false,
            delegated: false,
            components: vec![],
            visible: true,
            sync_enabled: true,
            details: Details {
                service: Service::CalDav,
                owned: Some(true),
                rights: Rights { share: Some(true), read_acl: Some(true), ..Default::default() },
                ..Default::default()
            },
        };
        let read = |prop: &str| -> Result<Sharing> {
            let mut s = Sharing::unlisted(&c, c.details.clone());
            dav_grants(
                &format!(
                    r#"<multistatus xmlns="DAV:" xmlns:s="http://calendarserver.org/ns/">
                <response><href>/test/</href><propstat><status>HTTP/1.1 200 OK</status>
                <prop>{prop}</prop></propstat></response></multistatus>"#
                ),
                &mut s,
            )?;
            Ok(s)
        };
        let invite =
            "<s:invite><s:user><href>mailto:a@example.org</href><s:access><s:read-write/></s:access></s:user></s:invite>";
        assert!(!read(invite)?.may_share);
        let granted = read(&format!("{invite}<s:allowed-sharing-modes><s:can-be-shared/></s:allowed-sharing-modes>"))?;
        assert!(granted.may_share && granted.listed && granted.people[0].editable);
        assert_eq!(granted.people[0].access, Access::Edit);
        let generic =
            read("<acl><ace><principal><all/></principal><deny><privilege><write/></privilege></deny><protected/></ace></acl>")?;
        assert!(generic.listed && !generic.may_share && generic.people[0].name.contains("Deny write"));
        assert!(!generic.people[0].removable);
        let mut s = Sharing::unlisted(&c, c.details.clone());
        assert!(
            dav_grants(r#"<multistatus xmlns="DAV:"><response><href>/other/</href></response></multistatus>"#, &mut s).is_err()
        );
        Ok(())
    }
}
