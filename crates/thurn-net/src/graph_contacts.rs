//! Store Microsoft Graph contacts as vCards in the shared address book cache. Each Graph
//! contact folder maps to one address book. Contact groups are unsupported.

use anyhow::{Context, Result, bail};
use thurn_ical::contact::Field;
use thurn_ical::vcard::{self, Card, Prop};
use serde_json::{Value, json};
use crate::graph::{Graph, Operation, base, is_not_found, object_url};

const SELECT: &str = "id,displayName,givenName,middleName,surname,emailAddresses,businessPhones,homePhones,mobilePhone,companyName,department,jobTitle,personalNotes,homeAddress,businessAddress,otherAddress,title,generation,nickName,birthday,businessHomePage,spouseName,children,manager,assistantName,imAddresses,yomiGivenName,yomiSurname";

/// Cache Graph contacts in the same URL, ETag and vCard format as DAV contacts.
pub struct Stored {
    pub url: String,
    pub etag: String,
    pub data: String,
}

pub struct ContactChanges {
    pub full: bool,
    pub token: String,
    // Graph may report the same item on multiple pages. Last entry wins.
    pub rows: std::collections::HashMap<String, Option<Stored>>,
}

impl ContactChanges {
    pub fn listing(items: Vec<Stored>) -> Self {
        Self { full: true, token: String::new(),
            rows: items.into_iter().map(|item| (item.url.clone(), Some(item))).collect() }
    }
}

/// Retain folders with IDs even when their names are missing, so sync preserves cached cards.
fn folder_entries(items: &[Value]) -> Vec<(String, Option<String>)> {
    items
        .iter()
        .filter_map(|f| {
            let id = f["id"].as_str()?;
            let name = f["displayName"].as_str().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string);
            let Ok(url) = object_url("contactFolders", id) else {
                log::warn!("Skipped a contact folder with an invalid ID");
                return None;
            };
            Some((format!("{url}/contacts"), name))
        })
        .collect()
}

impl Graph {
    /// List the default contacts folder first. Display names may be absent.
    pub async fn folders(&self) -> Result<Vec<(String, Option<String>)>> {
        let b = base();
        let mut out = vec![(format!("{b}/me/contacts"), Some("Contacts".to_string()))];
        out.extend(folder_entries(&self.pages(format!("{b}/me/contactFolders?$top=100")).await?));
        Ok(out)
    }

    /// Accept a snapshot only after receiving a final valid delta link.
    pub async fn contact_delta(&self, folder: &str, cursor: &str) -> Result<Option<ContactChanges>> {
        let endpoint = format!("{folder}/delta");
        let valid = |url: &str| crate::graph::on_graph(url, &base())
            && url.split('?').next().is_some_and(|path| {
                // Graph can change contactFolders to contactfolders in a nextLink.
                let path = path.replace("/me/contactfolders/", "/me/contactFolders/");
                path == endpoint || path == format!("{folder}/microsoft.graph.delta")
            });
        let mut full = cursor.is_empty() || !valid(cursor);
        let first = format!("{endpoint}?$select={SELECT}");
        let mut url = if full { first.clone() } else { cursor.to_owned() };
        let mut visited = std::collections::HashSet::new();
        let mut rows = std::collections::HashMap::new();
        loop {
            anyhow::ensure!(visited.insert(url.clone()), "Repeated Graph contact page");
            let page = match self.call(Operation::Get, &url, None, None).await {
                Ok((_, page)) => page,
                Err(e) => match e.downcast_ref::<reqwest::StatusCode>().map(|s| s.as_u16()) {
                    Some(400 | 410) if !full => {
                        log::warn!("Graph contacts: reset; reason=cursor rejected");
                        full = true;
                        url = first.clone();
                        visited.clear();
                        rows.clear();
                        continue;
                    }
                    Some(400 | 404 | 405 | 501) if url == first => return Ok(None),
                    _ => return Err(e),
                }
            };
            for item in page["value"].as_array().context("Missing contact delta entries")? {
                let id = item["id"].as_str().filter(|s| !s.is_empty()).context("Missing Graph contact ID")?;
                let key = object_url("contacts", id)?;
                let value = if item.get("@removed").is_some() { None } else {
                    Some(stored(item).context("Invalid Graph contact")?)
                };
                rows.insert(key, value);
            }
            match (page.get("@odata.nextLink"), page.get("@odata.deltaLink")) {
                (Some(Value::String(next)), None) if valid(next) => url = next.clone(),
                (None, Some(Value::String(token))) if valid(token) => {
                    log::debug!("Graph contacts: delta pages={}", visited.len());
                    return Ok(Some(ContactChanges { full, token: token.clone(), rows }));
                }
                _ => bail!("Invalid contact delta continuation"),
            }
        }
    }

    pub async fn list(&self, folder: &str) -> Result<Vec<Stored>> {
        let mut contacts = Vec::new();
        // Keep only the vCard projection between pages. Return it only after
        // the whole listing succeeds, so a partial fetch cannot prune contacts.
        self.visit_pages(format!("{folder}?$top=500&$select={SELECT}"), |items| {
            for item in &items { contacts.push(stored(item).context("Invalid Graph contact")?); }
            Ok(false)
        }).await?;
        Ok(contacts)
    }

    pub async fn create(&self, folder: &str, card: &Card) -> Result<Stored> {
        let (_, v) = self.call(Operation::Post, folder, Some(&from_card(card)?), None).await?;
        stored(&v).context("the server's reply had no contact")
    }

    pub async fn update(&self, url: &str, etag: &str, card: &Card) -> Result<Stored> {
        let (_, v) = self.call(Operation::Patch, url, Some(&from_card(card)?), Some(etag)).await?;
        stored(&v).context("the server's reply had no contact")
    }

    pub async fn delete(&self, url: &str, etag: &str) -> Result<()> {
        match self.call(Operation::Delete, url, None, Some(etag)).await {
            Err(e) if is_not_found(&e) => Ok(()),
            r => r.map(|_| ()),
        }
    }
}

fn stored(c: &Value) -> Option<Stored> {
    let Ok(url) = object_url("contacts", c["id"].as_str()?) else {
        log::warn!("Skipped a contact with an invalid ID");
        return None;
    };
    Some(Stored {
        url,
        etag: c["@odata.etag"].as_str().or(c["changeKey"].as_str()).unwrap_or("").to_string(),
        data: to_card(c).to_string(),
    })
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

fn typed(name: &str, types: &str, value: &str) -> Prop {
    let mut p = Prop::new(name, value);
    if !types.is_empty() {
        p.params.push(("TYPE".into(), types.into()));
    }
    p
}

/// Use the Graph contact ID as the vCard UID.
fn to_card(c: &Value) -> Card {
    let given = s(c, "givenName");
    let family = s(c, "surname");
    let middle = s(c, "middleName");
    let mut name = s(c, "displayName").to_string();
    if name.is_empty() {
        name = [given, middle, family].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ");
    }
    let mut card = Card::new(s(c, "id"), &name);
    if !given.is_empty() || !family.is_empty() {
        let n = format!("{};{};{};;", vcard::escape(family), vcard::escape(given), vcard::escape(middle));
        if let Some(p) = card.props.iter_mut().find(|p| p.name == "N") {
            p.value = n;
        }
    }
    for e in c["emailAddresses"].as_array().into_iter().flatten() {
        let a = s(e, "address");
        if !a.is_empty() {
            card.props.push(typed("EMAIL", "", &vcard::escape(a)));
        }
    }
    if !s(c, "mobilePhone").is_empty() {
        card.props.push(typed("TEL", "cell", &vcard::escape(s(c, "mobilePhone"))));
    }
    for (key, t) in [("businessPhones", "work"), ("homePhones", "home")] {
        for p in c[key].as_array().into_iter().flatten().filter_map(|p| p.as_str()) {
            card.props.push(typed("TEL", t, &vcard::escape(p)));
        }
    }
    let (company, dept) = (s(c, "companyName"), s(c, "department"));
    if !company.is_empty() || !dept.is_empty() {
        let v = if dept.is_empty() { vcard::escape(company) } else { format!("{};{}", vcard::escape(company), vcard::escape(dept)) };
        card.props.push(Prop::new("ORG", &v));
    }
    card.set_text("TITLE", s(c, "jobTitle"));
    card.set_text("NOTE", s(c, "personalNotes"));
    if !s(c, "title").is_empty() || !s(c, "generation").is_empty() {
        let mut parts = card.name_parts();
        parts[0] = s(c, "title").into();
        parts[4] = s(c, "generation").into();
        card.set_name_parts(&parts);
        card.set_text("FN", &name);
    }
    card.set_text("NICKNAME", s(c, "nickName"));
    card.set_text("X-PHONETIC-FIRST-NAME", s(c, "yomiGivenName"));
    card.set_text("X-PHONETIC-LAST-NAME", s(c, "yomiSurname"));
    if let Some(b) = c["birthday"].as_str().and_then(|b| b.get(..10)) {
        let _ = card.set_birthday(b);
    }
    if !s(c, "businessHomePage").is_empty() {
        card.set_fields("URL", &[Field::new("work", s(c, "businessHomePage"))]);
    }
    let mut related = vec![];
    for (key, label) in [("spouseName", "spouse"), ("manager", "manager"), ("assistantName", "assistant")] {
        if !s(c, key).is_empty() {
            related.push(Field::new(label, s(c, key)));
        }
    }
    for ch in c["children"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
        related.push(Field::new("child", ch));
    }
    card.set_fields("X-ABRELATEDNAMES", &related);
    for im in c["imAddresses"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).filter(|x| !x.trim().is_empty()) {
        card.props.push(Prop::new("IMPP", &vcard::escape(im.trim())));
    }
    for (key, t) in [("homeAddress", "home"), ("businessAddress", "work"), ("otherAddress", "")] {
        let a = &c[key];
        let parts = [s(a, "street"), s(a, "city"), s(a, "state"), s(a, "postalCode"), s(a, "countryOrRegion")];
        if parts.iter().any(|p| !p.is_empty()) {
            let v = format!(";;{}", parts.iter().map(|p| vcard::escape(p)).collect::<Vec<_>>().join(";"));
            card.props.push(typed("ADR", t, &v));
        }
    }
    card
}

/// Include empty fields so clearing a vCard value also clears it on Graph.
fn from_card(card: &Card) -> Result<Value> {
    if card.is_group() {
        bail!("Microsoft 365 contacts have no lists");
    }
    let n = card.get("N").map(|p| vcard::components(&p.value)).unwrap_or_default();
    let part = |i: usize| n.get(i).cloned().unwrap_or_default();
    let emails = card.emails();
    if emails.len() > 3 {
        bail!("Microsoft 365 keeps at most 3 email addresses per contact");
    }
    let name = card.name();
    let mut mobile = None;
    let (mut work, mut home) = (vec![], vec![]);
    for f in card.fields("TEL") {
        if (f.label == "mobile" || f.label == "iPhone") && mobile.is_none() {
            mobile = Some(f.value);
        } else if f.label == "home" {
            home.push(f.value);
        } else {
            work.push(f.value);
        }
    }
    let parts = card.name_parts();
    let related = card.fields("X-ABRELATEDNAMES");
    let rel = |l: &str| related.iter().find(|f| f.label == l).map(|f| f.value.clone()).unwrap_or_default();
    // Graph requires a year when storing birthdays.
    let birthday = Some(card.birthday()).filter(|b| b.len() == 10 && !b.starts_with('-')).map(|b| format!("{b}T00:00:00Z"));
    let org = card.get("ORG").map(|p| vcard::components(&p.value)).unwrap_or_default();
    let empty_addr = json!({"street": "", "city": "", "state": "", "postalCode": "", "countryOrRegion": ""});
    let (mut home_a, mut work_a, mut other_a) = (empty_addr.clone(), empty_addr.clone(), empty_addr.clone());
    for p in card.all("ADR") {
        let c = vcard::components(&p.value);
        let g = |i: usize| c.get(i).cloned().unwrap_or_default();
        // ADR fields follow vCard order from PO box through country.
        let street = [g(0), g(1), g(2)].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("\n");
        let a = json!({"street": street, "city": g(3), "state": g(4), "postalCode": g(5), "countryOrRegion": g(6)});
        let types = p.types();
        if types.iter().any(|t| t == "home") {
            home_a = a;
        } else if types.iter().any(|t| t == "work") {
            work_a = a;
        } else {
            other_a = a;
        }
    }
    Ok(json!({
        "displayName": name,
        "givenName": part(1),
        "surname": part(0),
        "middleName": part(2),
        "title": parts[0],
        "generation": parts[4],
        "nickName": card.text("NICKNAME"),
        "yomiGivenName": card.text("X-PHONETIC-FIRST-NAME"),
        "yomiSurname": card.text("X-PHONETIC-LAST-NAME"),
        "birthday": birthday,
        "businessHomePage": card.fields("URL").first().map(|f| f.value.clone()).unwrap_or_default(),
        "spouseName": rel("spouse"),
        "manager": rel("manager"),
        "assistantName": rel("assistant"),
        "children": related.iter().filter(|f| f.label == "child").map(|f| f.value.clone()).collect::<Vec<_>>(),
        "imAddresses": card.ims().into_iter().take(3).map(|f| if f.label == "sip" { format!("sip:{}", f.value) } else { f.value }).collect::<Vec<_>>(),
        "emailAddresses": emails.iter().map(|(_, a)| json!({"address": a, "name": name})).collect::<Vec<_>>(),
        "mobilePhone": mobile,
        "businessPhones": work,
        "homePhones": home,
        "companyName": org.first().cloned().unwrap_or_default(),
        "department": org.get(1).cloned().unwrap_or_default(),
        "jobTitle": card.text("TITLE"),
        "personalNotes": card.text("NOTE"),
        "homeAddress": home_a,
        "businessAddress": work_a,
        "otherAddress": other_a,
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An unnamed contact folder still owns its cached cards.
    #[test]
    fn folders_without_names_are_kept_by_id() {
        let items = vec![json!({"id": "A", "displayName": "Work"}), json!({"id": "B"}), json!({"id": "C", "displayName": 7}), json!({"id": "D", "displayName": " "}), json!({"id": ".."}), json!({"id": "a/b"})];
        let got = folder_entries(&items);
        assert_eq!(got.len(), 4);
        assert_eq!(got[0], (format!("{}/me/contactFolders/A/contacts", base()), Some("Work".to_string())));
        assert!(got[1..].iter().all(|(_, n)| n.is_none()), "{got:?}");
        assert_eq!(got[1].0, format!("{}/me/contactFolders/B/contacts", base()));
    }

    #[test]
    fn saved_contact_address_is_the_raw_id_or_nothing() {
        let id = "AAMkAGI2TG93_AAA-x+y==";
        assert_eq!(stored(&json!({"id": id})).unwrap().url, format!("{}/me/contacts/{id}", base()));
        for bad in ["", ".", "..", "a/b", "a?b", "a#b"] {
            assert!(stored(&json!({"id": bad})).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn round_trip() {
        let g = json!({
            "id": "AAMk1", "@odata.etag": "W/\"abc\"",
            "displayName": "Ann Lee", "givenName": "Ann", "surname": "Lee",
            "emailAddresses": [{"address": "ann@work.example", "name": "Ann Lee"}, {"address": "ann@home.example"}],
            "mobilePhone": "+1 555 0100", "businessPhones": ["+1 555 0101"], "homePhones": [],
            "companyName": "Acme, Inc.", "department": "Sales", "jobTitle": "Boss",
            "personalNotes": "met at the fair; likes tea",
            "businessAddress": {"street": "1 Main St", "city": "Springfield", "state": "IL", "postalCode": "62701", "countryOrRegion": "USA"},
            "homeAddress": {}, "otherAddress": {}
        });
        let st = stored(&g).unwrap();
        assert_eq!(st.url, format!("{}/me/contacts/AAMk1", base()));
        assert_eq!(st.etag, "W/\"abc\"");
        let card = vcard::parse(&st.data).unwrap();
        assert_eq!(card.uid(), "AAMk1");
        assert_eq!(card.name(), "Ann Lee");
        assert_eq!(card.emails().len(), 2);
        assert_eq!(card.org(), "Acme, Inc., Sales");
        assert!(card.text("NOTE").contains("likes tea"));
        let back = from_card(&card).unwrap();
        assert_eq!(back["givenName"], "Ann");
        assert_eq!(back["surname"], "Lee");
        assert_eq!(back["mobilePhone"], "+1 555 0100");
        assert_eq!(back["businessPhones"][0], "+1 555 0101");
        assert_eq!(back["companyName"], "Acme, Inc.");
        assert_eq!(back["department"], "Sales");
        assert_eq!(back["businessAddress"]["city"], "Springfield");
        assert_eq!(back["homeAddress"]["city"], "", "cleared fields are sent cleared");
        assert_eq!(back["emailAddresses"][1]["address"], "ann@home.example");
    }

    #[test]
    fn more_fields() {
        let g = json!({
            "id": "AAMk2", "displayName": "Dr. Bo Chan Jr.", "givenName": "Bo", "surname": "Chan", "title": "Dr.", "generation": "Jr.",
            "nickName": "Bobo", "birthday": "1980-03-15T00:00:00Z", "businessHomePage": "https://chan.example",
            "spouseName": "Al", "children": ["Cy", "Di"], "imAddresses": ["sip:bo@chan.example"], "emailAddresses": [], "businessPhones": [], "homePhones": []
        });
        let card = vcard::parse(&stored(&g).unwrap().data).unwrap();
        assert_eq!(card.name_parts()[0], "Dr.");
        assert_eq!(card.name(), "Dr. Bo Chan Jr.");
        assert_eq!(card.birthday(), "1980-03-15");
        assert_eq!(card.fields("X-ABRELATEDNAMES").len(), 3);
        let back = from_card(&card).unwrap();
        assert_eq!(back["title"], "Dr.");
        assert_eq!(back["generation"], "Jr.");
        assert_eq!(back["nickName"], "Bobo");
        assert_eq!(back["birthday"], "1980-03-15T00:00:00Z");
        assert_eq!(back["businessHomePage"], "https://chan.example");
        assert_eq!(back["spouseName"], "Al");
        assert_eq!(back["children"][1], "Di");
        assert_eq!(back["imAddresses"][0], "sip:bo@chan.example");
    }

    #[test]
    fn limits() {
        let mut c = Card::new("x", "Too Many");
        c.set_list("EMAIL", &[(vec![], "a@x.example".into()), (vec![], "b@x.example".into()), (vec![], "c@x.example".into()), (vec![], "d@x.example".into())]);
        assert!(from_card(&c).is_err());
        assert!(from_card(&Card::new_group("g", "Team")).is_err());
    }
}
