//! A mail import can race Exchange adding the original meeting. Keep both
//! resources intact and derive the display choice from the current UID index.
use super::*;
use crate::invite::{Person, X_ACCOUNT, X_FROM};

/// Exchange assigns a new iCalUId to a private import. Check the original
/// invitation UID in its extended property as well as native meeting UIDs.
/// Query only the selected calendar, including series masters outside the view.
pub(super) async fn on_server(g: &Graph, cal: &Calendar, uid: &str) -> Result<bool> {
    let url = format!(
        "{}/events?$select=id,iCalUId&$top=500&$expand=singleValueExtendedProperties($filter=id eq '{EXT}')",
        cal.url
    );
    g.visit_pages(url, |events| {
        for event in events {
            if matches_uid(&event, uid)? {
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await
    .context("Could not check Microsoft 365 for this event. Nothing was imported")
}

fn matches_uid(event: &Value, uid: &str) -> Result<bool> {
    if s(event, "iCalUId") == uid {
        return Ok(true);
    }
    if let Some(prop) = event["singleValueExtendedProperties"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| s(p, "id").eq_ignore_ascii_case(EXT))
    {
        let stored =
            calendar::parse_ical(s(prop, "value")).context("Could not verify a previously imported invitation")?;
        return Ok(stored.children_named("VEVENT").any(|v| v.text("UID") == uid));
    }
    anyhow::ensure!(
        !s(event, "iCalUId").trim().is_empty(),
        "Microsoft 365 returned an event without an iCalendar UID"
    );
    Ok(false)
}

fn master(o: &Object) -> Option<&Component> {
    let mut events = o
        .ical
        .children_named("VEVENT")
        .filter(|v| v.get("RECURRENCE-ID").is_none());
    let first = events.next()?;
    events.next().is_none().then_some(first)
}

#[derive(PartialEq)]
struct Meeting {
    uid: String,
    organizer: String,
}

fn identity(v: &Component) -> Option<(Meeting, bool)> {
    let uid = v.text("UID");
    let organizer = Person::of(v.get("ORGANIZER")?).email.to_ascii_lowercase();
    if uid.trim().is_empty() || !organizer.contains('@') || v.text(X_GRAPH_ID).is_empty() {
        return None;
    }
    let imported = match (v.get(X_ACCOUNT), v.get(X_FROM)) {
        (Some(a), Some(f)) if !a.value.is_empty() && !f.value.is_empty() => true,
        (None, None) => false,
        _ => return None,
    };
    Some((Meeting { uid, organizer }, imported))
}

// Look beyond the displayed range: the organizer may have moved the meeting.
// Multiple native meetings are ambiguous, so leave every copy visible.
fn group(store: &Store, o: &Object, want_import: bool) -> Result<Vec<Object>> {
    let Some(v) = master(o) else { return Ok(vec![]) };
    if v.get(X_ACCOUNT).is_some() != want_import {
        return Ok(vec![]);
    }
    let Some((key, _)) = identity(v) else { return Ok(vec![]) };
    let mut native = None;
    let mut imports = Vec::new();
    for other in store.calendar_matches(o.calendar, &calendar::Lookup::Uid(&key.uid))? {
        let Some((other_key, imported)) = master(&other).and_then(identity) else {
            continue;
        };
        if other_key != key {
            continue;
        }
        if imported {
            imports.push(other);
        } else if native.replace(other).is_some() {
            return Ok(vec![]);
        }
    }
    let Some(native) = native else { return Ok(vec![]) };
    if !want_import && o.id != native.id {
        return Ok(vec![]);
    }
    let id = graph_id(&native)?;
    imports.retain(|i| i.url != native.url && graph_id(i).is_ok_and(|other| other != id));
    Ok(imports)
}

pub(crate) fn hidden_import(store: &Store, o: &Object) -> Result<bool> {
    Ok(group(store, o, true)?.iter().any(|copy| copy.id == o.id))
}

/// Imported appointments hidden behind this Exchange meeting, for explicit review.
pub fn imported_copies(store: &Store, native: &Object) -> Result<Vec<Object>> {
    group(store, native, false)
}

fn verify_pair(native: &Value, copy: &Value, expected: &Meeting) -> Result<()> {
    let valid = |event: &Value, imported| {
        identity(&to_vevent(event)).is_some_and(|(key, role)| key == *expected && role == imported)
    };
    anyhow::ensure!(
        s(native, "id") != s(copy, "id")
            && native["isCancelled"] != true
            && invitation_data(native).is_none()
            && valid(native, false)
            && invitation_data(copy).is_some()
            && valid(copy, true)
            && copy["isOrganizer"] == true
            && copy["attendees"].as_array().is_some_and(Vec::is_empty),
        "These events are no longer a meeting and a private imported copy. Sync the calendar and review them again."
    );
    Ok(())
}

/// Recheck both server resources before removing only the confirmed appointment.
/// Never use the ordinary meeting deletion path, which could notify attendees.
pub async fn remove_imported_copy(
    acct: &Account,
    paths: &Paths,
    cal: &Calendar,
    native: &Object,
    copy: &Object,
) -> Result<()> {
    anyhow::ensure!(
        uses_graph(acct)
            && is_graph(cal)
            && cal.account == acct.name
            && !cal.readonly
            && !cal.delegated
            && native.calendar == cal.id
            && copy.calendar == cal.id,
        "This calendar cannot be changed"
    );
    let store = Store::open(paths)?;
    anyhow::ensure!(
        imported_copies(&store, native)?
            .iter()
            .any(|o| o.id == copy.id && o.url == copy.url && o.etag == copy.etag),
        "The imported copy changed. Sync the calendar and review it again."
    );
    let (key, _) = master(native).and_then(identity).context("Missing meeting details")?;
    let g = graph(acct, paths).await?;
    let load = async |o: &Object| -> Result<Value> {
        let id = graph_id(o)?;
        anyhow::ensure!(
            o.url == format!("{}/me/events/{id}", base()) && !id.contains(['/', '?', '#']),
            "Invalid event address"
        );
        let url = format!("{}?$expand=singleValueExtendedProperties($filter=id eq '{EXT}')", o.url);
        let (_, event) = g.call(Operation::Get, &url, None, None).await?;
        anyhow::ensure!(
            s(&event, "id") == id && !o.etag.is_empty() && s(&event, "@odata.etag") == o.etag,
            "The event changed. Sync the calendar and review it again."
        );
        Ok(event)
    };
    let appointment = load(copy).await?;
    let meeting = load(native).await?;
    verify_pair(&meeting, &appointment, &key)?;
    g.call(Operation::Delete, &copy.url, None, Some(&copy.etag)).await?;
    store.delete_event(cal.id, &copy.url)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use calendar::Lookup;

    fn pair() -> (Value, Value) {
        let native = json!({
            "id":"native","subject":"Team meeting","iCalUId":"uid-1","isOrganizer":false,
            "organizer":{"emailAddress":{"address":"Host@example.org"}},
            "start":{"dateTime":"2027-01-06T16:00:00","timeZone":"UTC"},
            "end":{"dateTime":"2027-01-06T17:00:00","timeZone":"UTC"}
        });
        let mut copy = native.clone();
        copy["id"] = json!("import");
        copy["subject"] = json!("Fw: Team meeting");
        copy["iCalUId"] = json!("server-assigned");
        copy["isOrganizer"] = json!(true);
        copy["attendees"] = json!([]);
        let data = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:uid-1\r\nORGANIZER:mailto:host@example.org\r\nX-THURN-ACCOUNT:mail\r\nX-THURN-FROM:mailto:user@example.org\r\nEND:VEVENT\r\nEND:VCALENDAR";
        copy["singleValueExtendedProperties"] = json!([{"id":EXT, "value":data}]);
        (native, copy)
    }

    #[test]
    fn preflight_checks_both_native_and_original_invitation_uids() -> Result<()> {
        let (native, copy) = pair();
        assert!(matches_uid(&native, "uid-1")?);
        assert!(matches_uid(&copy, "uid-1")?);
        assert!(!matches_uid(&native, "UID-1")?);
        assert!(!matches_uid(&copy, "another")?);
        assert!(matches_uid(&json!({"id": "incomplete"}), "uid-1").is_err());
        Ok(())
    }

    #[test]
    fn native_series_wins_regardless_of_arrival_order_and_keeps_raw_copy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: tmp.path().into(),
            config_file: tmp.path().join("config.toml"),
        };
        let store = Store::open(&paths)?;
        let url = format!("{}/me/calendars/main", base());
        let id = store.upsert_calendar("account", &url, "Calendar", "", false, false)?;
        let cal = calendar::calendars(&store)?.into_iter().find(|c| c.id == id).unwrap();
        let cals = std::slice::from_ref(&cal);
        let (mut native, copy) = pair();
        let put = |id, event: &Value| {
            let mut root = Component::new("VCALENDAR");
            let mut v = to_vevent(event);
            v.set_raw("RRULE", &[], "FREQ=WEEKLY");
            root.children.push(v);
            store.put_event(id, s(event, "id"), "v1", &root.to_string())
        };
        let visible = || calendar::lookup(&store, cals, Lookup::Uid("uid-1"));
        put(id, &copy)?;
        let other = store.upsert_calendar("account", &format!("{url}2"), "Other", "", false, false)?;
        put(other, &native)?;
        assert_eq!(visible()?[0].url, "import");
        put(id, &native)?;
        let found = visible()?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].url, "native");
        assert_eq!(imported_copies(&store, &found[0])?[0].url, "import");
        assert_eq!(calendar::calendar_objects(&store, cals)?.len(), 1);
        let (lo, hi) = calendar::day_bounds(Tz::UTC, jiff::civil::date(2027, 1, 13))?;
        let range = calendar::lookup(&store, cals, Lookup::Range(lo, hi))?;
        assert_eq!(calendar::occurrences(&range, lo, hi).len(), 1);
        assert_eq!(calendar::lookup(&store, cals, Lookup::Url("import"))?.len(), 1);
        assert_eq!(calendar::export_ics(&store, &cal)?.matches("BEGIN:VEVENT").count(), 2);
        store.delete_event(id, "native")?;
        assert_eq!(visible()?[0].url, "import");
        store.delete_event(id, "import")?;
        put(id, &native)?;
        put(id, &copy)?;
        assert_eq!(visible()?.len(), 1);
        native["id"] = json!("another");
        put(id, &native)?;
        assert_eq!(visible()?.len(), 3);
        store.delete_event(id, "native")?;
        native["organizer"]["emailAddress"]["address"] = json!("other@example.org");
        put(id, &native)?;
        assert_eq!(visible()?.len(), 2);
        Ok(())
    }

    #[test]
    fn cleanup_requires_a_live_meeting_and_private_appointment() {
        let (native, mut copy) = pair();
        let key = identity(&to_vevent(&native)).unwrap().0;
        assert!(verify_pair(&native, &copy, &key).is_ok());
        assert!(verify_pair(&copy, &native, &key).is_err());
        assert!(verify_pair(&native, &native, &key).is_err());
        let mut changed = native.clone();
        changed["iCalUId"] = json!("uid-2");
        assert!(verify_pair(&changed, &copy, &key).is_err());
        copy["attendees"] = json!([{"emailAddress":{"address":"user@example.org"}}]);
        assert!(verify_pair(&native, &copy, &key).is_err());
        copy["attendees"] = json!([]);
        copy["singleValueExtendedProperties"] = json!([]);
        assert!(verify_pair(&native, &copy, &key).is_err());
    }
}
