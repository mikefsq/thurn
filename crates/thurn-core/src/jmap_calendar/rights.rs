//! Authorize against the current remote event, before applying the editor's patch.
//! A move or a multi-calendar event must satisfy every affected calendar.
use super::*;

pub(super) fn effective(read_only: bool, cal: &Value, create: Option<bool>) -> Rights {
    let r = &cal["myRights"];
    let write = |key: &str| if read_only { Some(false) } else { r[key].as_bool() };
    let all = write("mayWriteAll");
    let own = write("mayWriteOwn");
    let add = match (all, own) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    };
    Rights {
        read: r["mayReadItems"].as_bool(),
        free_busy: r["mayReadFreeBusy"].as_bool(),
        add,
        edit: all,
        remove: all,
        write_own: own,
        properties: if read_only { Some(false) } else { cal["isSubscribed"].as_bool() },
        read_acl: cal.get("shareWith").map(|s| s.is_object() || s.is_null()),
        share: write("mayShare"),
        delete: write("mayDelete"),
        create_calendar: if read_only { Some(false) } else { create },
        private: write("mayUpdatePrivate"),
        rsvp: write("mayRSVP"),
    }
}

fn address(value: &Value) -> Option<String> {
    let raw = value["calendarAddress"].as_str()?;
    let url = reqwest::Url::parse(raw).ok()?;
    // RFC 3986 syntax normalization. Keep reserved octets and the local
    // part of a mail address case-sensitive.
    let mut out = String::new();
    let mut chars = url.as_str().chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let byte = chars.next()?.to_digit(16)? * 16 + chars.next()?.to_digit(16)?;
        let c = char::from_u32(byte)?;
        if c.is_ascii_alphanumeric() || "-._~".contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(out)
}

fn mine(p: &Value, identities: &HashSet<String>) -> bool {
    address(p).is_some_and(|a| identities.contains(&a))
}

fn own_or_unowned(event: &Value, identities: &HashSet<String>) -> bool {
    if event["participants"].is_null() {
        return true;
    }
    let Some(people) = event["participants"].as_object() else { return false };
    let mut unowned = true;
    for p in people.values() {
        if !p.is_object() || p.get("isOwner").is_some_and(|v| !v.is_boolean()) {
            return false;
        }
        if p["isOwner"] == true || p["roles"]["owner"] == true {
            if mine(p, identities) {
                return true;
            }
            unowned = false;
        }
    }
    unowned
}

fn permitted_field(path: &str, event: &Value, r: &Rights, identities: &HashSet<String>) -> bool {
    let path = path
        .strip_prefix("recurrenceOverrides/")
        .and_then(|tail| tail.split_once('/').map(|(_, prop)| prop))
        .unwrap_or(path);
    let mut parts = path.split('/');
    match parts.next() {
        Some("keywords" | "color" | "freeBusyStatus" | "useDefaultAlerts" | "alerts") => r.private == Some(true),
        Some("participants") if r.rsvp == Some(true) => {
            let Some(id) = parts.next() else { return false };
            let id = crate::jmap::collections::pointer_unescape(id);
            matches!(parts.next(), Some("participationStatus" | "expectReply" | "scheduleSequence" | "scheduleUpdated"))
                && parts.next().is_none()
                && mine(&event["participants"][&id], identities)
        }
        _ => false,
    }
}

type Patch = serde_json::Map<String, Value>;

fn allows(r: &Rights, event: &Value, patch: Option<&Patch>, identities: &HashSet<String>) -> bool {
    if r.read != Some(true) {
        return false;
    }
    let full = r.edit == Some(true) || (r.write_own == Some(true) && own_or_unowned(event, identities));
    let Some(patch) = patch else {
        return full;
    };
    patch.keys().all(|key| {
        if key == "calendarIds" {
            return full;
        }
        (full && event["isOrigin"] != false) || permitted_field(key, event, r, identities)
    })
}

pub(super) async fn authorize(api: &CollectionApi, id: &str, event: &Value, patch: Option<&Patch>) -> Result<()> {
    ensure!(!api.read_only(), "JMAP account is read only");
    let members = event["calendarIds"].as_object().context("Missing calendar memberships")?;
    ensure!(
        members.get(id) == Some(&Value::Bool(true)) && members.values().all(|v| v == true),
        "Event moved to another calendar"
    );
    // JMAP Calendars §4 permits removing a membership independently. An
    // event edit (including an edit during a move) needs every calendar.
    let mut required = HashSet::from([id]);
    if patch.is_some_and(|p| p.keys().any(|key| key != "calendarIds")) {
        required.extend(members.keys().map(String::as_str));
    }
    if let Some(ids) = patch.and_then(|p| p.get("calendarIds")) {
        let next = ids.as_object().context("Invalid calendar move")?;
        required.extend(next.keys().filter(|key| !members.contains_key(*key)).map(String::as_str));
    }
    let page = api.call("Calendar/get", json!({})).await?;
    let mut rights = Vec::new();
    for cal in array(&page, "list")? {
        if required.remove(field(cal, "id")?) {
            rights.push(effective(api.read_only(), cal, None));
        }
    }
    ensure!(required.is_empty(), "Access to an event calendar was lost. Sync and reopen it.");
    let mut identities = HashSet::new();
    if rights
        .iter()
        .any(|r| !allows(r, event, patch, &identities) && (r.write_own == Some(true) || r.rsvp == Some(true)))
        && event["participants"].is_object()
    {
        let page =
            api.call("ParticipantIdentity/get", json!({})).await.context("Unable to verify your calendar identity")?;
        identities.extend(array(&page, "list")?.iter().filter_map(address));
    }
    ensure!(
        rights.iter().all(|r| allows(r, event, patch, &identities)),
        "This event is read only for that change. Check your permissions in each calendar."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_private_and_rsvp_are_independent() {
        let event = json!({"participants":{
            "one":{"calendarAddress":"MAILTO:%6de@example.test","isOwner":true},
            "two":{"calendarAddress":"mailto:guest@example.test"}
        }});
        let owner = HashSet::from(["mailto:me@example.test".to_owned()]);
        let guest = HashSet::from(["mailto:guest@example.test".to_owned()]);
        let mut r = Rights { read: Some(true), write_own: Some(true), ..Default::default() };
        assert!(allows(&r, &event, None, &owner));
        assert!(!allows(&r, &event, None, &guest));
        assert!(allows(&r, &json!({}), None, &guest));
        let ok = |r: &Rights, key: &str| allows(r, &event, json!({(key):true}).as_object(), &guest);
        assert!(!ok(&r, "title"));
        assert!(!ok(&r, "alerts"));
        r.private = Some(true);
        assert!(ok(&r, "recurrenceOverrides/2026-12-01T09:00:00/alerts/one"));
        assert!(!ok(&r, "calendarIds"));
        assert!(!ok(&r, "participants/two/participationStatus"));
        r.rsvp = Some(true);
        assert!(ok(&r, "participants/two/participationStatus"));
        assert!(!ok(&r, "participants/one/participationStatus"));
        assert!(!ok(&r, "participants/two/isOwner"));
        r.read = Some(false);
        r.free_busy = Some(true);
        assert!(!allows(&r, &event, None, &owner));
        assert!(!ok(&r, "alerts"));
    }
}
