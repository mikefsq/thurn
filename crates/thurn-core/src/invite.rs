//! Handle iTIP messages over email using the original recipient identity for replies. Outgoing
//! meetings retain their chosen account and sender in X-THURN headers. Auto-apply updates existing
//! events without sending mail.

use crate::Paths;
use crate::calendar::{self, Calendar, Object, Tz};
use crate::calendar_activity::{self as activity, Record};
use crate::compose::{Addr, Built};
use crate::config::Config;
use mail_parser::MimeHeaders;
use crate::store::{Store, InviteSource};
use anyhow::{Context, Result, bail};
use jiff::{SignedDuration, Timestamp};
use crate::calendar::CalendarTime;
use thurn_dav::ical::Component;
use thurn_dav::vcard::Prop;
use mail_builder::headers::address::Address as MbAddress;
use mail_builder::headers::content_type::ContentType;
use mail_builder::headers::date::Date;
use mail_builder::mime::MimePart;

/// Private event properties identifying the sending account and address.
pub const X_ACCOUNT: &str = "X-THURN-ACCOUNT";
pub const X_FROM: &str = "X-THURN-FROM";

#[derive(Clone, Debug, PartialEq)]
pub struct Person {
    pub email: String,
    pub name: Option<String>,
    /// NEEDS-ACTION, ACCEPTED, TENTATIVE, DECLINED, DELEGATED
    pub partstat: String,
}

impl Person {
    pub(crate) fn of(p: &Prop) -> Person {
        let value = p.value.trim();
        let email = value.split_once(':').filter(|(scheme, _)| scheme.eq_ignore_ascii_case("mailto")).map_or(value, |(_, address)| address);
        Person {
            email: email.to_owned(),
            // Outlook can repeat the address in the display-name field.
            name: Component::param(p, "CN").filter(|n| !n.contains('@')).map(str::to_string),
            partstat: Component::param(p, "PARTSTAT").unwrap_or("NEEDS-ACTION").to_ascii_uppercase(),
        }
    }
    pub fn addr(&self) -> Addr {
        Addr { name: self.name.clone(), email: self.email.clone() }
    }
    /// Display labels for attendee response states.
    pub fn status(&self) -> &'static str {
        match self.partstat.as_str() {
            "ACCEPTED" => "accepted",
            "TENTATIVE" => "maybe",
            "DECLINED" => "declined",
            "DELEGATED" => "delegated",
            _ => "no answer yet",
        }
    }
}

/// Busy time from a free/busy answer (UTC). `kind`: BUSY,
/// BUSY-TENTATIVE or BUSY-UNAVAILABLE.
#[derive(Clone, Debug, PartialEq)]
pub struct Busy {
    pub start: Timestamp,
    pub end: Timestamp,
    pub kind: String,
}

#[derive(Clone, Debug)]
pub struct Invite {
    // Only complete calendar parts in stored mail can authorize a change.
    part: Option<InviteSource>,
    checked: Option<Result<(i64, Source), String>>,
    pub receiving_account: String,
    pub sender: Option<String>,
    /// REQUEST, REPLY, CANCEL, PUBLISH, …
    pub method: String,
    pub uid: String,
    pub sequence: i64,
    pub summary: String,
    pub location: String,
    pub start: Option<CalendarTime>,
    pub end: Option<CalendarTime>,
    pub all_day: bool,
    pub recurring: bool,
    pub organizer: Option<Person>,
    pub attendees: Vec<Person>,
    pub ical: Component,
}

/// The reader may display closed event records from an incomplete attachment.
#[derive(Clone)]
pub enum InvitationPreview {
    Complete(Invite),
    Incomplete(Invite),
}

pub fn find(raw: &[u8], receiving_account: &str) -> Option<Invite> {
    match find_calendar_part(raw, receiving_account, false)? {
        InvitationPreview::Complete(inv) => Some(inv),
        InvitationPreview::Incomplete(_) => None,
    }
}

pub fn preview(raw: &[u8], receiving_account: &str) -> Option<InvitationPreview> {
    find_calendar_part(raw, receiving_account, true)
}

fn find_calendar_part(raw: &[u8], receiving_account: &str, allow_preview: bool) -> Option<InvitationPreview> {
    let mime = crate::attachments::PreviewMime::for_index(raw);
    let msg = mail_parser::MessageParser::default().parse(mime.raw())?;
    parsed_calendar_part(&msg, receiving_account, allow_preview)
}

pub fn parsed_calendar_part(msg: &mail_parser::Message, receiving_account: &str, allow_preview: bool) -> Option<InvitationPreview> {
    let identify = |mut inv: Invite| {
        inv.sender = crate::checks::message_sender(msg);
        inv.receiving_account = receiving_account.to_owned();
        inv
    };
    let mut incomplete = None;
    for (index, part) in msg.parts.iter().enumerate() {
        let is_cal = part.is_content_type("text", "calendar")
            || part.is_content_type("application", "ics")
            || part.attachment_name().is_some_and(|n| n.to_ascii_lowercase().ends_with(".ics"));
        if !is_cal {
            continue;
        }
        let text = String::from_utf8_lossy(part.contents());
        if let Some(mut inv) = parse(&text) {
            if matches!(inv.method.as_str(), "REPLY" | "CANCEL") {
                inv.part = msg.message_id().map(|mid| InviteSource {
                    account: receiving_account.to_owned(), message_id: mid.into(),
                    part: index, sha256: crate::store::digest(part.contents()),
                });
            }
            return Some(InvitationPreview::Complete(identify(inv)));
        }
        if allow_preview && incomplete.is_none() {
            // Only supply the missing outer terminator. An open event or alarm
            // still leaves an unclosed component and cannot produce a preview.
            let text = text.trim_end_matches(['\r', '\n']);
            if text.lines().last().is_some_and(|line| line.eq_ignore_ascii_case("END:VEVENT"))
                && let Some(inv) = parse(&format!("{text}\r\nEND:VCALENDAR\r\n"))
                && inv.ical.name == "VCALENDAR"
            {
                incomplete = Some(InvitationPreview::Incomplete(identify(inv)));
            }
        }
    }
    incomplete
}

/// Reads an iCalendar text as an invitation (its first event).
pub fn parse(text: &str) -> Option<Invite> {
    let root = calendar::parse_ical(text)?;
    let ev = root.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none()).or_else(|| root.children_named("VEVENT").next())?;
    let obj = Object { graph: Default::default(), id: 0, calendar: 0, url: String::new(), etag: String::new(), ical: root.clone() };
    // Show the first occurrence in the reader's local time.
    let occ = ev.get("DTSTART").and_then(calendar::when).and_then(|w| {
        let start = calendar::in_tz(w, Tz::LOCAL);
        let from = start.checked_sub(SignedDuration::from_hours(24)).unwrap_or(start);
        let to = from.checked_add(SignedDuration::from_hours(24 * 366 * 5)).unwrap_or(Tz::LOCAL.display(Timestamp::MAX));
        calendar::occurrences(std::slice::from_ref(&obj), from, to).into_iter().find(|o| o.uid == ev.text("UID"))
    });
    Some(Invite {
        part: None, checked: None,
        receiving_account: String::new(),
        sender: None,
        method: root.text("METHOD").to_ascii_uppercase(),
        uid: ev.text("UID"),
        sequence: ev.text("SEQUENCE").parse().unwrap_or(0),
        summary: Some(ev.text("SUMMARY")).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "(no title)".into()),
        location: ev.text("LOCATION"),
        start: occ.as_ref().map(|o| o.start),
        end: occ.as_ref().map(|o| o.end),
        all_day: occ.as_ref().is_some_and(|o| o.all_day),
        recurring: ev.get("RRULE").is_some(),
        organizer: ev.get("ORGANIZER").map(Person::of),
        attendees: ev.all("ATTENDEE").map(Person::of).collect(),
        ical: root,
    })
}

/// Prefer a matching attendee in the receiving account, then use the delivery address to resolve
/// the recipient identity.
pub fn recipient(cfg: &Config, msg_account: &str, raw: &[u8], inv: &Invite) -> Result<(String, Addr)> {
    let home = cfg.account(msg_account)?;
    for acct in std::iter::once(home).filter(|a| a.mail_enabled).chain(cfg.mail_accounts().filter(|a| a.name != msg_account)) {
        if let Some(p) = inv.attendees.iter().find(|p| acct.is_me(&p.email)) {
            let name = acct.identity(&p.email).and_then(|i| i.name.clone());
            return Ok((acct.name.clone(), Addr { name, email: p.email.clone() }));
        }
    }
    let msg = mail_parser::MessageParser::default().parse(raw).context("cannot parse the message")?;
    crate::compose::choose_identity(cfg, msg_account, &crate::compose::delivered_to(&msg))
}

fn associated(cfg: &Config, cal: &Calendar, account: &str) -> bool {
    cfg.calendar_usable_for(account, &cal.account) && !cal.delegated && !cal.is_subscription() && cal.has_events()
}

/// A destination must belong to the receiving account or be associated with it.
pub fn eligible(cfg: &Config, cal: &Calendar, account: &str) -> bool {
    !cal.readonly && associated(cfg, cal, account)
}

fn copies(store: &Store, cal: &Calendar, uid: &str) -> Result<Vec<Object>> {
    if uid.is_empty() { return Ok(Vec::new()); }
    calendar::lookup(store, std::slice::from_ref(cal), calendar::Lookup::Uid(uid))
}

/// A saved invitation can be viewed even when its calendar isn't writable.
/// Never offer to add an event there or to an unrelated account.
pub fn destinations(cfg: &Config, store: &Store, account: &str, uid: &str) -> Result<Vec<(Calendar, Option<Object>)>> {
    let mut result = Vec::new();
    for cal in calendar::visible_calendars(store, cfg)?.into_iter().filter(|c| associated(cfg, c, account)) {
        let saved = copies(store, &cal, uid)?;
        if saved.is_empty() && !cal.readonly {
            result.push((cal, None));
        } else {
            result.extend(saved.into_iter().map(|o| (cal.clone(), Some(o))));
        }
    }
    Ok(result)
}

/// All writable, owned copies in the receiving account's calendars. Keep ambiguous matches visible to the caller.
pub fn existing(cfg: &Config, store: &Store, account: &str, uid: &str) -> Result<Vec<(Object, Calendar)>> {
    let mut found = Vec::new();
    for cal in calendar::visible_calendars(store, cfg)?.into_iter().filter(|c| eligible(cfg, c, account)) {
        found.extend(copies(store, &cal, uid)?.into_iter().map(|o| (o, cal.clone())));
    }
    Ok(found)
}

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

/// Keep explicit updates available for newer revisions on user-managed calendars.
pub fn can_update(inv: &Invite, cal: &Calendar, object: &Object) -> bool {
    !cal.readonly && !crate::graph_calendar::is_graph(cal) && current_revision(inv, object, true).unwrap_or(false)
}

fn selected_event(cfg: &Config, store: &Store, inv: &Invite, calendar: i64) -> Result<(Object, Calendar)> {
    let cal = calendar::visible_calendars(store, cfg)?.into_iter().find(|c| c.id == calendar && eligible(cfg, c, &inv.receiving_account))
        .context("Select a writable calendar associated with the receiving account")?;
    let mut events = copies(store, &cal, &inv.uid)?;
    let event = events.pop().context("Event not found in the selected calendar")?;
    anyhow::ensure!(events.is_empty(), "Multiple objects in this calendar have the same UID");
    validate_events(inv, &event)?;
    Ok((event, cal))
}

fn validate_events(inv: &Invite, object: &Object) -> Result<()> {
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

fn sequence(ev: &Component) -> Result<u32> {
    ev.get("SEQUENCE").map_or(Ok(0), |p| p.value.trim().parse().context("Invalid event sequence"))
}

/// Use RECURRENCE-ID to identify a detached instance.
fn instance_of(ev: &Component) -> Option<i64> {
    ev.get("RECURRENCE-ID").and_then(calendar::when).map(calendar::key)
}

/// Set the recipient's participation status and clear RSVP on each event component.
fn set_partstat(root: &mut Component, me: &str, partstat: &str) {
    set_partstat_where(root, me, partstat, |_| true)
}

/// Update attendee status only on components selected by the predicate.
fn set_partstat_where(root: &mut Component, me: &str, partstat: &str, which: impl Fn(&Component) -> bool) {
    for ev in root.children.iter_mut().filter(|c| c.name == "VEVENT" && which(c)) {
        set_answer(ev, me, partstat);
    }
}

fn set_answer(ev: &mut Component, me: &str, partstat: &str) {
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
enum Save<'a> {
    Manual,
    Preview(Option<i64>),
    Automatic(&'a str, &'a Object),
}

#[allow(clippy::too_many_arguments)]
async fn accept_into_as(cfg: &Config, paths: &Paths, inv: &Invite, mail_account: &str, me: &Addr, target: &Calendar, partstat: Option<&str>, comment: &str, save: Save<'_>) -> Result<String> {
    let mut root = inv.ical.clone();
    root.remove("METHOD");
    for ev in root.children.iter_mut().filter(|c| c.name == "VEVENT") {
        ev.set_raw(X_ACCOUNT, &[], &thurn_dav::vcard::escape(mail_account));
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
            && matched.as_ref().is_none_or(|(o, c)| can_update(inv, c, o)),
            "This calendar changed. Check the invitation again.");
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
            if target.readonly {
                bail!("{} is read only", target.name);
            }
            calendar::no_scheduling(&mut root);
            let acct = &cfg.pim_account(&target.account)?;
            if target.is_local() {
                crate::store::local_pim::save_event(paths, target, None, &root)?;
            } else if acct.jmap_calendars() {
                crate::jmap_calendar::put(acct, paths, target, &root, None, None).await?;
            } else if crate::graph_calendar::is_graph(target) {
                if crate::graph_calendar::write_ical(acct, paths, target, &root, None).await?.is_none() {
                    // Refresh the invitation banner without recording an import or an RSVP.
                    return Ok(format!("Already in {}. Open the event to respond.", target.name));
                }
            } else {
                let c = calendar::client(acct, paths).await?;
                let url = c.new_url(thurn_dav::Kind::Calendars, &target.url, &inv.uid)?;
                let data = root.to_string();
                let etag = c.put(thurn_dav::Kind::Calendars, &url, &data, None).await?;
                calendar::store_after_put(&c, paths, target, &url, etag, &data).await?;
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
        let which = inv.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none()).or_else(|| inv.ical.children_named("VEVENT").next()).and_then(instance_of);
        reply(cfg, paths, mail_account, me, &inv.ical, ps, which, comment).await?;
        return Ok(format!("{what}; {} sent from {}", answer_word(ps).to_lowercase(), me.email));
    }
    Ok(what)
}

/// Your status in an event (None: you aren't in it).
pub(crate) fn my_partstat(ev: &Component, me: &str) -> Option<String> {
    ev.all("ATTENDEE").map(Person::of).find(|p| p.email.eq_ignore_ascii_case(me)).map(|p| p.partstat)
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

fn keep_personal(old: &Object, new: &mut Component, uid: &str, me: &str, keep_answer: bool) -> Result<()> {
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

/// Send the changed response to the organizer from the originally invited address.
pub async fn respond(cfg: &Config, paths: &Paths, o: &Object, cal: &Calendar, partstat: &str, response: Option<&str>) -> Result<String> {
    if crate::graph_calendar::is_graph(cal) && crate::graph_calendar::exchange_meeting(o) {
        crate::graph_calendar::respond(&cfg.pim_account(&cal.account)?, paths, o, None, partstat, response, None).await?;
        log_server(paths, &cal.account, "REPLY", o, None, "", format!("Your answer: {}{}", answer_word(partstat), response.map(said).unwrap_or_else(|| " (without response email)".into())));
        return Ok(format!("{} {} ({})", answer_word(partstat), if response.is_some() { "sent by Microsoft 365" } else { "recorded without response email" }, cal.account));
    }
    let ev = o.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none()).context("no event")?;
    let (account, me) = attendee_identity(cfg, ev, &cal.account).context("this event doesn't say which of your addresses it was sent to")?;
    let mut root = o.ical.clone();
    set_partstat(&mut root, &me.email, partstat);
    calendar::put_back(&cfg.pim_account(&cal.account)?, paths, cal, o, root.clone()).await?;
    let Some(comment) = response else {
        Store::open(paths)?.set_answered(&ev.text("UID"), 0, &me.email, partstat)?;
        return Ok(format!("{} recorded without response email", answer_word(partstat)));
    };
    reply(cfg, paths, &account, &me, &root, partstat, None, comment).await?;
    Ok(format!("{} sent from {}", answer_word(partstat), me.email))
}

/// Reply for the occurrence identified by its original start. Leave other instances untouched.
#[allow(clippy::too_many_arguments)]
pub async fn respond_one(cfg: &Config, paths: &Paths, o: &Object, cal: &Calendar, uid: &str, instance: i64, length: SignedDuration, partstat: &str, response: Option<&str>) -> Result<String> {
    if crate::graph_calendar::is_graph(cal) && crate::graph_calendar::exchange_meeting(o) {
        crate::graph_calendar::respond(&cfg.pim_account(&cal.account)?, paths, o, Some(instance), partstat, response, None).await?;
        log_server(paths, &cal.account, "REPLY", o, Some(instance), "", format!("Your answer (one time): {}{}", answer_word(partstat), response.map(said).unwrap_or_else(|| " (without response email)".into())));
        return Ok(format!("{} (this time) {} ({})", answer_word(partstat), if response.is_some() { "sent by Microsoft 365" } else { "recorded without response email" }, cal.account));
    }
    let master = o.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none() && e.text("UID") == uid).context("no event")?;
    let (account, me) = attendee_identity(cfg, master, &cal.account).context("this event doesn't say which of your addresses it was sent to")?;
    let mut root = o.ical.clone();
    let has = root.children.iter().any(|e| e.name == "VEVENT" && e.text("UID") == uid && instance_of(e) == Some(instance));
    if !has {
        let m = calendar::master_mut(&mut root, uid).context("no event")?.clone();
        root.children.push(one_time(&m, instance, length)?);
    }
    set_partstat_where(&mut root, &me.email, partstat, |e| e.text("UID") == uid && instance_of(e) == Some(instance));
    calendar::put_back(&cfg.pim_account(&cal.account)?, paths, cal, o, root.clone()).await?;
    let Some(comment) = response else {
        Store::open(paths)?.set_answered(uid, instance, &me.email, partstat)?;
        return Ok(format!("{} recorded without response email", answer_word(partstat)));
    };
    reply(cfg, paths, &account, &me, &root, partstat, Some(instance), comment).await?;
    Ok(format!("{} (this time) sent from {}", answer_word(partstat), me.email))
}

/// One time of a series on its own: a copy of the series for that time.
fn one_time(m: &Component, instance: i64, length: SignedDuration) -> Result<Component> {
    let mut ex = m.clone();
    for p in ["RRULE", "RDATE", "EXDATE", "RECURRENCE-ID", "DTSTART", "DTEND", "DURATION"] {
        ex.remove(p);
    }
    ex.props.push(calendar::instance_prop("RECURRENCE-ID", m, instance)?);
    let mut start = calendar::instance_prop("DTSTART", m, instance)?;
    start.name = "DTSTART".into();
    let end_time = instance.checked_add(length.as_secs()).context("event end is out of range")?;
    let mut end = calendar::instance_prop("DTEND", m, end_time)?;
    end.name = "DTEND".into();
    ex.props.push(start);
    ex.props.push(end);
    Ok(ex)
}

/// Prefer the stored sending identity. Otherwise match organizer or attendee addresses, starting
/// with the calendar's account.
pub fn identity_in(cfg: &Config, ev: &Component, account: &str) -> Option<(String, Addr)> {
    if ev.get(X_FROM).is_none()
        && let Ok(acct) = cfg.account(account)
        && acct.mail_enabled
        && let Some(p) = ev.all("ATTENDEE").map(Person::of).find(|p| acct.is_me(&p.email))
    {
        let name = acct.identity(&p.email).and_then(|i| i.name.clone());
        return Some((acct.name.clone(), Addr { name, email: p.email }));
    }
    identity_of(cfg, ev)
}

pub fn identity_of(cfg: &Config, ev: &Component) -> Option<(String, Addr)> {
    let from = ev.get(X_FROM).map(|p| Person::of(p).email);
    let account = Some(ev.text(X_ACCOUNT)).filter(|a| cfg.account(a).is_ok_and(|x| x.mail_enabled));
    if let (Some(a), Some(f)) = (&account, &from) {
        let name = cfg.account(a).ok()?.identity(f)?.name.clone();
        return Some((a.clone(), Addr { name, email: f.clone() }));
    }
    let mine = ev.get("ORGANIZER").into_iter().chain(ev.all("ATTENDEE")).map(Person::of);
    for p in mine {
        if let Some(acct) = cfg.mail_accounts().find(|a| a.is_me(&p.email)) {
            let name = acct.identity(&p.email).and_then(|i| i.name.clone());
            return Some((acct.name.clone(), Addr { name, email: p.email }));
        }
    }
    None
}

pub fn attendee_identity(cfg: &Config, ev: &Component, calendar_account: &str) -> Option<(String, Addr)> {
    let (account, me) = identity_in(cfg, ev, calendar_account)?;
    if ev.get(X_ACCOUNT).is_some() && ev.text(X_ACCOUNT) != account { return None; }
    if ev.get(X_FROM).is_some_and(|p| !Person::of(p).email.eq_ignore_ascii_case(&me.email)) { return None; }
    my_partstat(ev, &me.email)?;
    Some((account, me))
}

fn answer_word(partstat: &str) -> &'static str {
    match partstat {
        "ACCEPTED" => "Accepted",
        "TENTATIVE" => "Tentative",
        "DECLINED" => "Declined",
        "DELEGATED" => "Delegated",
        _ => "Answer",
    }
}

/// Strip private metadata and personal alarms before sending the event to other participants.
fn itip_event(ev: &Component) -> Component {
    let mut e = ev.clone();
    e.props.retain(|p| !p.name.starts_with("X-THURN-"));
    for p in e.props.iter_mut() {
        p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("SCHEDULE-AGENT") && !k.eq_ignore_ascii_case("SCHEDULE-STATUS"));
    }
    e.children.retain(|c| c.name != "VALARM");
    e
}

pub(crate) fn when_text(inv: &Invite) -> String {
    match (inv.start, inv.end) {
        (Some(s), Some(e)) if inv.all_day => {
            let last = e.date().yesterday().unwrap_or(s.date());
            if last > s.date() { format!("{} – {}", s.strftime("%a %-d %b %Y"), last.strftime("%a %-d %b %Y")) } else { s.strftime("%a %-d %b %Y (all day)").to_string() }
        }
        (Some(s), Some(e)) => format!("{} {}–{} ({})", s.strftime("%a %-d %b %Y"), s.strftime("%H:%M"), e.strftime("%H:%M"), s.strftime("%Z")),
        _ => String::new(),
    }
}

/// Sends your answer to the organizer (with a delegate's line, if you
/// passed it on), and remembers it.
#[allow(clippy::too_many_arguments)]
async fn reply(cfg: &Config, paths: &Paths, account: &str, me: &Addr, root: &Component, partstat: &str, instance: Option<i64>, comment: &str) -> Result<()> {
    let ev = match instance {
        Some(k) => root.children_named("VEVENT").find(|e| instance_of(e) == Some(k)),
        None => root.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none()),
    }
    .or_else(|| root.children_named("VEVENT").next())
    .context("no event")?;
    let organizer = ev
        .get("ORGANIZER")
        .or_else(|| root.children_named("VEVENT").find_map(|e| e.get("ORGANIZER")))
        .map(Person::of)
        .context("the invitation has no organizer to answer")?;
    let mut e = itip_event(ev);
    // Return only the respondent and any delegate in the reply.
    let mine = |p: &Prop| Person::of(p).email.eq_ignore_ascii_case(&me.email);
    let from_me = |p: &Prop| Component::param(p, "DELEGATED-FROM").is_some_and(|d| d.trim_matches('"').trim_start_matches("mailto:").eq_ignore_ascii_case(&me.email));
    e.props.retain(|p| p.name != "ATTENDEE" || mine(p) || from_me(p));
    if !e.props.iter().any(|p| p.name == "ATTENDEE" && mine(p)) {
        let mut p = Prop::new("ATTENDEE", &format!("mailto:{}", me.email));
        if let Some(n) = &me.name {
            p.params.push(("CN".into(), format!("\"{n}\"")));
        }
        e.props.push(p);
    }
    for p in e.props.iter_mut().filter(|p| p.name == "ATTENDEE" && Person::of(p).email.eq_ignore_ascii_case(&me.email)) {
        p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("PARTSTAT") && !k.eq_ignore_ascii_case("RSVP"));
        p.params.push(("PARTSTAT".into(), partstat.into()));
    }
    e.remove("COMMENT");
    if !comment.trim().is_empty() {
        e.set_text("COMMENT", comment.trim());
    }
    e.set_raw("DTSTAMP", &[], &Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string());
    let out = itip("REPLY", root, vec![e]);
    let inv = parse(&root.to_string()).context("bad event")?;
    let who = me.name.clone().unwrap_or_else(|| me.email.clone());
    let verb = match partstat {
        "ACCEPTED" => "has accepted",
        "TENTATIVE" => "might attend",
        "DECLINED" => "has declined",
        "DELEGATED" => "has passed on",
        _ => "has answered",
    };
    let text = format!("{who} {verb} this invitation:\n\n{}\n{}\n{}\n{}", inv.summary, when_text(&inv), inv.location, comment_text(comment));
    let subject = format!("{}: {}", answer_word(partstat), inv.summary);
    let built = build(cfg, account, me, &[organizer.addr()], &subject, &text, &out.to_string(), "REPLY")?;
    let detail = format!("Your answer: {}{}", answer_word(partstat), said(comment));
    send_logged(cfg, paths, account, &built, "REPLY", &inv, instance.unwrap_or(0), detail).await?;
    Store::open(paths)?.set_answered(&ev.text("UID"), instance.unwrap_or(0), &me.email, partstat)?;
    Ok(())
}

fn said(comment: &str) -> String {
    if comment.trim().is_empty() { String::new() } else { format!("\nComment: “{}”", comment.trim()) }
}

/// Sends calendar mail and writes it in the calendar record (sent, or
/// why it failed).
#[allow(clippy::too_many_arguments)]
async fn send_logged(cfg: &Config, paths: &Paths, account: &str, built: &Built, method: &str, inv: &Invite, instance: i64, detail: String) -> Result<()> {
    let r = crate::send::transmit_and_file(cfg.account(account)?, paths, built).await;
    let mut rec = Record::new("out", "sent", method);
    if let Err(e) = &r {
        rec.outcome = format!("failed: {e:#}");
    }
    rec.account = account.into();
    rec.uid = inv.uid.clone();
    rec.instance = instance;
    rec.summary = inv.summary.clone();
    rec.people = built.recipients.join(", ");
    rec.detail = detail;
    rec.message_id = built.message_id.clone();
    activity::record(paths, rec);
    r
}

/// Record a calendar message sent by Exchange.
fn log_server(paths: &Paths, account: &str, method: &str, o: &Object, instance: Option<i64>, people: &str, detail: String) {
    let inv = parse(&o.ical.to_string());
    let mut rec = Record::new("out", "sent by Microsoft 365", method);
    rec.account = account.into();
    rec.uid = inv.as_ref().map(|i| i.uid.clone()).unwrap_or_default();
    rec.instance = instance.unwrap_or(0);
    rec.summary = inv.as_ref().map(|i| i.summary.clone()).unwrap_or_default();
    rec.people = if people.is_empty() { inv.as_ref().and_then(|i| i.organizer.as_ref()).map(|p| p.email.clone()).unwrap_or_default() } else { people.into() };
    rec.detail = detail;
    activity::record(paths, rec);
}

/// Writes down calendar mail that arrived and was put into your calendar.
fn log_applied(paths: &Paths, inv: &Invite, account: &str, auto: Option<&str>, detail: &str) {
    let mut rec = Record::new("in", if auto.is_some() { "applied automatically" } else { "applied" }, &inv.method);
    rec.account = account.into();
    rec.uid = inv.uid.clone();
    rec.summary = inv.summary.clone();
    rec.people = activity::from_of(inv);
    rec.detail = detail.into();
    rec.file = auto.unwrap_or_default().into();
    activity::record(paths, rec);
}

fn comment_text(comment: &str) -> String {
    if comment.trim().is_empty() { String::new() } else { format!("\n{}\n", comment.trim()) }
}

/// An iTIP calendar: METHOD, the zones `root` uses, these events.
fn itip(method: &str, root: &Component, events: Vec<Component>) -> Component {
    let mut out = Component::new("VCALENDAR");
    out.set_raw("VERSION", &[], "2.0");
    out.set_raw("PRODID", &[], "-//thurn//calendar//EN");
    out.set_raw("METHOD", &[], method);
    out.children.extend(root.children_named("VTIMEZONE").cloned());
    debug_assert!(events.iter().all(|e| e.children_named("VALARM").next().is_none()));
    out.children.extend(events);
    out
}

/// Signing/encryption for mail from this identity (its settings).
fn security_of(cfg: &Config, account: &str, from: &Addr) -> Option<crate::crypto::Security> {
    cfg.account(account).ok()?.identity(&from.email).map(|i| i.security())
}

/// Include readable text and HTML alongside text/calendar. Apply the sending identity's security
/// policy.
fn build(cfg: &Config, account: &str, from: &Addr, to: &[Addr], subject: &str, text: &str, ics: &str, method: &str) -> Result<Built> {
    let domain = from.email.rsplit_once('@').map(|(_, d)| d).unwrap_or("localhost");
    let message_id = format!("{}@{domain}", crate::compose::random_hex(16)?);
    let cal = MimePart::new(ContentType::new("text/calendar").attribute("method", method.to_string()).attribute("charset", "utf-8"), ics.to_string());
    let html = MimePart::new(ContentType::new("text/html").attribute("charset", "utf-8"), html_of(text));
    let body = MimePart::new(ContentType::new("multipart/alternative"), vec![MimePart::new(ContentType::new("text/plain").attribute("charset", "utf-8"), text.to_string()), html, cal]);
    let message = crate::compose::message_builder(from, cfg.compose.user_agent())
        .to(MbAddress::new_list(to.iter().map(|a| MbAddress::new_address(a.name.clone(), a.email.clone())).collect()))
        .subject(subject.to_string())
        .message_id(message_id.clone())
        .date(Date::new(Timestamp::now().as_second()))
        .body(body)
        .write_to_vec()?;
    let recipients: Vec<String> = to.iter().map(|a| a.email.clone()).collect();
    let (mut message, mut sent_copy, mut security_note) = (message.clone(), message, None);
    if let Some(mut sec) = security_of(cfg, account, from) {
        sec.resolve(&recipients);
        if sec.sign || sec.encrypt {
            let (m, s, note) = crate::crypto::seal(&sec, &from.email, &recipients, false, &message, &sent_copy)?;
            (message, sent_copy, security_note) = (m, s, Some(note));
        }
    }
    Ok(Built { message_id, sent_copy, message, envelope_from: from.email.clone(), recipients, security_note })
}

/// The text as simple HTML: the first paragraph's lines as they are, the
/// event (the next paragraph) in bold for its title.
fn html_of(text: &str) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut out = String::from("<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body style=\"font-family:sans-serif\">");
    for (i, para) in text.split("\n\n").filter(|p| !p.trim().is_empty()).enumerate() {
        let mut lines = para.trim_end().lines().map(esc);
        out += "<p>";
        if i == 1 && let Some(first) = lines.next() {
            out += &format!("<b style=\"font-size:120%\">{first}</b><br>");
        }
        out += &lines.collect::<Vec<_>>().join("<br>");
        out += "</p>";
    }
    out + "</body></html>"
}

impl Invite {
    /// Called by the reader worker, never for an external file.
    pub fn check_message(&mut self, cfg: &Config, store: &Store, row: i64) {
        if matches!(self.method.as_str(), "CANCEL" | "REPLY") {
            self.checked = Some(self.verify_selected(cfg, store, row).map(|source| (row, source)).map_err(|e| e.to_string()));
        }
    }

    fn verify_selected(&self, cfg: &Config, store: &Store, row: i64) -> Result<Source, SourceError> {
        let src = self.part.as_ref().ok_or("Missing complete invitation or Message-ID")?;
        if src.account != self.receiving_account || store.account_of(row).map_err(retry)?.as_ref() != Some(&src.account) {
            return Err("The receiving account changed".into());
        }
        verify_message(cfg, store, src, Some((row, self)))
    }

    fn evidence(&self) -> Result<&(i64, Source)> {
        self.checked.as_ref().context("Open the original message in the receiving account")?
            .as_ref().map_err(|reason| anyhow::anyhow!("{reason}"))
    }

    pub fn check_change(&self, cfg: &Config, object: &Object) -> Result<()> {
        let (_, source) = self.evidence()?;
        agreement(cfg, object, self, source)?;
        match self.method.as_str() {
            "REPLY" => { reply_update(object, self, &source.sender)?; }
            "CANCEL" => anyhow::ensure!(current_revision(self, object, false)?, "This cancellation is older than the stored event"),
            _ => bail!("Expected a cancellation or reply"),
        }
        Ok(())
    }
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

async fn apply_reply_as(cfg: &Config, paths: &Paths, inv: &Invite, sender: &str, o: &Object, c: &Calendar) -> Result<String> {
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

async fn apply_cancel_as(cfg: &Config, paths: &Paths, inv: &Invite, o: &Object, c: &Calendar) -> Result<String> {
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

/// Sends invitations (REQUEST) or a cancellation (CANCEL) for one of your
/// events to `to` (all invitees if empty), from its identity.
pub async fn send_invitations(cfg: &Config, paths: &Paths, c: &Calendar, o: &Object, root: &Component, uid: &str, method: &str, to: &[String]) -> Result<String> {
    let ev = root.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none() && e.text("UID") == uid).context("No event")?;
    let (account, from) = identity_of(cfg, ev).context("Choose the organizer's sending identity")?;
    anyhow::ensure!(cfg.account(&account)?.is_me(&from.email) && ev.get("ORGANIZER").is_some_and(|p|
        Person::of(p).email.eq_ignore_ascii_case(&from.email)), "Only the organizer can send invitations or cancellations");
    // Exchange sends meeting mail on behalf of its calendar account.
    if crate::graph_calendar::is_graph(c) {
        let acct = cfg.pim_account(&c.account)?;
        if method == "CANCEL" {
            crate::graph_calendar::cancel(&acct, paths, o).await?;
            log_server(paths, &c.account, "CANCEL", o, None, "the invitees", "You canceled the event".into());
            return Ok(format!("cancellation sent by Microsoft 365 ({})", c.account));
        }
        let people: Vec<Addr> = ev.all("ATTENDEE").map(Person::of).filter(|p| !p.email.eq_ignore_ascii_case(&from.email)).map(|p| p.addr()).collect();
        crate::graph_calendar::write_event(&acct, paths, c, root, Some(o), Some(&people)).await?;
        log_server(paths, &c.account, "REQUEST", o, None, &people.iter().map(|a| a.email.as_str()).collect::<Vec<_>>().join(", "), "Invitations".into());
        return Ok(format!("invitations sent by Microsoft 365 ({}) to {}", c.account, people.iter().map(|a| a.email.as_str()).collect::<Vec<_>>().join(", ")));
    }
    let people: Vec<Person> = ev.all("ATTENDEE").map(Person::of).filter(|p| !p.email.eq_ignore_ascii_case(&from.email)).collect();
    let to: Vec<Addr> = if to.is_empty() {
        people.iter().map(Person::addr).collect()
    } else {
        to.iter().map(|t| people.iter().find(|p| p.email.eq_ignore_ascii_case(t)).map(Person::addr).unwrap_or(Addr { name: None, email: t.clone() })).collect()
    };
    if to.is_empty() {
        bail!("nobody is invited");
    }
    let mut out = itip(method, root, vec![]);
    for e in root.children_named("VEVENT").filter(|e| e.text("UID") == uid) {
        let mut e = itip_event(e);
        if method == "CANCEL" {
            e.set_raw("STATUS", &[], "CANCELLED");
            advance_sequence(&mut e)?;
        }
        e.set_raw("DTSTAMP", &[], &Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string());
        out.children.push(e);
    }
    let inv = parse(&out.to_string()).context("bad event")?;
    let who = from.name.clone().unwrap_or_else(|| from.email.clone());
    let (subject, line) = match method {
        "CANCEL" => (format!("Canceled: {}", inv.summary), format!("{who} has canceled this event:")),
        _ if inv.sequence > 0 => (format!("Updated invitation: {} @ {}", inv.summary, when_text(&inv)), format!("{who} has changed this event:")),
        _ => (format!("Invitation: {} @ {}", inv.summary, when_text(&inv)), format!("{who} invites you:")),
    };
    let desc = ev.text("DESCRIPTION");
    let guests = people.iter().map(|p| p.addr().to_string()).collect::<Vec<_>>().join("\n  ");
    let text = format!("{line}\n\n{}\n{}\n{}\n\n{desc}\n\nInvited:\n  {guests}\n", inv.summary, when_text(&inv), inv.location);
    let built = build(cfg, &account, &from, &to, &subject, &text, &out.to_string(), method)?;
    send_logged(cfg, paths, &account, &built, method, &inv, 0, format!("{line}\n{}", when_text(&inv))).await?;
    Ok(format!("{} sent to {} from {}", if method == "CANCEL" { "cancellation" } else { "invitation" }, to.iter().map(|a| a.email.as_str()).collect::<Vec<_>>().join(", "), from.email))
}

/// Sets who's invited to one of your events (and which of your addresses
/// it comes from), saves it, and optionally sends invitations.
#[allow(clippy::too_many_arguments)]
pub async fn organize(cfg: &Config, paths: &Paths, cal: &Calendar, o: &Object, uid: &str, account: &str, from: &Addr, invitees: &[Addr], send: bool) -> Result<Option<String>> {
    anyhow::ensure!(cfg.account(account)?.is_me(&from.email), "Choose a sending identity on this account");
    let mut root = o.ical.clone();
    for ev in root.children.iter_mut().filter(|e| e.name == "VEVENT" && e.text("UID") == uid) {
        let organizer = ev.get("ORGANIZER").map(Person::of);
        anyhow::ensure!(organizer.as_ref().is_none_or(|p| cfg.accounts.iter().any(|a| a.is_me(&p.email))), "Only the organizer can change invitees");
        let previous: Vec<_> = ev.all("ATTENDEE").map(Person::of).collect();
        set_people(ev, account, from, invitees);
        let already_invited = previous.iter().any(|p| organizer.as_ref().is_some_and(|org| !p.email.eq_ignore_ascii_case(&org.email)));
        if already_invited && (previous != ev.all("ATTENDEE").map(Person::of).collect::<Vec<_>>() || organizer != ev.get("ORGANIZER").map(Person::of)) {
            advance_sequence(ev)?;
        }
    }
    if !send || !crate::graph_calendar::is_graph(cal) {
        calendar::put_back(&cfg.pim_account(&cal.account)?, paths, cal, o, root.clone()).await?;
    }
    if !send { return Ok(None) }
    send_invitations(cfg, paths, cal, o, &root, uid, "REQUEST", &[]).await.map(Some)
}

/// An event's people: (organizer, attendees).
pub fn people(ev: &Component) -> (Option<Person>, Vec<Person>) {
    (ev.get("ORGANIZER").map(Person::of), ev.all("ATTENDEE").map(Person::of).collect())
}

/// Preserve existing attendee responses when changing the organizer identity or invitee list.
pub fn set_people(ev: &mut Component, account: &str, from: &Addr, invitees: &[Addr]) {
    let old: Vec<Prop> = ev.all("ATTENDEE").cloned().collect();
    ev.remove("ATTENDEE");
    ev.remove("ORGANIZER");
    if invitees.is_empty() {
        ev.remove(X_ACCOUNT);
        ev.remove(X_FROM);
        return;
    }
    let mut org = Prop::new("ORGANIZER", &format!("mailto:{}", from.email));
    if let Some(n) = &from.name {
        org.params.push(("CN".into(), format!("\"{n}\"")));
    }
    ev.props.push(org);
    let mut me = Prop::new("ATTENDEE", &format!("mailto:{}", from.email));
    if let Some(n) = &from.name {
        me.params.push(("CN".into(), format!("\"{n}\"")));
    }
    me.params.push(("PARTSTAT".into(), "ACCEPTED".into()));
    me.params.push(("ROLE".into(), "CHAIR".into()));
    ev.props.push(me);
    for a in invitees.iter().filter(|a| !a.email.eq_ignore_ascii_case(&from.email)) {
        match old.iter().find(|p| Person::of(p).email.eq_ignore_ascii_case(&a.email)) {
            Some(p) => ev.props.push(p.clone()),
            None => {
                let mut p = Prop::new("ATTENDEE", &format!("mailto:{}", a.email));
                if let Some(n) = &a.name {
                    p.params.push(("CN".into(), format!("\"{n}\"")));
                }
                p.params.push(("ROLE".into(), "REQ-PARTICIPANT".into()));
                p.params.push(("PARTSTAT".into(), "NEEDS-ACTION".into()));
                p.params.push(("RSVP".into(), "TRUE".into()));
                ev.props.push(p);
            }
        }
    }
    ev.set_raw(X_ACCOUNT, &[], &thurn_dav::vcard::escape(account));
    ev.set_raw(X_FROM, &[], &format!("mailto:{}", from.email));
}


fn utc_stamp(t: Timestamp) -> String {
    t.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// The event component for one time (`instance`) or the series (None).
fn event_for(root: &Component, uid: &str, instance: Option<i64>, length: SignedDuration) -> Result<Component> {
    let master = root.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none() && e.text("UID") == uid);
    match instance {
        Some(k) => match root.children_named("VEVENT").find(|e| e.text("UID") == uid && instance_of(e) == Some(k)) {
            Some(e) => Ok(e.clone()),
            None => one_time(master.context("no event")?, k, length),
        },
        None => master.or_else(|| root.children_named("VEVENT").find(|e| e.text("UID") == uid)).cloned().context("no event"),
    }
}

/// Asks the organizer to move an invitation (one time of a series, or all
/// of it) to `start`–`end`, from the address it was sent to.
#[allow(clippy::too_many_arguments)]
pub async fn propose(cfg: &Config, paths: &Paths, o: &Object, cal: &Calendar, uid: &str, instance: Option<i64>, length: SignedDuration, start: Timestamp, end: Timestamp, comment: &str) -> Result<String> {
    anyhow::ensure!(!cal.readonly, "{} is read only", cal.name);
    if end <= start {
        bail!("the proposed end is before its start");
    }
    if crate::graph_calendar::is_graph(cal) && crate::graph_calendar::exchange_meeting(o) {
        crate::graph_calendar::respond(&cfg.pim_account(&cal.account)?, paths, o, instance, "TENTATIVE", Some(comment), Some((start, end))).await?;
        log_server(paths, &cal.account, "COUNTER", o, instance, "", format!("Proposed: {} – {}{}", Tz::LOCAL.display(start).strftime("%a %-d %b %Y %H:%M"), Tz::LOCAL.display(end).strftime("%H:%M"), said(comment)));
        return Ok(format!("new time proposed by Microsoft 365 ({})", cal.account));
    }
    let master = o.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none() && e.text("UID") == uid).or_else(|| o.ical.children_named("VEVENT").next()).context("no event")?;
    let (account, me) = identity_of(cfg, master).context("this event doesn't say which of your addresses it was sent to")?;
    let organizer = master.get("ORGANIZER").map(Person::of).context("the invitation has no organizer to ask")?;
    if organizer.email.eq_ignore_ascii_case(&me.email) {
        bail!("this is your own event: change its time instead");
    }
    let mut e = itip_event(&event_for(&o.ical, uid, instance, length)?);
    e.props.retain(|p| p.name != "ATTENDEE" || Person::of(p).email.eq_ignore_ascii_case(&me.email));
    for p in ["DTSTART", "DTEND", "DURATION", "RRULE", "RDATE", "EXDATE", "COMMENT"] {
        e.remove(p);
    }
    if instance.is_none() && let Some(r) = master.get("RRULE") {
        e.props.push(r.clone());
    }
    e.set_raw("DTSTART", &[], &utc_stamp(start));
    e.set_raw("DTEND", &[], &utc_stamp(end));
    if !comment.trim().is_empty() {
        e.set_text("COMMENT", comment.trim());
    }
    e.set_raw("DTSTAMP", &[], &utc_stamp(Timestamp::now()));
    let out = itip("COUNTER", &o.ical, vec![e]);
    let inv = parse(&o.ical.to_string()).context("bad event")?;
    let who = me.name.clone().unwrap_or_else(|| me.email.clone());
    let new = format!("{} – {}", Tz::LOCAL.display(start).strftime("%a %-d %b %Y %H:%M"), Tz::LOCAL.display(end).strftime("%H:%M (%Z)"));
    let what = if instance.is_some() { "one time of this event" } else { "this event" };
    let text = format!("{who} proposes a new time for {what}:\n\n{}\nNow: {}\nProposed: {new}\n{}", inv.summary, when_text(&inv), comment_text(comment));
    let built = build(cfg, &account, &me, &[organizer.addr()], &format!("New time proposed: {}", inv.summary), &text, &out.to_string(), "COUNTER")?;
    send_logged(cfg, paths, &account, &built, "COUNTER", &inv, instance.unwrap_or(0), format!("Now: {}\nProposed: {new}{}", when_text(&inv), said(comment))).await?;
    Ok(format!("new time proposed to {} from {}", organizer.email, me.email))
}

/// The time proposed in a COUNTER: (start, end) as properties in UTC.
fn proposed(inv: &Invite) -> Result<(Prop, Prop)> {
    let ev = inv.ical.children_named("VEVENT").next().context("no event")?;
    let at = |p: &Prop| -> Result<Prop> {
        Ok(match calendar::when(p).context("can't read the proposed time")? {
            calendar::When::At(t, _) => Prop::new(&p.name, &t.strftime("%Y%m%dT%H%M%SZ").to_string()),
            calendar::When::Date(d) => {
                let mut q = Prop::new(&p.name, &d.strftime("%Y%m%d").to_string());
                q.params.push(("VALUE".into(), "DATE".into()));
                q
            }
        })
    };
    let start = at(ev.get("DTSTART").context("no proposed start")?)?;
    let end = match (ev.get("DTEND"), ev.get("DURATION").and_then(|d| calendar::parse_duration(&d.value))) {
        (Some(e), _) => at(e)?,
        (None, Some(len)) => match calendar::when(ev.get("DTSTART").unwrap()).context("bad start")? {
            calendar::When::At(t, _) => Prop::new("DTEND", &t.checked_add(len).context("proposed end is out of range")?.strftime("%Y%m%dT%H%M%SZ").to_string()),
            calendar::When::Date(d) => {
                let mut q = Prop::new("DTEND", &d.checked_add(len).context("proposed end is out of range")?.strftime("%Y%m%d").to_string());
                q.params.push(("VALUE".into(), "DATE".into()));
                q
            }
        },
        _ => bail!("no proposed end"),
    };
    Ok((start, end))
}

/// Who proposed a COUNTER (its attendee), and their comment.
pub fn proposer(inv: &Invite) -> Option<(Person, String)> {
    let ev = inv.ical.children_named("VEVENT").next()?;
    Some((inv.attendees.first()?.clone(), ev.text("COMMENT")))
}

/// Find the event named in the counterproposal and require a local organizer identity.
fn countered(cfg: &Config, paths: &Paths, inv: &Invite, calendar: i64) -> Result<(Object, Calendar, String, Addr)> {
    let (o, c) = selected_event(cfg, &Store::open(paths)?, inv, calendar)?;
    if crate::graph_calendar::is_graph(&c) && crate::graph_calendar::exchange_meeting(&o) {
        bail!("Microsoft 365 handles proposals for its meetings (answer it in Outlook on the web)");
    }
    let master = o.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none()).context("no event")?;
    let (account, me) = identity_of(cfg, master).context("this event doesn't say which of your addresses it's from")?;
    if !master.get("ORGANIZER").is_some_and(|p| Person::of(p).email.eq_ignore_ascii_case(&me.email)) {
        bail!("you don't organize this event");
    }
    Ok((o, c, account, me))
}

/// Accept the counterproposal and send the updated invitation to every attendee.
pub async fn accept_counter(cfg: &Config, paths: &Paths, inv: &Invite, calendar: i64) -> Result<String> {
    let (o, c, _, _) = countered(cfg, paths, inv, calendar)?;
    let (start, end) = proposed(inv)?;
    let k = inv.ical.children_named("VEVENT").next().and_then(instance_of);
    let mut root = o.ical.clone();
    let master = calendar::master_mut(&mut root, &inv.uid).context("no event")?.clone();
    let length = {
        let one = Object { ical: root.clone(), ..o.clone() };
        let from = Tz::UTC.now() - SignedDuration::from_hours(24 * 366 * 30);
        calendar::occurrences(std::slice::from_ref(&one), from, from + SignedDuration::from_hours(24 * 366 * 60)).into_iter().find(|x| x.uid == inv.uid).map(|x| x.end - x.start).unwrap_or(SignedDuration::from_hours(1))
    };
    let target: &mut Component = match k {
        Some(k) => {
            if !root.children.iter().any(|e| e.name == "VEVENT" && e.text("UID") == inv.uid && instance_of(e) == Some(k)) {
                root.children.push(one_time(&master, k, length)?);
            }
            root.children.iter_mut().find(|e| e.name == "VEVENT" && e.text("UID") == inv.uid && instance_of(e) == Some(k)).context("no such time")?
        }
        None => calendar::master_mut(&mut root, &inv.uid).context("no event")?,
    };
    for p in ["DTSTART", "DTEND", "DURATION"] {
        target.remove(p);
    }
    target.props.push(start);
    target.props.push(end);
    advance_sequence(target)?;
    if !crate::graph_calendar::is_graph(&c) {
        calendar::put_back(&cfg.pim_account(&c.account)?, paths, &c, &o, root.clone()).await?;
    }
    let sent = send_invitations(cfg, paths, &c, &o, &root, &inv.uid, "REQUEST", &[]).await?;
    Ok(format!("moved to the proposed time; {sent}"))
}

/// Notify the proposer of the refusal without changing the event.
pub async fn decline_counter(cfg: &Config, paths: &Paths, inv: &Invite, calendar: i64, comment: &str) -> Result<String> {
    let (o, _, account, me) = countered(cfg, paths, inv, calendar)?;
    let (who, _) = proposer(inv).context("the proposal doesn't say who made it")?;
    let k = inv.ical.children_named("VEVENT").next().and_then(instance_of);
    let mut e = itip_event(&event_for(&o.ical, &inv.uid, k, SignedDuration::from_hours(1))?);
    if k.is_some() && e.get("RECURRENCE-ID").is_none() {
        e = itip_event(&one_time(&e, k.unwrap_or(0), SignedDuration::from_hours(1))?);
    }
    e.props.retain(|p| p.name != "ATTENDEE" || Person::of(p).email.eq_ignore_ascii_case(&who.email));
    e.remove("COMMENT");
    if !comment.trim().is_empty() {
        e.set_text("COMMENT", comment.trim());
    }
    e.set_raw("DTSTAMP", &[], &utc_stamp(Timestamp::now()));
    let out = itip("DECLINECOUNTER", &o.ical, vec![e]);
    let ev = parse(&o.ical.to_string()).context("bad event")?;
    let text = format!("{} keeps the time of this event:\n\n{}\n{}\n{}", me.name.clone().unwrap_or(me.email.clone()), ev.summary, when_text(&ev), comment_text(comment));
    let built = build(cfg, &account, &me, &[who.addr()], &format!("New time declined: {}", ev.summary), &text, &out.to_string(), "DECLINECOUNTER")?;
    send_logged(cfg, paths, &account, &built, "DECLINECOUNTER", &ev, k.unwrap_or(0), format!("Kept: {}{}", when_text(&ev), said(comment))).await?;
    Ok(format!("proposal declined; {} told from {}", who.email, me.email))
}


/// Notify the organizer of delegation and forward the invitation to the delegate.
pub async fn delegate(cfg: &Config, paths: &Paths, o: &Object, cal: &Calendar, to: &Addr, comment: &str) -> Result<String> {
    if crate::graph_calendar::is_graph(cal) && crate::graph_calendar::exchange_meeting(o) {
        crate::graph_calendar::forward(&cfg.pim_account(&cal.account)?, paths, o, None, to, comment).await?;
        log_server(paths, &cal.account, "REQUEST", o, None, &to.email, format!("Passed on to {}{}", to.email, said(comment)));
        return Ok(format!("passed on to {} by Microsoft 365 ({})", to.email, cal.account));
    }
    let master = o.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none()).context("no event")?;
    let (account, me) = identity_of(cfg, master).context("this event doesn't say which of your addresses it was sent to")?;
    let organizer = master.get("ORGANIZER").map(Person::of).context("the invitation has no organizer")?;
    if organizer.email.eq_ignore_ascii_case(&me.email) {
        bail!("this is your own event: invite them instead");
    }
    if to.email.eq_ignore_ascii_case(&me.email) {
        bail!("that's you");
    }
    let mut root = o.ical.clone();
    for ev in root.children.iter_mut().filter(|e| e.name == "VEVENT") {
        for p in ev.props.iter_mut().filter(|p| p.name == "ATTENDEE" && Person::of(p).email.eq_ignore_ascii_case(&me.email)) {
            p.params.retain(|(k, _)| !["PARTSTAT", "RSVP", "DELEGATED-TO"].iter().any(|x| k.eq_ignore_ascii_case(x)));
            p.params.push(("PARTSTAT".into(), "DELEGATED".into()));
            p.params.push(("DELEGATED-TO".into(), format!("\"mailto:{}\"", to.email)));
        }
        if !ev.all("ATTENDEE").any(|p| Person::of(p).email.eq_ignore_ascii_case(&to.email)) {
            let mut p = Prop::new("ATTENDEE", &format!("mailto:{}", to.email));
            if let Some(n) = &to.name {
                p.params.push(("CN".into(), format!("\"{n}\"")));
            }
            p.params.push(("ROLE".into(), "REQ-PARTICIPANT".into()));
            p.params.push(("PARTSTAT".into(), "NEEDS-ACTION".into()));
            p.params.push(("RSVP".into(), "TRUE".into()));
            p.params.push(("DELEGATED-FROM".into(), format!("\"mailto:{}\"", me.email)));
            ev.props.push(p);
        }
    }
    calendar::put_back(&cfg.pim_account(&cal.account)?, paths, cal, o, root.clone()).await?;
    reply(cfg, paths, &account, &me, &root, "DELEGATED", None, comment).await?;
    // Forward the invitation itself to the delegate.
    let events: Vec<Component> = root.children_named("VEVENT").map(|e| {
        let mut e = itip_event(e);
        e.set_raw("DTSTAMP", &[], &utc_stamp(Timestamp::now()));
        e
    }).collect();
    let out = itip("REQUEST", &root, events);
    let inv = parse(&root.to_string()).context("bad event")?;
    let who = me.name.clone().unwrap_or_else(|| me.email.clone());
    let text = format!("{who} has passed this invitation on to you (from {}):\n\n{}\n{}\n{}\n{}", organizer.addr(), inv.summary, when_text(&inv), inv.location, comment_text(comment));
    let built = build(cfg, &account, &me, std::slice::from_ref(to), &format!("Invitation: {} @ {}", inv.summary, when_text(&inv)), &text, &out.to_string(), "REQUEST")?;
    send_logged(cfg, paths, &account, &built, "REQUEST", &inv, 0, format!("Passed on to {} (from {}){}", to.email, organizer.email, said(comment))).await?;
    Ok(format!("passed on to {}; {} told from {}", to.email, organizer.email, me.email))
}


/// Return availability by address from the calendar's scheduling server. An unknown recipient has
/// no result.
pub async fn availability(cfg: &Config, paths: &Paths, cal: &Calendar, me: &str, who: &[String], from: Timestamp, to: Timestamp) -> Result<Vec<(String, Option<Vec<Busy>>)>> {
    anyhow::ensure!(!cal.is_local(), "Local calendars have no scheduling server for availability checks.");
    let acct = cfg.pim_account(&cal.account)?;
    if crate::graph_calendar::is_graph(cal) {
        let got = crate::graph_calendar::schedule(&acct, paths, who, from, to).await?;
        return Ok(who.iter().map(|w| (w.clone(), got.iter().find(|(a, _)| a.eq_ignore_ascii_case(w)).map(|(_, b)| b.clone()))).collect());
    }
    let mut out = itip("REQUEST", &Component::new("VCALENDAR"), vec![]);
    let mut fb = Component::new("VFREEBUSY");
    fb.set_raw("UID", &[], &crate::addressbook::new_uid());
    fb.set_raw("DTSTAMP", &[], &utc_stamp(Timestamp::now()));
    fb.set_raw("DTSTART", &[], &utc_stamp(from));
    fb.set_raw("DTEND", &[], &utc_stamp(to));
    fb.props.push(Prop::new("ORGANIZER", &format!("mailto:{me}")));
    for w in who {
        fb.props.push(Prop::new("ATTENDEE", &format!("mailto:{w}")));
    }
    out.children.push(fb);
    let c = calendar::client(&acct, paths).await?;
    let got = c.free_busy(&out.to_string(), me, who).await?;
    Ok(who
        .iter()
        .map(|w| {
            let data = got.iter().find(|(r, _)| r.trim_start_matches("mailto:").trim_start_matches("MAILTO:").eq_ignore_ascii_case(w)).map(|(_, d)| d.as_str()).unwrap_or("");
            (w.clone(), busy_times(data))
        })
        .collect())
}

/// The busy periods in a VFREEBUSY reply (None: no data).
pub fn busy_times(ics: &str) -> Option<Vec<Busy>> {
    let root = calendar::parse_ical(ics)?;
    let fb = root.children_named("VFREEBUSY").next()?;
    let t = |s: &str| jiff::civil::DateTime::strptime("%Y%m%dT%H%M%SZ", s.trim()).ok().and_then(|n| Tz::UTC.resolve(n));
    let mut out = vec![];
    for p in fb.all("FREEBUSY") {
        let kind = Component::param(p, "FBTYPE").unwrap_or("BUSY").to_ascii_uppercase();
        if kind == "FREE" {
            continue;
        }
        for period in p.value.split(',') {
            let Some((a, b)) = period.split_once('/') else { continue };
            let Some(start) = t(a) else { continue };
            let end = if b.starts_with('P') || b.starts_with("+P") { calendar::parse_duration(b).and_then(|d| start.checked_add(d).ok()) } else { t(b) };
            if let Some(end) = end {
                out.push(Busy { start, end, kind: kind.clone() });
            }
        }
    }
    out.sort_by_key(|b| b.start);
    Some(out)
}


/// Detect responses changed on another device by comparing calendar status with the last recorded
/// response.
#[derive(Clone, Debug, PartialEq)]
pub struct Elsewhere {
    pub uid: String,
    /// Zero represents the master. Per-occurrence responses use the original start timestamp.
    pub instance: i64,
    pub summary: String,
    pub calendar: String,
    pub calendar_id: i64,
    pub account: String,
    /// your address the invitation came to
    pub email: String,
    pub partstat: String,
    pub was: String,
}

impl Elsewhere {
    pub fn describe(&self) -> String {
        let p = Person { email: String::new(), name: None, partstat: self.partstat.clone() };
        format!("“{}” ({}): {} on another device", self.summary, self.calendar, p.status())
    }
}

/// First observation establishes a baseline for identifying later external responses.
pub fn answered_elsewhere(cfg: &Config, paths: &Paths) -> Result<Vec<Elsewhere>> {
    let store = Store::open(paths)?;
    let cals = calendar::visible_calendars(&store, cfg)?;
    let known = store.answered()?;
    let mut out = vec![];
    let now = Tz::UTC.now();
    let from = now - SignedDuration::from_hours(24);
    let to = now + SignedDuration::from_hours(24 * 366 * 3);
    for o in calendar::lookup(&store, &cals, calendar::Lookup::Range(from, to))? {
        let Some(cal) = cals.iter().find(|c| c.id == o.calendar) else { continue };
        if !eligible(cfg, cal, &cal.account) || crate::graph_calendar::is_graph(cal) && crate::graph_calendar::exchange_meeting(&o) {
            continue;  // Exchange handles replies for its own meetings.
        }
        let Some(master) = o.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none()).or_else(|| o.ical.children_named("VEVENT").next()) else { continue };
        // Prefer the calendar account's address when several identities received the same
        // invitation.
        let Some((_, me)) = identity_in(cfg, master, &cal.account) else { continue };
        if master.get("ORGANIZER").is_none_or(|p| Person::of(p).email.eq_ignore_ascii_case(&me.email)) {
            continue;
        }
        // Skip response notifications for past events.
        if calendar::occurrences(std::slice::from_ref(&o), from, to).is_empty() {
            continue;
        }
        let email = me.email.to_ascii_lowercase();
        for ev in o.ical.children_named("VEVENT") {
            let Some(ps) = my_partstat(ev, &me.email) else { continue };
            let uid = ev.text("UID");
            let k = instance_of(ev).unwrap_or(0);
            let was = known.get(&(uid.clone(), k, email.clone())).or_else(|| if k != 0 { known.get(&(uid.clone(), 0, email.clone())) } else { None });
            match was {
                None if k == 0 => store.set_answered(&uid, 0, &email, &ps)?,
                Some(w) if *w != ps && ps != "NEEDS-ACTION" => out.push(Elsewhere {
                    uid,
                    instance: k,
                    summary: ev.text("SUMMARY"),
                    calendar: cal.name.clone(),
                    calendar_id: cal.id,
                    account: cal.account.clone(),
                    email: me.email.clone(),
                    partstat: ps,
                    was: w.clone(),
                }),
                _ => {}
            }
        }
    }
    Ok(out)
}

/// Sends that answer to the organizer, from the address it came to.
pub async fn send_elsewhere(cfg: &Config, paths: &Paths, e: &Elsewhere) -> Result<String> {
    let (o, _) = existing(cfg, &Store::open(paths)?, &e.account, &e.uid)?.into_iter().find(|(_, c)| c.id == e.calendar_id).context("that event isn't in your calendars any more")?;
    let master = o.ical.children_named("VEVENT").find(|x| x.get("RECURRENCE-ID").is_none()).or_else(|| o.ical.children_named("VEVENT").next()).context("no event")?;
    // Send from the responding identity even if another identity received the same invitation.
    let (account, me) = match cfg.mail_accounts().find(|a| a.is_me(&e.email)) {
        Some(a) => (a.name.clone(), Addr { name: a.identity(&e.email).and_then(|i| i.name.clone()), email: e.email.clone() }),
        None => identity_of(cfg, master).context("this event doesn't say which of your addresses it was sent to")?,
    };
    reply(cfg, paths, &account, &me, &o.ical, &e.partstat, Some(e.instance).filter(|k| *k != 0), "").await?;
    Ok(format!("{} sent from {}", answer_word(&e.partstat), me.email))
}

/// Record the external response as handled without sending another reply.
pub fn keep_elsewhere(paths: &Paths, e: &Elsewhere) -> Result<()> {
    let mut rec = Record::new("out", "not sent", "REPLY");
    rec.uid = e.uid.clone();
    rec.instance = e.instance;
    rec.summary = e.summary.clone();
    rec.people = e.email.clone();
    rec.detail = format!("Answered on another device: {} (was {})", answer_word(&e.partstat), answer_word(&e.was));
    activity::record(paths, rec);
    Store::open(paths)?.set_answered(&e.uid, e.instance, &e.email, &e.partstat)
}

// Automatic updates never send meeting mail.

/// Apply verified changes to existing events when auto-apply is enabled. New invitations and
/// unverifiable sources remain queued for review. Return the actions taken.
pub async fn auto_apply(cfg: &Config, paths: &Paths) -> Result<Vec<String>> {
    if !cfg.calendar.auto_apply {
        return Ok(vec![]);
    }
    let store = Store::open(paths)?;
    let Some(_lock) = crate::store::lock_account(&paths.data_dir, "invitation-auto-apply")? else { return Ok(vec![]) };
    let mut files = Vec::new();
    match std::fs::read_dir(paths.invites()) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                files.push((modified, entry.file_name().to_string_lossy().into_owned(), entry.path()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let done = store.applied()?;
    if !done.contains("") {
        store.transaction(|s| {
            for (_, name, _) in &files { s.finish_invitation(name, "baseline", "")?; }
            s.finish_invitation("", "baseline", "")
        })?;
        return Ok(vec![]);
    }
    files.sort();
    let mut out = Vec::new();
    for (_, name, path) in files {
        if done.contains(&name) { continue; }
        let queued = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => { store.invitation_failure(&name, &format!("Cannot read invitation: {e}"))?; continue; }
        };
        let Some(mut inv) = parse(&String::from_utf8_lossy(&queued)) else {
            store.finish_invitation(&name, "manual", "Invalid invitation")?;
            continue;
        };
        let source = match verify_source(cfg, &store, &name, &queued) {
            Ok(source) => source,
            Err(SourceError::Manual(why)) => {
                store.finish_invitation(&name, "manual", &why)?;
                continue;
            }
            Err(SourceError::Retry(why)) => {
                store.invitation_failure(&name, &why)?;
                continue;
            }
        };
        inv.receiving_account = source.account.clone();
        inv.sender = Some(source.sender.clone());
        match apply_one(cfg, paths, &inv, &name, &source).await {
            Ok(Some(m)) => {
                store.finish_invitation(&name, "applied", "")?;
                out.push(format!("{}: {m}", inv.summary));
            }
            Ok(None) => store.finish_invitation(&name, "manual", "No automatic action")?,
            Err(e) => store.invitation_failure(&name, &format!("{e:#}"))?,
        }
    }
    Ok(out)
}

/// Receiving account and server-authenticated sender of a verified invitation.
#[derive(Clone, Debug, PartialEq)]
struct Source {
    account: String,
    /// Lower case.
    sender: String,
}

#[derive(Debug, PartialEq)]
enum SourceError { Manual(String), Retry(String) }

impl From<String> for SourceError {
    fn from(reason: String) -> Self { Self::Manual(reason) }
}
impl From<&str> for SourceError {
    fn from(reason: &str) -> Self { Self::Manual(reason.into()) }
}

fn retry(e: anyhow::Error) -> SourceError { SourceError::Retry(format!("{e:#}")) }

/// Verify the exact queued bytes against the recorded digest and original MIME part in the
/// receiving account. Require an authenticated sender and exclude Junk, Trash, Sent and Drafts.
fn verify_source(cfg: &Config, store: &Store, file: &str, queued: &[u8]) -> std::result::Result<Source, SourceError> {
    let src = store.invite_source(file).map_err(retry)?.ok_or("it was queued before sources were recorded")?;
    if crate::store::digest(queued) != src.sha256 {
        return Err("the queued file is not what was recorded for it".into());
    }
    verify_message(cfg, store, &src, None)
}

fn verify_message(cfg: &Config, store: &Store, src: &InviteSource, mut selected: Option<(i64, &Invite)>) -> Result<Source, SourceError> {
    let acct = cfg.account(&src.account).map_err(|_| format!("its account {:?} is gone", src.account))?;
    let trust = crate::checks::trust_for(acct);
    let found = store.messages_with_id(&src.account, &src.message_id).map_err(retry)?;
    if found.is_empty() {
        return Err("its message is no longer in the account".into());
    }
    let mut sender: Option<String> = None;
    for (id, role) in found {
        if let Some(role @ ("junk" | "trash" | "sent" | "drafts")) = role.as_deref() {
            return Err(format!("its message is in the {role} folder").into());
        }
        // A missing local body cannot establish the invitation's provenance.
        let Some(raw) = store.load_body(id).map_err(retry)? else { continue };
        let mime = crate::attachments::PreviewMime::for_index(&raw);
        let msg = mail_parser::MessageParser::default().parse(mime.raw()).ok_or("its message can't be read")?;
        let part = msg.parts.get(src.part).ok_or("its message doesn't have the recorded part")?;
        if crate::store::digest(part.contents()) != src.sha256 {
            return Err("the calendar part of its message is not what was recorded".into());
        }
        if let Some((_, inv)) = selected.filter(|(row, _)| *row == id) {
            let Some(InvitationPreview::Complete(original)) = parsed_calendar_part(&msg, &src.account, false) else {
                return Err("The original invitation is incomplete".into());
            };
            if original.part.as_ref() != Some(src) || original.ical != inv.ical || original.method != inv.method || original.uid != inv.uid {
                return Err("The invitation changed".into());
            }
            selected = None;
        }
        let from = crate::checks::verified_sender(&msg, &trust).ok_or("the account's server didn't confirm who sent its message")?;
        match &sender {
            Some(s) if *s != from => return Err("messages with its Message-ID come from different senders".into()),
            _ => sender = Some(from),
        }
    }
    if selected.is_some() { return Err("The selected message is no longer available".into()); }
    Ok(Source { account: src.account.clone(), sender: sender.ok_or_else(|| SourceError::Retry("Its message is not downloaded".into()))? })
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

fn agreement(cfg: &Config, o: &Object, inv: &Invite, source: &Source) -> Result<()> {
    let organizer = organizer_of(o);
    let saved = o.ical.children_named("VEVENT").filter(|e| e.text("UID") == inv.uid);
    anyhow::ensure!(!organizer.is_empty() && saved.chain(inv.ical.children_named("VEVENT")).all(|e| {
        let mut organizers = e.all("ORGANIZER").map(Person::of);
        organizers.next().is_some_and(|p| p.email.eq_ignore_ascii_case(&organizer)) && organizers.next().is_none()
    }), "The organizer differs from the saved invitation");
    let mine = cfg.mail_accounts().any(|a| a.is_me(&organizer));
    if inv.method == "REPLY" {
        anyhow::ensure!(mine && inv.ical.children_named("VEVENT").all(|e| e.all("ATTENDEE").map(Person::of)
            .filter(|p| p.email.eq_ignore_ascii_case(&source.sender)).count() == 1),
            "The verified sender must be an attendee replying to your event");
    } else {
        anyhow::ensure!(!mine && source.sender.eq_ignore_ascii_case(&organizer), "Sender not confirmed as the organizer ({organizer})");
    }
    Ok(())
}

/// Apply a verified organizer update, cancellation or attendee response to an existing event.
/// Verify provenance before looking up the target.
async fn apply_one(cfg: &Config, paths: &Paths, inv: &Invite, file: &str, source: &Source) -> Result<Option<String>> {
    let store = Store::open(paths)?;
    let matches = existing(cfg, &store, &source.account, &inv.uid)?;
    let [(o, c)] = matches.as_slice() else { return Ok(None) };
    validate_events(inv, o)?;
    if c.is_local() || c.readonly || (crate::graph_calendar::is_graph(c) && crate::graph_calendar::exchange_meeting(o)) {
        return Ok(None);
    }
    let master = o.ical.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none()).or_else(|| o.ical.children_named("VEVENT").next()).context("no event")?;
    let Some((account, me)) = identity_in(cfg, master, &source.account) else { return Ok(None) };
    if account != source.account || !cfg.account(&account)?.is_me(&me.email) {
        return Ok(None);
    }
    let organizer = master.get("ORGANIZER").map(Person::of).map(|p| p.email).unwrap_or_default();
    if agreement(cfg, o, inv, source).is_err() { return Ok(None); }
    Ok(match inv.method.as_str() {
        "REPLY" if organizer.eq_ignore_ascii_case(&me.email) => {
            let done = apply_reply_as(cfg, paths, inv, &source.sender, o, c).await?;
            log_applied(paths, inv, &account, Some(file), &done);
            Some(done)
        }
        "CANCEL" if current_revision(inv, o, false)? => {
            let done = apply_cancel_as(cfg, paths, inv, o, c).await?;
            log_applied(paths, inv, &account, Some(file), &done);
            Some(done)
        }
        "REQUEST" if current_revision(inv, o, true)? => Some(accept_into_as(cfg, paths, inv, &account, &me, c, None, "", Save::Automatic(file, o)).await?),
        _ => None,
    })
}

/// Your answer to an invitation in your calendar (the series), if it says
/// which of your addresses it came to.
pub fn my_status(root: &Component, cfg: &Config) -> Option<String> {
    let m = root.children_named("VEVENT").find(|e| e.get("RECURRENCE-ID").is_none()).or_else(|| root.children_named("VEVENT").next())?;
    let (_, me) = identity_of(cfg, m)?;
    my_partstat(m, &me.email)
}

/// Empty when the event has no organizer.
pub(crate) fn organizer_of(o: &Object) -> String {
    o.ical.children_named("VEVENT").find_map(|e| e.get("ORGANIZER")).map(|p| Person::of(p).email).unwrap_or_default()
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self { Self::Manual(reason) | Self::Retry(reason) => f.write_str(reason) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thurn_dav::ical;

    const REQ: &str = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:inv1\r\nSEQUENCE:0\r\nSUMMARY:Board meeting\r\nDTSTART:20261210T220000Z\r\nDTEND:20261210T230000Z\r\nORGANIZER;CN=Alice:mailto:alice@example.com\r\nATTENDEE;CN=Me;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:me@gmail.example\r\nATTENDEE;PARTSTAT=ACCEPTED:mailto:bob@example.com\r\nBEGIN:VALARM\r\nTRIGGER:-PT10M\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    /// Two accounts on a server whose Authentication-Results we believe, and
    /// an empty store.
    fn two_accounts(tag: &str) -> (Config, Paths, Store) {
        let cfg: Config = toml::from_str(
            r#"
            [[account]]
            name = "a"
            trusted_auth = "test.example"
            [[account.identity]]
            address = "me@a.example"
            [account.imap]
            host = "h"
            user = "u"
            [account.auth]
            method = "password"
            password = "p"
            [account.cal]

            [[account]]
            name = "b"
            trusted_auth = "test.example"
            [[account.identity]]
            address = "me@b.example"
            [account.imap]
            host = "h"
            user = "u"
            [account.auth]
            method = "password"
            password = "p"
            [account.cal]

            [[dav]]
            name = "standalone"
            kind = "caldav"
            url = "https://dav.example/"
            user = "me@a.example"
            "#,
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("thurn-invite-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir };
        let store = Store::open(&paths).unwrap();
        (cfg, paths, store)
    }

    /// A message with these calendar parts; `vouched`: the server's DMARC pass for the sender.
    fn invitation_mail(id: &str, from: &str, vouched: bool, parts: &[&str]) -> Vec<u8> {
        let domain = from.rsplit_once('@').unwrap().1.trim_end_matches('>');
        let auth = if vouched { format!("Authentication-Results: mx.test.example; dmarc=pass header.from={domain}\r\n") } else { String::new() };
        let mut m = format!("{auth}From: {from}\r\nTo: me@a.example\r\nSubject: Invitation\r\nMessage-ID: <{id}>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nCome.\r\n");
        for part in parts {
            m += &format!("--b\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n{part}\r\n");
        }
        (m + "--b--\r\n").into_bytes()
    }

    /// Stores a message in a folder of an account, as a sync would.
    fn receive(store: &mut Store, account: &str, folder: &str, role: Option<&str>, uid: u32, raw: &[u8]) -> i64 {
        let f = store.upsert_folder(account, folder, Some("/"), role, true).unwrap();
        store.insert_headers(f, &[crate::store::parse_header(uid, raw, Some(1), raw.len() as u32, 0)]).unwrap();
        store.store_body(f, uid, raw).unwrap();
        f
    }

    /// The files queued from a message of an account, by part: (name, bytes).
    fn queued(paths: &Paths, store: &Store, account: &str, id: &str) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<(usize, String, Vec<u8>)> = std::fs::read_dir(paths.invites())
            .unwrap()
            .flatten()
            .filter_map(|f| {
                let name = f.file_name().to_string_lossy().to_string();
                let src = store.invite_source(&name).unwrap()?;
                (src.account == account && src.message_id == id).then(|| (src.part, name, std::fs::read(f.path()).unwrap()))
            })
            .collect();
        out.sort();
        out.into_iter().map(|(_, name, bytes)| (name, bytes)).collect()
    }

    #[test]
    fn an_invitation_is_verified_against_the_message_it_came_from() {
        let (cfg, paths, mut store) = two_accounts("source");
        receive(&mut store, "a", "INBOX", Some("inbox"), 1, &invitation_mail("one@x", "Alice <alice@example.com>", true, &[REQ]));
        let q = queued(&paths, &store, "a", "one@x");
        assert_eq!(q.len(), 1);
        let (file, bytes) = &q[0];
        assert_eq!(verify_source(&cfg, &store, file, bytes), Ok(Source { account: "a".into(), sender: "alice@example.com".into() }));
        let changed = [&bytes[..], b"X-ADDED:1\r\n"].concat();
        assert!(verify_source(&cfg, &store, file, &changed).unwrap_err().to_string().contains("queued file"));
        // Legacy or manually queued files may lack provenance.
        std::fs::write(paths.invites().join("one_x-1.ics"), bytes).unwrap();
        assert!(verify_source(&cfg, &store, "one_x-1.ics", bytes).unwrap_err().to_string().contains("before sources were recorded"));
        store.retain_folders("a", &[], &Default::default()).unwrap();
        assert!(verify_source(&cfg, &store, file, bytes).unwrap_err().to_string().contains("no longer"));
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn the_same_message_id_in_two_accounts_is_two_invitations() {
        let (cfg, paths, mut store) = two_accounts("two-accounts");
        receive(&mut store, "a", "INBOX", Some("inbox"), 1, &invitation_mail("same@x", "alice@example.com", true, &[REQ]));
        // A matching Message-ID in another account cannot establish provenance.
        let forged = REQ.replace("Board meeting", "Board meeting (moved)");
        receive(&mut store, "b", "INBOX", Some("inbox"), 1, &invitation_mail("same@x", "mallory@example.com", false, &[&forged]));
        let (a, b) = (queued(&paths, &store, "a", "same@x"), queued(&paths, &store, "b", "same@x"));
        assert!(a.len() == 1 && b.len() == 1 && a[0].0 != b[0].0, "a file each: {a:?} {b:?}");
        assert_ne!(a[0].1, b[0].1, "each with its own message's part");
        assert_eq!(verify_source(&cfg, &store, &a[0].0, &a[0].1).unwrap().account, "a");
        assert!(verify_source(&cfg, &store, &b[0].0, &b[0].1).unwrap_err().to_string().contains("didn't confirm"));
        // Reject bytes copied under another account's queue filename.
        assert!(verify_source(&cfg, &store, &a[0].0, &b[0].1).is_err());
        assert!(verify_source(&cfg, &store, &b[0].0, &a[0].1).is_err());
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn each_calendar_part_of_a_message_is_checked_as_itself() {
        let (cfg, paths, mut store) = two_accounts("two-parts");
        let second = REQ.replace("UID:inv1", "UID:inv2").replace("Board meeting", "Dinner");
        receive(&mut store, "a", "INBOX", Some("inbox"), 1, &invitation_mail("pair@x", "alice@example.com", true, &[REQ, &second]));
        let q = queued(&paths, &store, "a", "pair@x");
        assert_eq!(q.len(), 2);
        assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).is_ok() && verify_source(&cfg, &store, &q[1].0, &q[1].1).is_ok());
        // A matching message cannot authorize substitution of another MIME part.
        assert!(verify_source(&cfg, &store, &q[0].0, &q[1].1).unwrap_err().to_string().contains("queued file"));
        // Compare with the original MIME part even when the queue file matches its record.
        let third = REQ.replace("Board meeting", "Board meeting, now elsewhere");
        std::fs::write(paths.invites().join(&q[0].0), &third).unwrap();
        assert!(verify_source(&cfg, &store, &q[0].0, third.as_bytes()).is_err());
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn an_invitation_is_not_verified_from_a_folder_you_put_mail_aside_in_or_from_an_unconfirmed_sender() {
        let (cfg, paths, mut store) = two_accounts("folders");
        for (uid, (folder, role)) in [("Junk", "junk"), ("Trash", "trash"), ("Sent", "sent"), ("Drafts", "drafts")].into_iter().enumerate() {
            let id = format!("{role}@x");
            receive(&mut store, "a", folder, Some(role), uid as u32 + 1, &invitation_mail(&id, "alice@example.com", true, &[REQ]));
            let q = queued(&paths, &store, "a", &id);
            assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).unwrap_err().to_string().contains(role), "{role}");
        }
        receive(&mut store, "a", "INBOX", Some("inbox"), 9, &invitation_mail("plain@x", "alice@example.com", false, &[REQ]));
        let q = queued(&paths, &store, "a", "plain@x");
        assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).unwrap_err().to_string().contains("didn't confirm"));
        // A trashed copy suppresses automatic processing of duplicates.
        let raw = invitation_mail("copy@x", "alice@example.com", true, &[REQ]);
        receive(&mut store, "a", "INBOX", Some("inbox"), 10, &raw);
        receive(&mut store, "a", "Archive", Some("archive"), 1, &raw);
        let q = queued(&paths, &store, "a", "copy@x");
        assert_eq!(q.len(), 1);
        assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).is_ok());
        receive(&mut store, "a", "Trash", Some("trash"), 20, &raw);
        assert!(verify_source(&cfg, &store, &q[0].0, &q[0].1).is_err());
        let _ = std::fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn an_answer_counts_for_the_attendee_who_sent_it() {
        let root = ical::parse(REQ).unwrap();
        // A reply from Bob cannot also set the recipient's status.
        let reply = parse(&REQ.replace("METHOD:REQUEST", "METHOD:REPLY").replace("PARTSTAT=ACCEPTED:mailto:bob", "PARTSTAT=DECLINED:mailto:bob").replace("PARTSTAT=NEEDS-ACTION:mailto:me", "PARTSTAT=DECLINED:mailto:me")).unwrap();
        let o = Object { graph: Default::default(), id: 1, calendar: 1, url: "e".into(), etag: "1".into(), ical: root };
        let (root, changed) = reply_update(&o, &reply, "BOB@example.com").unwrap();
        assert_eq!(changed.len(), 1, "{changed:?}");
        let ev = root.children_named("VEVENT").next().unwrap();
        assert_eq!(my_partstat(ev, "bob@example.com").as_deref(), Some("DECLINED"));
        assert_eq!(my_partstat(ev, "me@gmail.example").as_deref(), Some("NEEDS-ACTION"), "nobody answers for you");
        assert!(reply_update(&o, &reply, "unknown@example.com").is_err());
    }

    #[test]
    fn manual_reply_changes_only_the_verified_attendee() -> Result<()> {
        let (cfg, paths, mut store) = two_accounts("manual-reply");
        let cal = store.upsert_calendar(crate::config::LOCAL_PIM, "/local", "Local", "", false, false)?;
        let saved = REQ.replace("alice@example.com", "me@a.example");
        store.put_event(cal, "event", "1", &saved)?;
        let reply = saved.replace("METHOD:REQUEST", "METHOD:REPLY")
            .replace("PARTSTAT=ACCEPTED", "PARTSTAT=DECLINED")
            .replace("PARTSTAT=NEEDS-ACTION", "PARTSTAT=DECLINED");
        for (uid, trusted) in [(1, false), (2, true)] {
            let raw = invitation_mail(&format!("reply{uid}@x"), "bob@example.com", trusted, &[&reply]);
            let folder = receive(&mut store, "a", "INBOX", None, uid, &raw);
            let mut inv = find(&raw, "a").unwrap();
            inv.check_message(&cfg, &store, store.ids_for_uids(folder, &[uid])?[0]);
            let original = selected_event(&cfg, &store, &inv, cal)?.0;
            let result = crate::send::block_on(apply_change(&cfg, &paths, &inv, cal, Some(&original)));
            if !trusted {
                assert!(result.unwrap_err().to_string().contains("didn't confirm"));
                assert_eq!(store.events(Some(cal))?[0].data, saved);
                assert_eq!(selected_event(&cfg, &store, &inv, cal)?.0, original);
            } else {
                result?;
                let updated = selected_event(&cfg, &store, &inv, cal)?.0;
                let event = updated.ical.children_named("VEVENT").next().unwrap();
                assert_eq!(my_partstat(event, "bob@example.com").as_deref(), Some("DECLINED"));
                assert_eq!(my_partstat(event, "me@gmail.example").as_deref(), Some("NEEDS-ACTION"));
            }
        }
        drop(store);
        std::fs::remove_dir_all(paths.data_dir)?;
        Ok(())
    }

    #[test]
    fn manual_changes_require_the_original_verified_message_and_eligible_target() -> Result<()> {
        let (mut cfg, paths, mut store) = two_accounts("manual");
        let local = store.upsert_calendar(crate::config::LOCAL_PIM, "/local", "Local", "", false, false)?;
        let other = store.upsert_calendar("b", "/other", "Other", "", false, false)?;
        for cal in [local, other] { store.put_event(cal, "event", "1", REQ)?; }
        let cancel = REQ.replace("METHOD:REQUEST", "METHOD:CANCEL");
        let raw = invitation_mail("cancel@x", "alice@example.com", true, &[&cancel]);
        let folder = receive(&mut store, "a", "INBOX", None, 1, &raw);
        let row = store.ids_for_uids(folder, &[1])?[0];
        let mut inv = find(&raw, "a").unwrap();
        let apply = |cfg: &Config, inv: &Invite, cal, expected| crate::send::block_on(apply_change(cfg, &paths, inv, cal, expected));
        assert!(apply(&cfg, &inv, local, None).is_err());
        inv.check_message(&cfg, &store, row);
        let original = selected_event(&cfg, &store, &inv, local)?.0;
        inv.check_change(&cfg, &original)?;
        assert!(apply(&cfg, &inv, other, None).is_err());
        cfg.accounts[1].cal.as_mut().unwrap().mail_accounts.push("a".into());
        let associated = selected_event(&cfg, &store, &inv, other)?.0;
        inv.check_change(&cfg, &associated)?;
        cfg.accounts[1].cal.as_mut().unwrap().mail_accounts.clear();
        assert!(apply(&cfg, &inv, other, None).is_err());
        let mut wrong = inv.clone();
        wrong.receiving_account = "b".into();
        assert!(apply(&cfg, &wrong, local, None).is_err());
        let mut changed = inv.clone();
        changed.ical = parse(REQ).unwrap().ical;
        assert!(apply(&cfg, &changed, local, None).is_err());
        let mut incomplete = match preview(&invitation_mail("cancel@x", "alice@example.com", true,
            &[cancel.split("END:VCALENDAR").next().unwrap()]), "a").unwrap() {
            InvitationPreview::Incomplete(i) => i, _ => panic!("expected incomplete"),
        };
        incomplete.check_message(&cfg, &store, row);
        assert!(apply(&cfg, &incomplete, local, None).is_err());
        store.put_event(local, "event", "2", REQ)?;
        assert!(apply(&cfg, &inv, local, Some(&original)).unwrap_err().to_string().contains("calendar changed"));
        store.put_event(local, "event", "3", &REQ.replace("SEQUENCE:0", "SEQUENCE:1"))?;
        assert!(apply(&cfg, &inv, local, None).unwrap_err().to_string().contains("older"));
        store.put_event(local, "event", "4", REQ)?;
        let forged = invitation_mail("cancel@x", "alice@example.com", true, &[&cancel.replace("Board", "Changed")]);
        store.store_body(folder, 1, &forged)?;
        assert!(apply(&cfg, &inv, local, None).is_err());
        assert_eq!(selected_event(&cfg, &store, &inv, local)?.0.ical, original.ical);
        store.store_body(folder, 1, &raw)?;
        apply(&cfg, &inv, local, None)?;
        assert!(store.events(Some(local))?.is_empty());
        assert_eq!(store.events(Some(other))?.len(), 1);
        drop(store);
        std::fs::remove_dir_all(&paths.data_dir)?;
        Ok(())
    }

    #[test]
    fn an_authenticated_second_identity_cannot_cancel_our_meeting() -> Result<()> {
        let (cfg, paths, mut store) = two_accounts("own-organizer");
        let cal = store.upsert_calendar("a", "/mine", "Mine", "", false, false)?;
        let own = REQ.replace("alice@example.com", "me@b.example").replace("me@gmail.example", "me@a.example");
        store.put_event(cal, "event", "1", &own)?;
        let cancel = own.replace("METHOD:REQUEST", "METHOD:CANCEL");
        let raw = invitation_mail("mine@x", "me@b.example", true, &[&cancel]);
        let f = receive(&mut store, "a", "INBOX", None, 1, &raw);
        let mut inv = find(&raw, "a").unwrap();
        inv.check_message(&cfg, &store, store.ids_for_uids(f, &[1])?[0]);
        let source = &inv.evidence()?.1;
        assert!(crate::send::block_on(apply_one(&cfg, &paths, &inv, "test", source))?.is_none());
        assert!(crate::send::block_on(apply_change(&cfg, &paths, &inv, cal, None)).unwrap_err().to_string().contains("organizer"));
        assert_eq!(selected_event(&cfg, &store, &inv, cal)?.0.ical, parse(&own).unwrap().ical);
        drop(store);
        std::fs::remove_dir_all(&paths.data_dir)?;
        Ok(())
    }

    #[test]
    fn receiving_account_and_calendar_ownership_limit_matching() -> Result<()> {
        let (cfg, paths, store) = two_accounts("matching");
        let make = |account, url, readonly, delegated| -> Result<i64> {
            let id = store.upsert_calendar(account, url, "Calendar", "", readonly, delegated)?;
            store.put_event(id, "event", "1", REQ)?;
            Ok(id)
        };
        make("b", "/other", false, false)?;
        make("a", "/delegated", false, true)?;
        make("a", "/readonly", true, false)?;
        make(calendar::SUBSCRIPTIONS, "/feed", true, false)?;
        let one = make("a", "/mine", false, false)?;
        assert_eq!(existing(&cfg, &store, "a", "inv1")?.len(), 1);
        let two = make("a", "/second", false, false)?;
        assert_eq!(existing(&cfg, &store, "a", "inv1")?.len(), 2);
        let mut inv = parse(REQ).unwrap();
        inv.receiving_account = "a".into();
        assert_eq!(selected_event(&cfg, &store, &inv, one)?.1.id, one);
        assert_eq!(selected_event(&cfg, &store, &inv, two)?.1.id, two);
        inv.receiving_account = "b".into();
        assert!(selected_event(&cfg, &store, &inv, one).is_err());
        // Standalone DAV calendars can share an identity with a mail account.
        let alone = make("standalone", "/standalone", false, false)?;
        assert_eq!(existing(&cfg, &store, "a", "inv1")?.len(), 3);
        assert!(existing(&cfg, &store, "b", "inv1")?.iter().all(|(_, c)| c.account == "b"));
        inv.receiving_account = "a".into();
        assert_eq!(selected_event(&cfg, &store, &inv, alone)?.1.id, alone);
        inv.receiving_account = "b".into();
        assert!(selected_event(&cfg, &store, &inv, alone).is_err());
        drop(store);
        std::fs::remove_dir_all(&paths.data_dir)?;
        Ok(())
    }

    #[test]
    fn preview_distinguishes_saved_copies_and_never_overwrites_a_late_arrival() -> Result<()> {
        let (cfg, paths, store) = two_accounts("destinations");
        let id = store.upsert_calendar("a", "/mine", "Mine", "", false, false)?;
        let other = store.upsert_calendar("b", "/other", "Other", "", false, false)?;
        let shared = store.upsert_calendar("standalone", "/shared", "Shared", "", true, false)?;
        let mut inv = parse(REQ).unwrap();
        inv.receiving_account = "a".into();
        store.put_event(other, "copy", "1", REQ)?;
        store.put_event(id, "different", "1", &REQ.replace("UID:inv1", "UID:other"))?;
        let targets = destinations(&cfg, &store, "a", &inv.uid)?;
        assert!(matches!(targets.as_slice(), [(c, None)] if c.id == id));
        store.put_event(shared, "copy", "1", REQ)?;
        store.put_event(id, "copy", "1", &REQ.replace("Board meeting", "Saved title"))?;
        let targets = destinations(&cfg, &store, "a", &inv.uid)?;
        assert_eq!(targets.len(), 2);
        assert!(targets.iter().all(|(c, o)| (c.id == id || c.id == shared) && o.is_some()));
        let (cal, obj) = targets.iter().find(|(c, _)| c.id == id).unwrap();
        let obj = obj.as_ref().unwrap();
        assert_eq!(saved_occurrence(&inv, obj, Tz::UTC).unwrap().summary, "Saved title");
        assert!(!can_update(&inv, cal, obj));
        let me = Addr { name: None, email: "me@a.example".into() };
        let err = crate::send::block_on(save_from_preview(&cfg, &paths, &inv, "a", &me, cal, None)).unwrap_err();
        assert!(err.to_string().contains("calendar changed"));
        let newer = parse(&REQ.replace("SEQUENCE:0", "SEQUENCE:1")).unwrap();
        assert!(can_update(&newer, cal, obj));
        Ok(())
    }

    #[test]
    fn opens_the_rescheduled_occurrence_by_its_original_slot() {
        let master = REQ.replace("SUMMARY:Board meeting", "RRULE:FREQ=WEEKLY;COUNT=3\r\nSUMMARY:Board meeting");
        let moved = REQ.replace("DTSTART:", "RECURRENCE-ID:20261217T220000Z\r\nDTSTART:")
            .replace("20261210", "20261219").replace("Board meeting", "Moved");
        let inv = parse(&moved).unwrap();
        let mut ical = calendar::parse_ical(&master).unwrap();
        ical.children.push(inv.ical.children_named("VEVENT").next().unwrap().clone());
        let object = Object { graph: Default::default(), id: 1, calendar: 1, url: String::new(), etag: String::new(), ical };
        let occ = saved_occurrence(&inv, &object, Tz::UTC).unwrap();
        assert_eq!(occ.summary, "Moved");
        assert_eq!(occ.start, inv.start.unwrap());
    }

    #[test]
    fn reply_creates_only_the_senders_occurrence_exception() -> Result<()> {
        let text = REQ.replace("SUMMARY:Board meeting", "RRULE:FREQ=WEEKLY;COUNT=3\r\nSUMMARY:Board meeting");
        let o = Object { graph: Default::default(), id: 1, calendar: 1, url: "event".into(), etag: "1".into(), ical: ical::parse(&text).unwrap() };
        let part = REQ.replace("METHOD:REQUEST", "METHOD:REPLY")
            .replace("SUMMARY:", "RECURRENCE-ID:20261217T220000Z\r\nSUMMARY:")
            .replace("PARTSTAT=ACCEPTED:mailto:bob", "PARTSTAT=DECLINED:mailto:bob")
            .replace("PARTSTAT=NEEDS-ACTION:mailto:me", "PARTSTAT=DECLINED:mailto:me");
        let mail = invitation_mail("reply@x", "bob@example.com", false, &[&part]);
        let inv = find(&mail, "a").unwrap();
        let (root, _) = reply_update(&o, &inv, inv.sender.as_deref().unwrap())?;
        let events: Vec<_> = root.children_named("VEVENT").collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], o.ical.children_named("VEVENT").next().unwrap());
        assert_eq!(events[1].text("RECURRENCE-ID"), "20261217T220000Z");
        assert_eq!(events[1].text("DTEND"), "20261217T230000Z");
        assert_eq!(my_partstat(events[1], "bob@example.com").as_deref(), Some("DECLINED"));
        assert_eq!(my_partstat(events[1], "me@gmail.example").as_deref(), Some("NEEDS-ACTION"));
        let o = Object { ical: root.clone(), ..o };
        assert_eq!(reply_update(&o, &inv, "bob@example.com")?.0, root);
        for invalid in [part.replace("20261217T220000Z", "invalid"), part.replace("20261217T220000Z", "20261218T220000Z"), part.replace("SEQUENCE:0", "SEQUENCE:2")] {
            assert!(reply_update(&o, &parse(&invalid).unwrap(), "bob@example.com").is_err());
        }
        Ok(())
    }

    #[test]
    fn migration_preserves_handled_mail_and_rechecks_calendar_ownership() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
        let store = Store::open(&paths)?;
        let id = store.upsert_calendar("a", "/before", "Before", "", false, false)?;
        drop(store);
        rusqlite::Connection::open(paths.db())?.execute_batch(
            "ALTER TABLE calendars DROP COLUMN delegated;
             DROP TABLE applied;
             CREATE TABLE applied (file TEXT PRIMARY KEY);
             INSERT INTO applied VALUES (''), ('old.ics');"
        )?;
        let store = Store::open(&paths)?;
        let cfg: Config = toml::from_str("")?;
        assert!(store.applied()?.contains("old.ics") && store.applied()?.contains(""));
        assert!(!eligible(&cfg, &calendar::calendars(&store)?[0], "a"));
        assert_eq!(store.upsert_calendar("a", "/before", "Before", "", false, false)?, id);
        assert!(eligible(&cfg, &calendar::calendars(&store)?[0], "a"));
        Ok(())
    }

    #[test]
    fn auto_apply_retries_and_records_terminal_outcomes() -> Result<()> {
        let (mut cfg, paths, mut store) = two_accounts("retry");
        cfg.calendar.auto_apply = true;
        cfg.accounts[1].cal.as_mut().unwrap().mail_accounts.push("a".into());
        let run = || crate::send::block_on(auto_apply(&cfg, &paths));
        let state = |file: &str| -> rusqlite::Result<(String, i64, String)> {
            rusqlite::Connection::open(paths.db())?.query_row("SELECT outcome, tries, reason FROM applied WHERE file=?1", [file],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        };
        std::fs::create_dir_all(paths.invites())?;
        std::fs::write(paths.invites().join("old.ics"), REQ)?;
        run()?;
        assert_eq!(state("old.ics")?.0, "baseline");
        let cal = store.upsert_calendar("b", "/associated", "Associated", "", false, false)?;
        let old = REQ.replace("alice@example.com", "me@a.example");
        store.put_event(cal, "event", "1", &old)?;
        let response = old.replace("METHOD:REQUEST", "METHOD:REPLY").replace("PARTSTAT=ACCEPTED:mailto:bob", "PARTSTAT=DECLINED:mailto:bob");
        receive(&mut store, "a", "INBOX", Some("inbox"), 10, &invitation_mail("retry@x", "bob@example.com", true, &[&response]));
        let name = queued(&paths, &store, "a", "retry@x")[0].0.clone();
        // This account has no calendar transport. A write fails before any request.
        run()?;
        assert_eq!(state(&name)?.0, "retry");
        assert_eq!(state(&name)?.1, 1);
        // A concurrent calendar sync brings in the same answer. The retry is now idempotent.
        store.put_event(cal, "event", "2", &old.replace("PARTSTAT=ACCEPTED:mailto:bob", "PARTSTAT=DECLINED:mailto:bob"))?;
        assert_eq!(run()?.len(), 1);
        assert_eq!(state(&name)?.0, "applied");
        assert!(run()?.is_empty());
        std::fs::create_dir(paths.invites().join("unreadable.ics"))?;
        for _ in 0..6 { run()?; }
        let (outcome, tries, reason) = state("unreadable.ics")?;
        assert_eq!((outcome.as_str(), tries), ("failed", 5));
        assert!(reason.contains("Cannot read"));
        Ok(())
    }

    #[test]
    fn only_the_organizer_advances_a_stored_sequence() -> Result<()> {
        let (cfg, paths, _) = two_accounts("sequence");
        let mut ev = ical::parse(REQ).unwrap().children_named("VEVENT").next().unwrap().clone();
        ev.set_raw("SEQUENCE", &[], "7");
        calendar::advance_if_organizer(&mut ev, cfg.account("a")?, &paths)?;
        assert_eq!(sequence(&ev)?, 7);
        ev.set_raw("ORGANIZER", &[], "mailto:me@a.example");
        calendar::advance_if_organizer(&mut ev, cfg.account("a")?, &paths)?;
        assert_eq!(sequence(&ev)?, 8);
        let o = Object { graph: Default::default(), id: 1, calendar: 1, url: "event".into(), etag: "1".into(), ical: ical::parse(&REQ.replace("SEQUENCE:0", "SEQUENCE:7")).unwrap() };
        assert!(current_revision(&parse(&REQ.replace("SEQUENCE:0", "SEQUENCE:8")).unwrap(), &o, true)?);
        assert!(!current_revision(&parse(REQ).unwrap(), &o, false)?);
        Ok(())
    }

    #[test]
    fn preview_closed_events_in_an_unterminated_calendar() {
        let exception = "BEGIN:VEVENT\r\nUID:inv1\r\nRECURRENCE-ID:20261217T220000Z\r\nSUMMARY:Changed occurrence\r\nEND:VEVENT\r\n";
        let unfinished = REQ.replace("END:VCALENDAR\r\n", exception);
        let mail = |parts: &[&str]| invitation_mail("preview", "alice@example.com", false, parts);
        let raw = mail(&[&unfinished]);
        let Some(InvitationPreview::Incomplete(inv)) = preview(&raw, "work") else { panic!("expected an incomplete invitation") };
        assert_eq!(inv.summary, "Board meeting");
        assert_eq!(inv.receiving_account, "work");
        assert_eq!(inv.ical.children_named("VEVENT").count(), 2);
        assert!(find(&raw, "work").is_none());

        let complete = REQ.replace("Board meeting", "Complete invitation");
        let Some(InvitationPreview::Complete(inv)) = preview(&mail(&[&unfinished, &complete]), "work") else {
            panic!("expected the complete invitation");
        };
        assert_eq!(inv.summary, "Complete invitation");
        assert!(preview(&mail(&[REQ.split("END:VALARM").next().unwrap()]), "work").is_none());
    }

    #[test]
    fn reads_an_invitation() {
        let mail = format!("From: Alice <alice@example.com>\r\nTo: me@gmail.example\r\nSubject: Invitation\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nCome.\r\n--b\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n{REQ}--b--\r\n");
        let i = find(mail.as_bytes(), "work").unwrap();
        assert_eq!(i.method, "REQUEST");
        assert_eq!(i.summary, "Board meeting");
        assert_eq!(i.organizer.as_ref().unwrap().email, "alice@example.com");
        assert_eq!(i.attendees.len(), 2);
        assert_eq!(i.attendees[1].status(), "accepted");
        assert!(i.start.is_some());
    }

    #[test]
    fn answers_and_people() {
        let mut root = ical::parse(REQ).unwrap();
        set_partstat(&mut root, "ME@gmail.example", "ACCEPTED");
        let ev = root.children_named("VEVENT").next().unwrap();
        let me = ev.all("ATTENDEE").find(|p| p.value.contains("me@")).unwrap();
        assert_eq!(Component::param(me, "PARTSTAT"), Some("ACCEPTED"));
        assert_eq!(Component::param(me, "RSVP"), None);
        // Strip private alarms and application metadata before sending.
        let mut ev2 = ev.clone();
        ev2.set_raw(X_ACCOUNT, &[], "gmail");
        let out = itip_event(&ev2);
        assert!(out.children.is_empty() && out.get(X_ACCOUNT).is_none());
        // Preserve attendee responses when the organizer edits the meeting.
        let mut e = ev.clone();
        let from = Addr { name: Some("Alex".into()), email: "alex@primary.example".into() };
        set_people(&mut e, "primary", &from, &[Addr { name: None, email: "bob@example.com".into() }, Addr { name: Some("Carol".into()), email: "carol@example.com".into() }]);
        let (org, att) = people(&e);
        assert_eq!(org.unwrap().email, "alex@primary.example");
        assert_eq!(att.iter().map(|p| (p.email.as_str(), p.status())).collect::<Vec<_>>(), vec![
            ("alex@primary.example", "accepted"),
            ("bob@example.com", "accepted"),
            ("carol@example.com", "no answer yet")
        ]);
        assert_eq!(e.text(X_ACCOUNT), "primary");
    }

    #[test]
    fn imip_message() {
        let make = |cfg: &Config| build(cfg, "primary", &Addr { name: Some("Me".into()), email: "me@gmail.example".into() },
            &[Addr { name: None, email: "alice@example.com".into() }], "Accepted: Board meeting", "ok", REQ, "REPLY").unwrap();
        let b = make(&toml::from_str("").unwrap());
        assert!(String::from_utf8_lossy(&b.message).contains("\r\nUser-Agent: Thurn\r\n"));
        let private = make(&toml::from_str("[compose]\nuser_agent = false").unwrap());
        assert!(!String::from_utf8_lossy(&private.message).contains("User-Agent:"));
        let m = mail_parser::MessageParser::default().parse(&b.message).unwrap();
        assert_eq!(m.from().unwrap().first().unwrap().address().unwrap(), "me@gmail.example");
        let raw = String::from_utf8_lossy(&b.message).to_string();
        assert!(raw.contains("text/calendar") && raw.contains("method=\"REPLY\"") || raw.contains("method=REPLY"), "{raw}");
        assert_eq!(b.recipients, vec!["alice@example.com"]);
        assert!(raw.contains("text/html") && raw.contains("text/plain"), "{raw}");
    }

    #[test]
    fn free_busy_periods() {
        let ics = "BEGIN:VCALENDAR\r\nMETHOD:REPLY\r\nBEGIN:VFREEBUSY\r\nFREEBUSY;FBTYPE=BUSY:20261210T100000Z/20261210T110000Z,20261210T150000Z/PT30M\r\nFREEBUSY;FBTYPE=BUSY-TENTATIVE:20261210T120000Z/PT1H\r\nFREEBUSY;FBTYPE=FREE:20261210T130000Z/PT1H\r\nEND:VFREEBUSY\r\nEND:VCALENDAR\r\n";
        let b = busy_times(ics).unwrap();
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].end.duration_since(b[0].start), SignedDuration::from_hours(1));
        assert_eq!(b[1].kind, "BUSY-TENTATIVE");
        assert_eq!(b[2].end.duration_since(b[2].start), SignedDuration::from_mins(30));
        assert!(busy_times("").is_none());
    }

    #[test]
    fn room_change_keeps_local_reminders_and_reply_omits_them() -> Result<()> {
        let (cfg, paths, store) = two_accounts("personal-reminders");
        crate::store::local_pim::create_calendar(&paths, "Home", "")?;
        let cal = calendar::visible_calendars(&store, &cfg)?.remove(0);
        let request = REQ.replace("me@gmail.example", "me@a.example")
            .replace("SUMMARY:", "RRULE:FREQ=WEEKLY;COUNT=4\r\nSUMMARY:");
        let mut old = ical::parse(&request.replace("-PT10M", "-P1D")).unwrap();
        old.remove("METHOD");
        let master = &old.children[0];
        let (start, len) = calendar::span(master).unwrap();
        let slot = |i: i64| calendar::key(start) + i * 7 * 86400;
        let mut muted = one_time(master, slot(1), len)?;
        muted.children.clear();
        let mut moved = one_time(master, slot(2), len)?;
        moved.children[0].set_raw("TRIGGER", &[], "-PT5M");
        moved.set_raw("DTSTART", &[], "20261224T210000Z");
        old.children.extend([muted, moved]);
        crate::store::local_pim::save_event(&paths, &cal, None, &old)?;
        let mut updated = ical::parse(&request.replace("-PT10M", "-PT15M").replace("SEQUENCE:0", "SEQUENCE:1")).unwrap();
        updated.children[0].set_text("LOCATION", "New room");
        let mut changed = one_time(&updated.children[0], slot(2), len)?;
        changed.set_raw("DTSTART", &[], "20261224T200000Z");
        updated.children.push(changed);
        let apply = |root: &Component| -> Result<Component> {
            let mut inv = parse(&root.to_string()).unwrap();
            inv.receiving_account = "a".into();
            let me = Addr { email: "me@a.example".into(), name: None };
            crate::send::block_on(accept_into(&cfg, &paths, &inv, "a", &me, &cal, None, ""))?;
            Ok(selected_event(&cfg, &store, &inv, cal.id)?.0.ical)
        };
        let saved = apply(&updated)?;
        let alarm = |key| saved.children_named("VEVENT").find(|e| instance_of(e) == key).unwrap()
            .children_named("VALARM").map(|a| a.text("TRIGGER")).collect::<Vec<_>>();
        assert_eq!(alarm(None), ["-P1D"]);
        assert!(alarm(Some(slot(1))).is_empty());
        assert_eq!(alarm(Some(slot(2))), ["-PT5M"]);
        assert!(saved.children_named("VEVENT").all(|e| e.text("LOCATION") == "New room"));
        assert!(saved.to_string().contains("DTSTART:20261224T200000Z"));
        for method in ["REPLY", "REQUEST"] {
            let events = saved.children_named("VEVENT").map(itip_event).collect();
            assert!(!itip(method, &saved, events).to_string().contains("VALARM"));
        }
        updated.children = vec![one_time(&updated.children[0], slot(3), len)?];
        let single = apply(&updated)?;
        let added = single.children_named("VEVENT").find(|e| instance_of(e) == Some(slot(3))).unwrap();
        assert_eq!(added.children[0].text("TRIGGER"), "-P1D");
        Ok(())
    }

    #[test]
    fn series_updates_preserve_personal_alarms_and_muted_slots() -> Result<()> {
        let request = REQ.replace("SUMMARY:", "RRULE:FREQ=WEEKLY;COUNT=4\r\nSUMMARY:");
        let mut old = Object { graph: Default::default(), id: 1, calendar: 1, url: "url".into(), etag: "1".into(),
            ical: ical::parse(&request.replace("-PT10M", "-P1D")).unwrap() };
        let m = old.ical.children[0].clone();
        let (start, len) = calendar::span(&m).unwrap();
        let slot = |i: i64| calendar::key(start) + i * 7 * 86400;
        let mut muted = one_time(&m, slot(1), len)?;
        muted.children.clear();
        set_answer(&mut muted, "me@gmail.example", "ACCEPTED");
        let mut moved = one_time(&m, slot(2), len)?;
        moved.set_text("SUMMARY", "Old organizer exception");
        old.ical.children.extend([muted, moved, one_time(&m, slot(3), len)?]);
        let mut full = ical::parse(&request.replace("Board meeting", "Updated").replace("COUNT=4", "COUNT=3")).unwrap();
        keep_personal(&old, &mut full, "inv1", "me@gmail.example", true)?;
        assert_eq!(full.children.len(), 2);
        assert_eq!(full.children[0].children[0].text("TRIGGER"), "-P1D");
        assert_eq!(full.children[1].text("SUMMARY"), "Updated");
        assert_eq!(my_partstat(&full.children[1], "me@gmail.example").as_deref(), Some("ACCEPTED"));
        assert!(full.children[1].children.is_empty());
        assert!(itip_event(&full.children[0]).children.is_empty());
        let mut changes = Component::new("VCALENDAR");
        changes.children = vec![one_time(&m, slot(1), len)?, one_time(&m, slot(0), len)?];
        changes.children[1].children.clear();
        keep_personal(&old, &mut changes, "inv1", "me@gmail.example", false)?;
        assert!(changes.children[0].children.is_empty());
        assert_eq!(changes.children[1].children[0].text("TRIGGER"), "-P1D");
        Ok(())
    }

    #[test]
    fn updates_keep_answers_unless_moved() {
        let mut old = ical::parse(REQ).unwrap();
        set_partstat(&mut old, "me@gmail.example", "ACCEPTED");
        let old = Object { graph: Default::default(), id: 1, calendar: 1, url: "url".into(), etag: "1".into(), ical: old };
        // Renaming an event alone preserves the recipient's response.
        let mut new = ical::parse(&REQ.replace("Board meeting", "Board meeting (agenda)")).unwrap();
        keep_personal(&old, &mut new, "inv1", "me@gmail.example", true).unwrap();
        assert_eq!(my_partstat(new.children_named("VEVENT").next().unwrap(), "me@gmail.example").as_deref(), Some("ACCEPTED"));
        // A time change calls for a new response.
        let mut moved = ical::parse(&REQ.replace("20261210T220000Z", "20261211T220000Z")).unwrap();
        keep_personal(&old, &mut moved, "inv1", "me@gmail.example", true).unwrap();
        assert_eq!(my_partstat(moved.children_named("VEVENT").next().unwrap(), "me@gmail.example").as_deref(), Some("NEEDS-ACTION"));
    }

    #[test]
    fn html_part() {
        let h = html_of("Me has accepted this invitation:\n\nBoard <meeting>\nWed 10 Dec\n\nsee you");
        assert!(h.contains("<b style=\"font-size:120%\">Board &lt;meeting&gt;</b><br>Wed 10 Dec"), "{h}");
    }
}

#[cfg(test)]
mod elsewhere_tests {
    use super::*;

    /// Track responses independently when two identities hold copies of the same invitation.
    #[test]
    fn two_of_your_addresses() {
        let dir = std::env::temp_dir().join(format!("thurn-test-{}-elsewhere", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.join("data") };
        let acct = |n: &str, a: &str| format!("[[account]]\nname = \"{n}\"\n[[account.identity]]\naddress = \"{a}\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"p\"\n[account.cal]\n");
        std::fs::write(&paths.config_file, acct("home", "alex@home.example") + &acct("work", "alex@work.example")).unwrap();
        let cfg = Config::load(&paths.config_file).unwrap();
        let when = (Timestamp::now() + SignedDuration::from_hours(24 * 7)).strftime("%Y%m%dT150000Z").to_string();
        let ev = |first: &str, second: &str| {
            format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:dup1\r\nSUMMARY:Call\r\nDTSTART:{when}\r\nDURATION:PT1H\r\nORGANIZER:mailto:boss@x.example\r\n{first}\r\n{second}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
        };
        let accepted_home = "ATTENDEE;PARTSTAT=ACCEPTED:mailto:alex@home.example";
        let open_work = "ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:alex@work.example";
        {
            let s = Store::open(&paths).unwrap();
            let c1 = s.upsert_calendar("home", "https://x/home/", "home", "", false, false).unwrap();
            let c2 = s.upsert_calendar("work", "https://x/work/", "work", "", false, false).unwrap();
            s.put_event(c1, "https://x/home/1.ics", "e1", &ev(accepted_home, open_work)).unwrap();
            s.put_event(c2, "https://x/work/1.ics", "e2", &ev(open_work, accepted_home)).unwrap();
        }
        // The first pass establishes a baseline for later external changes.
        assert!(answered_elsewhere(&cfg, &paths).unwrap().is_empty());
        assert!(answered_elsewhere(&cfg, &paths).unwrap().is_empty(), "two copies for two addresses are not a change");
        // Simulate a response recorded on another device.
        {
            let s = Store::open(&paths).unwrap();
            let c2 = s.upsert_calendar("work", "https://x/work/", "work", "", false, false).unwrap();
            s.put_event(c2, "https://x/work/1.ics", "e3", &ev(&open_work.replace("NEEDS-ACTION", "ACCEPTED"), accepted_home)).unwrap();
        }
        let found = answered_elsewhere(&cfg, &paths).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].email.as_str(), found[0].partstat.as_str()), ("alex@work.example", "ACCEPTED"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
