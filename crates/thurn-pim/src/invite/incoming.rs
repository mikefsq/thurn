use super::*;

/// Resolve the stored occurrence, including an exception moved from its original slot.
/// Never populate the editor from the email itself.
pub fn saved_occurrence(inv: &Invite, object: &Object, tz: Tz) -> Option<calendar::Occurrence> {
    if inv.ical.children_named("VEVENT").any(|e| e.get("RECURRENCE-ID").is_none()) {
        return calendar::series_master(object, &inv.uid, tz);
    }
    let key = instance_of(inv.ical.children_named("VEVENT").next()?)?;
    let time = object.ical.children_named("VEVENT")
        .find(|e| e.text("UID") == inv.uid && instance_of(e) == Some(key))
        .and_then(|e| e.get("DTSTART")).and_then(calendar::when_of).unwrap_or(key);
    let at = tz.display(Timestamp::from_second(time).ok()?);
    let pad = SignedDuration::from_hours(48);
    calendar::occurrences(std::slice::from_ref(object), at.checked_sub(pad)?, at.checked_add(pad)?)
        .into_iter().find(|o| o.uid == inv.uid && o.instance == Some(key))
}

/// Keep explicit updates available for newer revisions from the confirmed organizer on
/// user-managed calendars.
pub fn can_update(cfg: &Config, inv: &Invite, cal: &Calendar, object: &Object) -> bool {
    newer_revision(inv, cal, object) && organizer_confirmed(cfg, inv, object).is_ok()
}

/// Why a newer revision of a saved event cannot be applied from this message.
pub fn update_refused(cfg: &Config, inv: &Invite, cal: &Calendar, object: &Object) -> Option<String> {
    newer_revision(inv, cal, object).then(|| organizer_confirmed(cfg, inv, object).err()).flatten().map(|e| format!("{e:#}"))
}

fn newer_revision(inv: &Invite, cal: &Calendar, object: &Object) -> bool {
    cal.can_edit() && !crate::graph_calendar::is_graph(cal) && current_revision(inv, object, true).unwrap_or(false)
}

/// Only the organizer's own, server-confirmed message may change a saved event.
fn organizer_confirmed(cfg: &Config, inv: &Invite, object: &Object) -> Result<()> {
    inv.evidence().and_then(|(_, source)| agreement(cfg, object, inv, source))
        .context("Only the organizer's confirmed message can change a saved event")
}

/// Whether saving the invitation over the stored event leaves the organizer's details as they
/// are, so that answering an invitation already added needs no further proof of its sender.
pub(super) fn leaves_details(inv: &Invite, object: &Object, only_times: bool) -> bool {
    // A changed time, recurrence or status always counts, in either direction.
    const EXACT: [&str; 8] = ["DTSTART", "DTEND", "DURATION", "RRULE", "RDATE", "EXDATE", "EXRULE", "STATUS"];
    let details = |e: &Component| -> std::collections::BTreeSet<(String, String, String)> {
        e.props.iter().filter(|p| !matches!(p.name.as_str(), "DTSTAMP" | "LAST-MODIFIED" | "CREATED") && !p.name.starts_with("X-THURN-"))
            .map(|p| match p.name.as_str() {
                "ATTENDEE" | "ORGANIZER" => (p.name.clone(), Person::of(p).email.to_lowercase(), String::new()),
                _ => (p.name.clone(), p.value.clone(), Component::param(p, "TZID").unwrap_or_default().to_owned()),
            }).collect()
    };
    let stored: Vec<_> = object.ical.children_named("VEVENT").filter(|e| e.text("UID") == inv.uid).collect();
    let incoming: Vec<_> = inv.ical.children_named("VEVENT").collect();
    incoming.iter().all(|e| stored.iter().find(|s| instance_of(s) == instance_of(e)).is_some_and(|s| {
        let (new, old) = (details(e), details(s));
        let exact = |set: &std::collections::BTreeSet<(String, String, String)>| set.iter().filter(|d| EXACT.contains(&d.0.as_str())).cloned().collect::<Vec<_>>();
        new.is_subset(&old) && exact(&new) == exact(&old)
    })) && (only_times || stored.iter().all(|s| incoming.iter().any(|e| instance_of(e) == instance_of(s))))
}

pub(super) fn selected_event(cfg: &Config, store: &Store, inv: &Invite, calendar: i64) -> Result<(Object, Calendar)> {
    let cal = calendar::visible_calendars(store, cfg)?.into_iter().find(|c| c.id == calendar && eligible(cfg, c, &inv.receiving_account))
        .context("Select a writable calendar associated with the receiving account")?;
    let mut events = copies(store, &cal, &inv.uid)?;
    let event = events.pop().context("Event not found in the selected calendar")?;
    anyhow::ensure!(events.is_empty(), "Multiple objects in this calendar have the same UID");
    validate_events(inv, &event)?;
    Ok((event, cal))
}

pub(super) fn validate_events(inv: &Invite, object: &Object) -> Result<()> {
    anyhow::ensure!(!inv.uid.is_empty() && (inv.method == "REPLY" || object.ical.children_named("VEVENT").all(|e| e.text("UID") == inv.uid)),
        "Calendar object contains multiple event UIDs");
    for ev in inv.ical.children_named("VEVENT") {
        anyhow::ensure!(ev.text("UID") == inv.uid && (ev.get("RECURRENCE-ID").is_none() || instance_of(ev).is_some()),
            "Invalid invitation UID or recurrence ID");
    }
    Ok(())
}

pub(crate) fn advance_sequence(ev: &mut Component) -> Result<()> {
    let next = sequence(ev)?.checked_add(1).context("Event sequence is out of range")?;
    ev.set_raw("SEQUENCE", &[], &next.to_string());
    Ok(())
}

pub(super) fn sequence(ev: &Component) -> Result<u32> {
    ev.get("SEQUENCE").map_or(Ok(0), |p| p.value.trim().parse().context("Invalid event sequence"))
}

/// Use RECURRENCE-ID to identify a detached instance.
pub(super) fn instance_of(ev: &Component) -> Option<i64> {
    ev.get("RECURRENCE-ID").and_then(calendar::when).map(calendar::key)
}

/// Set the recipient's participation status and clear RSVP on each event component.
pub(super) fn set_partstat(root: &mut Component, me: &str, partstat: &str) {
    set_partstat_where(root, me, partstat, |_| true)
}

/// Update attendee status only on components selected by the predicate.
pub(super) fn set_partstat_where(root: &mut Component, me: &str, partstat: &str, which: impl Fn(&Component) -> bool) {
    for ev in root.children.iter_mut().filter(|c| c.name == "VEVENT" && which(c)) {
        set_answer(ev, me, partstat);
    }
}

pub(super) fn set_answer(ev: &mut Component, me: &str, partstat: &str) {
    for p in ev.props.iter_mut().filter(|p| p.name == "ATTENDEE" && Person::of(p).email.eq_ignore_ascii_case(me)) {
        p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("PARTSTAT") && !k.eq_ignore_ascii_case("RSVP"));
        p.params.push(("PARTSTAT".into(), partstat.into()));
    }
}

/// Store the invitation with its receiving identity. A supplied participation status also sends
/// the organizer a reply from that identity.
#[allow(clippy::too_many_arguments)]
pub async fn accept_into(cfg: &Config, paths: &Paths, inv: &Invite, mail_account: &str, me: &Addr, target: &Calendar, partstat: Option<&str>, comment: &str) -> Result<String> {
    accept_into_as(cfg, paths, inv, mail_account, me, target, partstat, comment, Save::Manual).await
}

/// Recheck the displayed action against the latest calendar state before writing.
pub async fn save_from_preview(cfg: &Config, paths: &Paths, inv: &Invite, mail_account: &str, me: &Addr, target: &Calendar, saved: Option<i64>) -> Result<String> {
    accept_into_as(cfg, paths, inv, mail_account, me, target, None, "", Save::Preview(saved)).await
}

#[derive(Clone, Copy)]
pub(super) enum Save<'a> {
    Manual,
    Preview(Option<i64>),
    Automatic(&'a str, &'a Object),
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn accept_into_as(cfg: &Config, paths: &Paths, inv: &Invite, mail_account: &str, me: &Addr, target: &Calendar, partstat: Option<&str>, comment: &str, save: Save<'_>) -> Result<String> {
    let mut root = inv.ical.clone();
    root.remove("METHOD");
    for ev in root.children.iter_mut().filter(|c| c.name == "VEVENT") {
        ev.set_raw(X_ACCOUNT, &[], &thurn_ical::vcard::escape(mail_account));
        ev.set_raw(X_FROM, &[], &format!("mailto:{}", me.email));
    }
    if let Some(ps) = partstat {
        set_partstat(&mut root, &me.email, ps);
    }
    let store = Store::open(paths)?;
    // A RECURRENCE-ID update replaces only its matching instance.
    let only_times = root.children_named("VEVENT").all(|e| e.get("RECURRENCE-ID").is_some());
    let current = calendar::visible_calendars(&store, cfg)?.into_iter().find(|c| c.id == target.id && c.url == target.url && eligible(cfg, c, &inv.receiving_account))
        .context("Select a writable calendar associated with the receiving account")?;
    let target = &current;
    let matches = existing(cfg, &store, &inv.receiving_account, &inv.uid)?;
    let mut in_calendar = matches.iter().filter(|(_, c)| c.id == target.id);
    let matched = in_calendar.next().cloned();
    anyhow::ensure!(in_calendar.next().is_none(), "Multiple events share this UID in the selected calendar");
    if partstat.is_some() {
        anyhow::ensure!(matched.is_some(), "Add this invitation to the calendar before answering");
        anyhow::ensure!(inv.attendees.iter().any(|p| p.email.eq_ignore_ascii_case(&me.email))
            && cfg.account(mail_account)?.is_me(&me.email), "No matching invited mail identity");
    }
    if let Save::Preview(expected) = save {
        anyhow::ensure!(expected == matched.as_ref().map(|(o, _)| o.id)
            && matched.as_ref().is_none_or(|(o, c)| newer_revision(inv, c, o)),
            "This calendar changed. Check the invitation again.");
    }
    if let (Save::Manual | Save::Preview(_), Some((object, _))) = (save, &matched) && !leaves_details(inv, object, only_times) {
        organizer_confirmed(cfg, inv, object)?;
    }
    if let Save::Automatic(_, verified) = save {
        anyhow::ensure!(matches.len() == 1 && matched.as_ref().is_some_and(|(o, _)| o == verified),
            "The event changed during auto-apply. Retry after sync.");
    }
    if let Some((object, _)) = &matched {
        anyhow::ensure!(!(crate::graph_calendar::is_graph(target) && crate::graph_calendar::exchange_meeting(object)),
            "This meeting is already managed by Microsoft 365. Open the calendar event to respond.");
        if let Some(original) = object.ical.children_named("VEVENT").find_map(|e| e.get("ORGANIZER")).map(Person::of) {
            anyhow::ensure!(root.children_named("VEVENT").filter_map(|e| e.get("ORGANIZER")).map(Person::of)
                .all(|p| p.email.eq_ignore_ascii_case(&original.email)), "The organizer differs from the saved invitation");
        }
        validate_events(inv, object)?;
        anyhow::ensure!(current_revision(inv, object, false)?, "This invitation is older than the stored event");
        keep_personal(object, &mut root, &inv.uid, &me.email, partstat.is_none())?;
    } else {
        anyhow::ensure!(!inv.uid.is_empty() && root.children_named("VEVENT").all(|e| e.text("UID") == inv.uid), "Invalid invitation UID");
    }
    let what = match matched {
        Some((o, c)) if only_times => {
            let mut merged = o.ical.clone();
            for ex in root.children.iter().filter(|e| e.name == "VEVENT") {
                let k = instance_of(ex);
                merged.children.retain(|e| !(e.name == "VEVENT" && e.text("UID") == inv.uid && instance_of(e).is_some() && instance_of(e) == k));
                merged.children.push(ex.clone());
            }
            calendar::put_back(&cfg.pim_account(&c.account)?, paths, &c, &o, merged).await?;
            format!("that time updated in {}", c.name)
        }
        // Apply updates to the calendar that already owns the event.
        Some((o, c)) => {
            let acct = &cfg.pim_account(&c.account)?;
            calendar::put_back(acct, paths, &c, &o, root.clone()).await?;
            format!("updated in {}", c.name)
        }
        None => {
            if !target.can_add() {
                bail!("{} is read only", target.name);
            }
            let acct = &cfg.pim_account(&target.account)?;
            if calendar::insert_invitation(acct, paths, target, &mut root, &inv.uid).await?.is_none() {
                return Ok(format!("Already in {}. Open the event to respond.", target.name));
            }
            format!("added to {}", target.name)
        }
    };
    // A response recorded on another device can differ from the last response sent here.
    for ev in root.children_named("VEVENT") {
        if let Some(ps) = my_partstat(ev, &me.email) {
            store.set_answered(&inv.uid, instance_of(ev).unwrap_or(0), &me.email, &ps)?;
        }
    }
    log_applied(paths, inv, mail_account, match save { Save::Automatic(file, _) => Some(file), _ => None }, &what);
    if let Some(ps) = partstat {
        let which = inv.ical.master_or_first().and_then(instance_of);
        reply(cfg, paths, mail_account, me, &inv.ical, ps, which, comment).await?;
        return Ok(format!("{what}; {} sent from {}", answer_word(ps).to_lowercase(), me.email));
    }
    Ok(what)
}

/// Compare an exception with its original slot, excluding personal changes.
/// An organizer's moved or otherwise superseded exception must not reappear.
fn organizer_fields(mut ev: Component, me: &str) -> Component {
    ev.children.retain(|c| c.name != "VALARM");
    ev.props.retain(|p| !p.name.starts_with("X-THURN-"));
    for p in &mut ev.props {
        if p.name == "ATTENDEE" && Person::of(p).email.eq_ignore_ascii_case(me) {
            p.params.retain(|(name, _)| !name.eq_ignore_ascii_case("PARTSTAT") && !name.eq_ignore_ascii_case("RSVP"));
        }
    }
    ev.props.sort_by(|a, b| a.name.cmp(&b.name).then(a.value.cmp(&b.value)));
    ev
}

pub(super) fn keep_personal(old: &Object, new: &mut Component, uid: &str, me: &str, keep_answer: bool) -> Result<()> {
    let stored = |k| old.ical.children_named("VEVENT").find(|e| e.text("UID") == uid && instance_of(e) == k);
    let master = stored(None);
    // Rebuild personal exceptions against the new master so they also get
    // its new location, title and duration. Never restore an excluded slot.
    if let Some(m) = master && let Some(next) = calendar::master_mut(new, uid).cloned()
        && (next.get("RRULE").is_some() || next.get("RDATE").is_some())
    {
        let mut series = Object { ical: Component::new("VCALENDAR"), ..old.clone() };
        series.ical.children.push(next.clone());
        for ex in old.ical.children_named("VEVENT").filter(|e| e.text("UID") == uid) {
            let Some(k) = instance_of(ex) else { continue };
            if new.children_named("VEVENT").any(|e| instance_of(e) == Some(k)) { continue; }
            let (_, len) = calendar::span(m).context("Invalid original series")?;
            if organizer_fields(ex.clone(), me) != organizer_fields(one_time(m, k, len)?, me) { continue; }
            let at = Tz::UTC.display(Timestamp::from_second(k)?);
            let end = at.checked_add(SignedDuration::from_secs(1)).context("Invalid occurrence time")?;
            if calendar::occurrences(std::slice::from_ref(&series), at, end).iter().any(|e| e.instance == Some(k)) {
                let (_, len) = calendar::span(&next).context("Invalid updated series")?;
                new.children.push(one_time(&next, k, len)?);
            }
        }
    }
    for ev in new.children.iter_mut().filter(|e| e.name == "VEVENT" && e.text("UID") == uid) {
        let before = stored(instance_of(ev));
        if let Some(personal) = before.or(master) {
            ev.children.retain(|c| c.name != "VALARM");
            ev.children.extend(personal.children_named("VALARM").cloned());
        }
        let Some(before) = before.filter(|_| keep_answer) else { continue };
        let same = |n: &str| before.get(n) == ev.get(n);
        if same("DTSTART") && same("DTEND") && same("DURATION")
            && let Some(ps) = my_partstat(before, me).filter(|ps| ps != "NEEDS-ACTION")
        {
            set_answer(ev, me, &ps);
        }
    }
    Ok(())
}

/// Recheck both the message and the selected event after any delay in the reader.
pub async fn apply_change(cfg: &Config, paths: &Paths, inv: &Invite, calendar: i64, preview: Option<&Object>) -> Result<String> {
    let (row, previous) = inv.evidence()?;
    let store = Store::open(paths)?;
    let source = inv.verify_selected(cfg, &store, *row).map_err(|e| anyhow::anyhow!("{e}"))?;
    anyhow::ensure!(&source == previous, "The sender changed");
    let (o, c) = selected_event(cfg, &store, inv, calendar)?;
    anyhow::ensure!(preview.is_none_or(|old| old == &o), "This calendar changed. Check the invitation again.");
    inv.check_change(cfg, &o)?;
    anyhow::ensure!(selected_event(cfg, &store, inv, calendar)?.0 == o, "This calendar changed. Check the invitation again.");
    drop(store);
    let done = if inv.method == "REPLY" {
        apply_reply_as(cfg, paths, inv, &source.sender, &o, &c).await?
    } else {
        apply_cancel_as(cfg, paths, inv, &o, &c).await?
    };
    log_applied(paths, inv, &c.account, None, &done);
    Ok(done)
}

pub(super) async fn apply_reply_as(cfg: &Config, paths: &Paths, inv: &Invite, sender: &str, o: &Object, c: &Calendar) -> Result<String> {
    let (root, changed) = reply_update(o, inv, sender)?;
    if root != o.ical {
        let acct = cfg.pim_account(&c.account)?;
        if crate::graph_calendar::is_graph(c) {
            crate::graph_calendar::store_reply(&acct, paths, o, &root).await?;
        } else {
            calendar::put_back(&acct, paths, c, o, root).await?;
        }
    }
    Ok(changed.join(", "))
}

pub(crate) fn reply_update(o: &Object, inv: &Invite, sender: &str) -> Result<(Component, Vec<String>)> {
    validate_events(inv, o)?;
    let mut root = o.ical.clone();
    let mut changed = Vec::new();
    for reply in inv.ical.children_named("VEVENT") {
        anyhow::ensure!(reply.text("UID") == inv.uid, "Reply contains multiple event UIDs");
        let mut people = reply.all("ATTENDEE").map(Person::of).filter(|p| p.email.eq_ignore_ascii_case(sender));
        let person = people.next().context("The reply has no attendee matching its sender")?;
        anyhow::ensure!(people.next().is_none(), "Duplicate attendee in reply");
        let key = match reply.get("RECURRENCE-ID") {
            None => None,
            Some(p) => {
                anyhow::ensure!(Component::param(p, "RANGE").is_none(), "A reply must identify a single occurrence");
                Some(calendar::when(p).map(calendar::key).context("Invalid reply recurrence ID")?)
            }
        };
        let index = root.children.iter().position(|e| e.name == "VEVENT" && e.text("UID") == inv.uid &&
            e.get("RECURRENCE-ID").is_some() == key.is_some() && instance_of(e) == key);
        let target = match index {
            Some(i) => &mut root.children[i],
            None => {
                let instance = key.context("The event has no series master")?;
                let at = Tz::UTC.display(Timestamp::from_second(instance).context("Invalid occurrence time")?);
                let end = at.checked_add(SignedDuration::from_secs(1)).context("Invalid occurrence time")?;
                anyhow::ensure!(calendar::occurrences(std::slice::from_ref(o), at, end).iter().any(|e|
                    e.uid == inv.uid && e.instance == Some(instance)), "The reply does not identify an occurrence in this series");
                let m = calendar::master_mut(&mut root, &inv.uid).context("The reply has no matching event")?;
                anyhow::ensure!(m.get("RRULE").is_some() || m.get("RDATE").is_some(), "The event does not repeat");
                let (_, length) = calendar::span(m).context("Invalid series start or end")?;
                let ex = one_time(m, instance, length)?;
                root.children.push(ex);
                root.children.last_mut().unwrap()
            }
        };
        anyhow::ensure!(sequence(reply)? == sequence(target)?, "The reply is for a different event revision");
        let attendee = target.props.iter_mut().find(|p| p.name == "ATTENDEE" && Person::of(p).email.eq_ignore_ascii_case(sender))
            .context("The sender is not invited to this occurrence")?;
        if Person::of(attendee).partstat != person.partstat {
            attendee.params.retain(|(k, _)| !k.eq_ignore_ascii_case("PARTSTAT"));
            attendee.params.push(("PARTSTAT".into(), person.partstat.clone()));
        }
        changed.push(format!("{} {}", person.name.as_deref().unwrap_or(&person.email), person.status()));
    }
    Ok((root, changed))
}

pub(super) async fn apply_cancel_as(cfg: &Config, paths: &Paths, inv: &Invite, o: &Object, c: &Calendar) -> Result<String> {
    // A cancellation with recurrence IDs removes only those instances.
    let times: Vec<i64> = inv.ical.children_named("VEVENT").filter_map(instance_of).collect();
    if !times.is_empty() && inv.ical.children_named("VEVENT").all(|e| e.get("RECURRENCE-ID").is_some()) {
        let mut root = o.ical.clone();
        let m = calendar::master_mut(&mut root, &inv.uid).context("no series to take that time from")?;
        let mut exdates = vec![];
        for k in &times {
            exdates.push(calendar::instance_prop("EXDATE", m, *k)?);
        }
        for p in exdates { if !m.props.contains(&p) { m.props.push(p); } }
        root.children.retain(|e| !(e.name == "VEVENT" && instance_of(e).is_some_and(|k| times.contains(&k))));
        calendar::put_back(&cfg.pim_account(&c.account)?, paths, c, o, root).await?;
        return Ok(format!("{} removed from {}", if times.len() == 1 { "that time" } else { "those times" }, c.name));
    }
    calendar::delete(&cfg.pim_account(&c.account)?, paths, c, o).await?;
    Ok(format!("removed from {}", c.name))
}

/// Compare each component with its stored occurrence, or with the master for a new exception.
pub(crate) fn current_revision(inv: &Invite, object: &Object, require_newer: bool) -> Result<bool> {
    validate_events(inv, object)?;
    let events: Vec<_> = object.ical.children_named("VEVENT").filter(|e| e.text("UID") == inv.uid).collect();
    let mut newer = false;
    for incoming in inv.ical.children_named("VEVENT") {
        let key = instance_of(incoming);
        let previous = events.iter().find(|e| instance_of(e) == key).or_else(|| events.iter().find(|e| e.get("RECURRENCE-ID").is_none()));
        let seq = sequence(incoming)?;
        if let Some(ev) = previous {
            let prior = sequence(ev)?;
            if seq < prior { return Ok(false); }
            newer |= seq > prior;
        } else { newer = true; }
        // Replacing or cancelling the series also affects stored exceptions.
        if key.is_none() {
            for ev in &events {
                if let Some(k) = instance_of(ev) && !inv.ical.children_named("VEVENT").any(|e| instance_of(e) == Some(k))
                    && sequence(ev)? > seq { return Ok(false); }
            }
        }
    }
    Ok(!require_newer || newer)
}
