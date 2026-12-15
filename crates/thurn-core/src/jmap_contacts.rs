//! Native JMAP address books and ContactCards (RFC 9610). The existing address
//! book and search interfaces consume vCards; conversion happens at this boundary.
use crate::{
    Paths,
    addressbook::{Book, Entry},
    config::Account,
    store::Store,
};
use anyhow::{Context, Result, bail, ensure};
use crate::jmap::collections::{CollectionApi, array, field, revision};
use calcard_next::{jscontact::JSContact, vcard::VCard};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use thurn_dav::vcard::Card;

const CONTACTS: &str = "urn:ietf:params:jmap:contacts";
const STATE: &str = "jmap.contacts.snapshot";

impl CollectionApi {
    async fn current(&self, entry: &Entry) -> Result<(Value, String)> {
        let res = self
            .call("ContactCard/get", json!({"ids":[entry.url]}))
            .await?;
        let card = array(&res, "list")?
            .first()
            .context("Contact no longer exists")?;
        ensure!(
            field(card, "id")? == entry.url && revision(card) == entry.etag,
            "Contact changed on the server; sync before editing"
        );
        Ok((card.clone(), field(&res, "state")?.into()))
    }
}

fn as_vcard(card: &Value) -> Result<String> {
    let mut object = card.as_object().context("Invalid ContactCard")?.clone();
    object.remove("id");
    object.remove("addressBookIds");
    let text = Value::Object(object).to_string();
    let js = JSContact::<String, String>::parse(&text).map_err(anyhow::Error::msg)?;
    Ok(js
        .into_vcard()
        .context("Invalid JSContact card")?
        .to_string())
}

fn as_js(card: &Card) -> Result<Value> {
    let mut card = card.clone();
    for prop in &mut card.props {
        match prop.name.as_str() {
            "X-ADDRESSBOOKSERVER-KIND" => prop.name = "KIND".into(),
            "X-ADDRESSBOOKSERVER-MEMBER" => prop.name = "MEMBER".into(),
            _ => {}
        }
    }
    let vcard = VCard::parse(card.to_string()).map_err(|_| anyhow::anyhow!("Invalid vCard"))?;
    Ok(serde_json::to_value(
        vcard.into_jscontact::<String, String>(),
    )?)
}

pub(crate) async fn test(acct: &Account, paths: &Paths) -> Result<usize> {
    let c = CollectionApi::connect(acct, paths, CONTACTS).await?;
    Ok(array(&c.call("AddressBook/get", json!({})).await?, "list")?.len())
}

pub(crate) async fn sync(acct: &Account, paths: &Paths) -> Result<usize> {
    let c = CollectionApi::connect(acct, paths, CONTACTS).await?;
    let store = Store::open(paths)?;
    let previous = store.state(&acct.name, STATE)?;
    let books = c.call("AddressBook/get", json!({})).await?;
    let initial = c.call("ContactCard/get", json!({"ids":[]})).await?;
    let state = field(&initial, "state")?;
    let stamp = json!([c.account, field(&books, "state")?, state]).to_string();
    if previous.as_ref() == Some(&stamp) {
        return Ok(0);
    }
    let cards = c.snapshot("ContactCard", state).await?;
    store.transaction(|s| {
        ensure!(
            s.state(&acct.name, STATE)? == previous,
            "Concurrent address book sync; retry"
        );
        let mut book_ids = HashMap::new();
        let mut missing = HashMap::new();
        for book in array(&books, "list")? {
            let id = field(book, "id")?;
            let local = s.upsert_book(&acct.name, id, field(book, "name")?)?;
            missing.insert(local, s.dav_etags(thurn_dav::Kind::Contacts, local)?);
            book_ids.insert(id, local);
        }
        let mut changed = 0;
        for card in &cards {
            let id = field(card, "id")?;
            let etag = revision(card);
            let books = card["addressBookIds"]
                .as_object()
                .context("Missing contact memberships")?;
            let mut data = None;
            for (book, member) in books {
                if member != &Value::Bool(true) {
                    continue;
                }
                let local = *book_ids
                    .get(book.as_str())
                    .context("Unknown contact address book; retry sync")?;
                if missing.get_mut(&local).unwrap().remove(id).as_ref() != Some(&etag) {
                    if data.is_none() {
                        data = Some(as_vcard(card)?);
                    }
                    s.put_card(local, id, &etag, data.as_deref().unwrap())?;
                    changed += 1;
                }
            }
        }
        for (book, ids) in missing {
            for id in ids.keys() {
                changed += s.delete_card(book, id)? as usize;
            }
        }
        s.drop_books(&acct.name, &book_ids.into_values().collect::<Vec<_>>())?;
        s.set_state(&acct.name, STATE, Some(&stamp))?;
        Ok(changed)
    })
}

// Diff the two editable vCard projections. Only send changed paths so that
// server-side JSContact extensions and unedited properties survive an edit.
fn patch(old: &Value, new: &Value, prefix: &str, out: &mut Map<String, Value>) {
    if old == new {
        return;
    }
    if let (Some(a), Some(b)) = (old.as_object(), new.as_object()) {
        for k in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
            let part = k.replace('~', "~0").replace('/', "~1");
            let path = if prefix.is_empty() {
                part
            } else {
                format!("{prefix}/{part}")
            };
            patch(&old[k], &new[k], &path, out);
        }
    } else {
        out.insert(prefix.into(), new.clone());
    }
}

fn set_ok(res: &Value, op: &str, failure: &str, id: &str) -> Result<()> {
    if let Some(err) = res[failure].get(id) {
        bail!(
            "Contact {op} failed: {}",
            err["type"].as_str().unwrap_or("unknown JMAP error")
        );
    }
    let success = if op == "destroyed" {
        array(res, op)?.iter().any(|v| v == id)
    } else {
        res[op].get(id).is_some()
    };
    ensure!(success, "Missing contact {op} result");
    Ok(())
}

pub(crate) async fn save(
    acct: &Account,
    paths: &Paths,
    book: &Book,
    entry: Option<&Entry>,
    card: &Card,
) -> Result<String> {
    let c = CollectionApi::connect(acct, paths, CONTACTS).await?;
    let mut new = as_js(card)?;
    let id = if let Some(e) = entry {
        let (_, state) = c.current(e).await?;
        let old = as_js(&e.card)?;
        let mut changes = Map::new();
        patch(&old, &new, "", &mut changes);
        if changes.is_empty() {
            return Ok(e.url.clone());
        }
        let res = c
            .call(
                "ContactCard/set",
                json!({"ifInState":state,"update":{(&e.url):changes}}),
            )
            .await?;
        set_ok(&res, "updated", "notUpdated", &e.url)?;
        e.url.clone()
    } else {
        new["addressBookIds"] = json!({(&book.url):true});
        let res = c
            .call("ContactCard/set", json!({"create":{"new":new}}))
            .await?;
        set_ok(&res, "created", "notCreated", "new")?;
        field(&res["created"]["new"], "id")?.into()
    };
    sync(acct, paths).await?;
    Ok(id)
}

pub(crate) async fn delete(acct: &Account, paths: &Paths, entry: &Entry) -> Result<()> {
    let c = CollectionApi::connect(acct, paths, CONTACTS).await?;
    let (card, state) = c.current(entry).await?;
    let memberships = card["addressBookIds"]
        .as_object()
        .context("Missing contact memberships")?;
    if memberships.len() > 1 {
        let book = Store::open(paths)?
            .books()?
            .into_iter()
            .find(|b| b.id == entry.book && b.account == acct.name)
            .context("Address book no longer exists")?;
        ensure!(
            memberships.contains_key(&book.url),
            "Contact no longer belongs to this address book"
        );
        let mut keep = memberships.clone();
        keep.remove(&book.url);
        let res = c
            .call(
                "ContactCard/set",
                json!({"ifInState":state,"update":{(&entry.url):{"addressBookIds":keep}}}),
            )
            .await?;
        set_ok(&res, "updated", "notUpdated", &entry.url)?;
    } else {
        let res = c
            .call(
                "ContactCard/set",
                json!({"ifInState":state,"destroy":[entry.url]}),
            )
            .await?;
        set_ok(&res, "destroyed", "notDestroyed", &entry.url)?;
    }
    sync(acct, paths).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_preserves_unedited_fields_and_stable_ids() {
        let remote = json!({"@type":"Card","version":"1.0","uid":"test-id",
            "name":{"full":"Test Person"},"emails":{"a/b":{"address":"old@example.org"}},
            "x-example:private":{"key":42}});
        let before = thurn_dav::vcard::parse(&as_vcard(&remote).unwrap()).unwrap();
        let mut after = before.clone();
        let email = after.props.iter_mut().find(|p| p.name == "EMAIL").unwrap();
        email.value = "new@example.org".into();
        let mut changes = Map::new();
        patch(
            &as_js(&before).unwrap(),
            &as_js(&after).unwrap(),
            "",
            &mut changes,
        );
        assert_eq!(
            Value::Object(changes),
            json!({"emails/a~1b/address":"new@example.org"})
        );
    }

    #[test]
    fn groups_created_in_the_editor_round_trip() {
        let mut group = Card::new_group("team", "Team");
        group.set_members(&["12ad47bd-befa-40ce-be53-3a5aa8f3414b".into()]);
        let js = as_js(&group).unwrap();
        assert_eq!(js["kind"], "group");
        assert_eq!(js["members"].as_object().unwrap().len(), 1);
        let back = thurn_dav::vcard::parse(&as_vcard(&js).unwrap()).unwrap();
        assert!(back.is_group());
        assert_eq!(back.members(), group.members());
    }
}
