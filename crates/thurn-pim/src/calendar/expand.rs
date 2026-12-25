use super::*;

/// Every occurrence of `objects` overlapping [from, to), in `from`'s time
/// zone, sorted by start.
pub fn occurrences(objects: &[Object], from: CalendarTime, to: CalendarTime) -> Vec<Occurrence> {
    filtered_occurrences(objects, from, to, |_, _, _| true)
}

/// An agenda excludes cancelled meetings and invitations the user declined.
/// Keep excluded exceptions in the expansion so the old slot stays suppressed.
pub fn agenda(objects: &[Object], calendars: &[Calendar], cfg: &Config, from: CalendarTime, to: CalendarTime) -> Vec<Occurrence> {
    filtered_occurrences(objects, from, to, |id, event, master| {
        calendars.iter().find(|c| c.id == id).is_some_and(|c| attending(cfg, &c.account, event, master))
    })
}

/// Locate a linked event by identity, even when an exception moved outside
/// the original week. A missing, ambiguous or cancelled meeting leaves the task alone.
pub fn linked_start(objects: &[Object], link: &MeetingDeadline, cfg: &Config, c: &Calendar) -> Option<Timestamp> {
    if c.id != link.calendar || link.uid.is_empty() { return None; }
    let mut candidates = objects.iter().filter(|o| o.calendar == c.id)
        .flat_map(|o| o.ical.children_named("VEVENT").map(move |e| (o, e)))
        .filter(|(_, e)| e.text("UID") == link.uid && match e.get("RECURRENCE-ID") {
            Some(prop) => when(prop).is_some_and(|v| Some(key(v)) == link.instance),
            None => link.instance.is_none(),
        });
    if let Some((o, e)) = candidates.next() {
        if candidates.next().is_some() || !attending(cfg, &c.account, e, o.ical.master(Some(&link.uid))) { return None; }
        let (start, len) = span(e)?;
        let occ = occurrence(o, e, start, len, Tz::LOCAL, link.instance.is_some())?;
        return (!link.timed || !occ.all_day).then_some(occ.start.instant);
    }
    // A previously moved exception can be restored to the original occurrence.
    let at = Timestamp::from_second(link.instance?).ok()?;
    let from = Tz::LOCAL.display(at.checked_sub(48.hours()).ok()?);
    let to = Tz::LOCAL.display(at.checked_add(48.hours()).ok()?);
    let mut matches = agenda(objects, std::slice::from_ref(c), cfg, from, to).into_iter()
        .filter(|o| o.uid == link.uid && o.instance == link.instance && (!link.timed || !o.all_day));
    let occ = matches.next()?;
    matches.next().is_none().then_some(occ.start.instant)
}

fn attending(cfg: &Config, account: &str, event: &Component, master: Option<&Component>) -> bool {
    let status = event.get("STATUS").or_else(|| master?.get("STATUS"));
    if status.is_some_and(|p| p.value.eq_ignore_ascii_case("CANCELLED")) { return false; }
    if let Some((_, me)) = crate::invite::identity_in(cfg, event, account)
        .or_else(|| crate::invite::identity_in(cfg, master?, account))
        && crate::invite::my_partstat(event, &me.email).or_else(|| crate::invite::my_partstat(master?, &me.email))
            .is_some_and(|s| s.eq_ignore_ascii_case("DECLINED")) { return false; }
    true
}

fn filtered_occurrences(objects: &[Object], from: CalendarTime, to: CalendarTime,
                        include: impl Fn(i64, &Component, Option<&Component>) -> bool) -> Vec<Occurrence> {
    let tz = from.zone;
    let mut out = vec![];
    for o in objects {
        let budget = Budget::new();
        // A subscription feed may contain multiple unrelated series in one object.
        for mine in by_uid(o) {
            let master = mine.iter().find(|e| e.get("RECURRENCE-ID").is_none()).copied();
            let overrides: Vec<(i64, &Component)> =
                mine.iter().filter_map(|e| Some((key(when(e.get("RECURRENCE-ID")?)?), *e))).collect();
            if let Some(m) = master && include(o.calendar, m, None) {
                expand(o, m, &overrides, from, to, tz, &budget, &mut out);
            }
            for (k, e) in &overrides {
                if !include(o.calendar, e, master) { continue; }
                // Keep the key in overrides to suppress the original time slot.
                if master.is_some() && e.get("STATUS").is_some_and(|p| p.value.eq_ignore_ascii_case("CANCELLED")) { continue; }
                if let Some((start, len)) = span(e) {
                    let Some(mut occ) = occurrence(o, e, start, len, tz, true) else { continue };
                    occ.instance = Some(*k);
                    if let Some(m) = master {
                        occ.rrule = m.get("RRULE").map(|p| p.value.clone());
                        if e.get("CLASS").is_none() {
                            occ.private = private_event(m);
                        }
                    }
                    if occ.start < to && (occ.end > from || occ.start >= from) {
                        out.push(occ);
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| (a.start, !a.all_day, &a.summary).cmp(&(b.start, !b.all_day, &b.summary)));
    out
}

#[derive(Clone, Copy)]
enum Trigger {
    Relative { offset: SignedDuration, from_end: bool },
    Absolute(When),
}

impl Trigger {
    fn time(self, start: CalendarTime, end: CalendarTime) -> Option<CalendarTime> {
        match self {
            Self::Relative { offset, from_end } => {
                let base = if from_end { end } else { start };
                base.checked_add(offset)
            }
            Self::Absolute(w) => Some(in_tz(w, start.zone)),
        }
    }
}

/// Alarms honoured per event. Each one may expand the whole series again.
const MAX_ALARMS: usize = 16;

fn alarms(e: &Component) -> Vec<Trigger> {
    e.children_named("VALARM").take(MAX_ALARMS).filter_map(|a| {
        let t = a.get("TRIGGER")?;
        if Component::param(t, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE-TIME")) {
            return when(t).map(Trigger::Absolute);
        }
        Some(Trigger::Relative {
            offset: parse_duration(&t.value)?,
            from_end: Component::param(t, "RELATED").is_some_and(|v| v.eq_ignore_ascii_case("END")),
        })
    }).collect()
}

/// Only explicit task alarms. Relative alarms require the named anchor.
pub(super) fn task_triggers(t: &Component) -> impl Iterator<Item = Timestamp> + '_ {
    alarms(t).into_iter().filter_map(|alarm| match alarm {
        Trigger::Absolute(w) => Some(in_tz(w, Tz::LOCAL).instant),
        Trigger::Relative { offset, from_end } => {
            let base = when(t.get(if from_end { "DUE" } else { "DTSTART" })?)?;
            Some(in_tz(base, Tz::LOCAL).checked_add(offset)?.instant)
        }
    })
}

fn is_meeting_link(raw: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(raw) else { return false };
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() { return false; }
    let host = u.host_str().unwrap_or("");
    match host {
        "meet.google.com" => u.path().len() > 1,
        "teams.microsoft.com" | "teams.live.com" => u.path().starts_with("/l/meetup-join/") || u.path().starts_with("/meet/"),
        _ if host == "zoom.us" || host.ends_with(".zoom.us") || host == "zoomgov.com" || host.ends_with(".zoomgov.com") =>
            ["/j/", "/my/", "/wc/"].iter().any(|prefix| u.path().starts_with(prefix)),
        _ => false,
    }
}

fn private_event(e: &Component) -> bool {
    matches!(e.text("CLASS").to_ascii_uppercase().as_str(), "PRIVATE" | "CONFIDENTIAL")
}

pub(super) fn occurrence(o: &Object, e: &Component, start: When, len: SignedDuration, tz: Tz, recurring: bool) -> Option<Occurrence> {
    let s = in_tz(start, tz);
    let end = match start {
        When::Date(d) => {
            let after = d.checked_add(SignedDuration::from_hours((len.as_hours() / 24).max(1) * 24)).ok()?;
            in_tz(When::date(after)?, tz)
        }
        When::At(t, _) => tz.display(t.checked_add(len).ok()?),
    };
    let al = alarms(e);
    let alerts = al.iter().filter_map(|a| a.time(s, end)).collect();
    let alert = al.iter().find_map(|a| match a {
        Trigger::Relative { .. } => Some((s - a.time(s, end)?).as_mins()),
        Trigger::Absolute(_) => None,
    });
    let mut description = e.text("DESCRIPTION");
    let mut body_links = e.text("X-THURN-BODY-LINKS");
    let mut labels: Vec<String> = serde_json::from_str(&e.text("X-THURN-LINK-LABELS")).unwrap_or_default();
    if let Some(alt) = e.all("X-ALT-DESC").find(|p| Component::param(p, "FMTTYPE").is_some_and(|v| v.eq_ignore_ascii_case("text/html"))) {
        let rich = thurn_render::html_to_text(&thurn_ical::vcard::unescape(&alt.value), 100);
        if description.is_empty() { description = rich.plain_text(); }
        if body_links.is_empty() {
            labels = rich.links.iter().map(|l| l.text.clone()).collect();
            body_links = rich.links.iter().map(|l| format!("[{}] {}", l.n, l.url)).collect::<Vec<_>>().join("\n");
        }
    }
    let mut conference_links: Vec<String> = e.all("CONFERENCE").chain(e.all("X-GOOGLE-CONFERENCE"))
        .map(|p| thurn_ical::vcard::unescape(&p.value)).collect();
    // Many invitations have only an HTML anchor or a written-out join URL.
    for text in [&body_links, &description, &e.text("LOCATION"), &e.text("URL")] {
        for (start, end) in thurn_render::links::find_in_text(text) {
            let raw = &text[start..end];
            if is_meeting_link(&thurn_render::links::inspect(0, "", raw).target) && !conference_links.iter().any(|u| u == raw) {
                conference_links.push(raw.to_owned());
            }
        }
    }
    let mut details = Vec::new();
    let dial = e.text("X-THURN-DIAL-IN");
    if !dial.is_empty() { details.push(dial); }
    let mut lines = description.lines().map(str::trim).filter(|s| !s.is_empty()).peekable();
    while let Some(line) = lines.next() {
        if let Some((label, value)) = line.split_once(':')
            && matches!(label.trim().to_ascii_lowercase().as_str(), "meeting id" | "conference id" | "phone conference id" | "passcode" | "meeting passcode" | "meeting password" | "dial-in") {
            let value = if value.trim().is_empty() { lines.peek().copied().unwrap_or("") } else { value.trim() };
            if !value.is_empty() { details.push(format!("{}: {value}", label.trim())); }
        }
    }
    let body_links = body_links.lines().enumerate().filter_map(|(i, line)| {
        let (_, uri) = line.split_once(' ')?;
        Some(thurn_render::links::inspect(i + 1, labels.get(i).map(String::as_str).unwrap_or(""), uri))
    }).collect();
    Some(Occurrence {
        calendar: o.calendar,
        url: o.url.clone(),
        uid: e.text("UID"),
        summary: Some(e.text("SUMMARY")).filter(|x| !x.trim().is_empty()).unwrap_or_else(|| "(no title)".into()),
        location: e.text("LOCATION"),
        description,
        start: s,
        end,
        all_day: matches!(start, When::Date(_)),
        recurring,
        instance: None,
        rrule: e.get("RRULE").map(|p| p.value.clone()),
        meeting: e.get("ATTENDEE").is_some(),
        tzid: e.get("DTSTART").and_then(tzid_of),
        alerts,
        alert,
        link: e.text("URL"),
        busy: !e.text("TRANSP").eq_ignore_ascii_case("TRANSPARENT"),
        private: private_event(e),
        conference_links,
        body_links,
        call_details: details.join("\n"),
        exchange_files: e.text("X-THURN-EXCHANGE-FILES"),
        exchange_event_id: e.text(crate::graph_calendar::X_GRAPH_ID),
        exchange_attachments: serde_json::from_str(&e.text(crate::graph_calendar::ATTACHMENT_DATA)).ok(),
        outlook_url: e.text("X-THURN-OUTLOOK-URL"),
        attachments: e
            .all("ATTACH")
            .map(|p| {
                let name = Component::param(p, "FILENAME").or(Component::param(p, "X-FILENAME")).map(str::to_string);
                if Component::param(p, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("BINARY")) {
                    (name.unwrap_or_else(|| "attachment".into()), "inline".into())
                } else {
                    (name.unwrap_or_else(|| p.value.rsplit('/').next().unwrap_or("link").to_string()), p.value.clone())
                }
            })
            .collect(),
    })
}

/// Return each alarm whose trigger falls in (since, now], in the display time zone.
pub fn due_reminders(o: &Object, account: &str, cfg: &Config, fallback: Option<i64>, since: CalendarTime, now: CalendarTime) -> Vec<(Occurrence, CalendarTime)> {
    let budget = Budget::new();
    let mut due = Vec::new();
    for mine in by_uid(o) {
        for &event in &mine {
            let instance = event.get("RECURRENCE-ID").and_then(when_of);
            let master = if instance.is_some() {
                mine.iter().copied().find(|e| e.get("RECURRENCE-ID").is_none())
            } else { Some(event) };
            if !attending(cfg, account, event, master) { continue; }
            let Some((start, len)) = span(event) else { continue };
            let mut triggers = alarms(event);
            if triggers.is_empty() && matches!(start, When::At(..))
                && let Some(offset) = fallback.filter(|m| *m >= 0).and_then(SignedDuration::try_from_mins) {
                triggers.push(Trigger::Relative { offset: -offset, from_end: false });
            }
            if triggers.is_empty() { continue }
            let overrides: Vec<_> = mine.iter().copied()
                .filter_map(|e| Some((when_of(e.get("RECURRENCE-ID")?)?, e))).collect();
            for trigger in triggers {
                let mut candidates = Vec::new();
                let recurring = event.get("RRULE").is_some() || event.get("RDATE").is_some();
                if instance.is_some() || !recurring || matches!(trigger, Trigger::Absolute(_)) {
                    // An absolute master alarm belongs to the first slot and fires only once.
                    if recurring && instance.is_none() && (overrides.iter().any(|(k, _)| *k == key(start))
                        || event.all("EXDATE").flat_map(stamps).any(|w| key(w) == key(start))) { continue }
                    if let Some(mut occ) = occurrence(o, event, start, len, now.zone, recurring || instance.is_some()) {
                        occ.instance = instance.or_else(|| recurring.then(|| key(start)));
                        candidates.push(occ);
                    }
                } else if let Trigger::Relative { offset, from_end } = trigger {
                    // Search for starts that produce this trigger, however far away the event is.
                    let Some(lead) = offset.checked_add(if from_end { len } else { SignedDuration::ZERO }) else { continue };
                    let pad = if from_end && matches!(start, When::Date(_)) { SignedDuration::from_hours(48) } else { SignedDuration::ZERO };
                    let Some(lo) = since.checked_sub(lead).and_then(|t| t.checked_sub(pad)) else { continue };
                    let Some(hi) = now.checked_sub(lead).and_then(|t| t.checked_add(pad + SignedDuration::from_secs(1))) else { continue };
                    expand(o, event, &overrides, lo, hi, now.zone, &budget, &mut candidates);
                }
                for occ in candidates {
                    if let Some(at) = trigger.time(occ.start, occ.end) && since < at && at <= now {
                        due.push((occ, at));
                    }
                }
            }
        }
    }
    due
}

/// The object's events grouped by UID, in order of first appearance.
fn by_uid(o: &Object) -> Vec<Vec<&Component>> {
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut groups: Vec<Vec<&Component>> = Vec::new();
    for e in o.ical.children_named("VEVENT") {
        let i = *index.entry(e.text("UID")).or_insert_with(|| { groups.push(Vec::new()); groups.len() - 1 });
        groups[i].push(e);
    }
    groups
}

/// Time allowed for expanding the recurring series of one calendar object. Real
/// objects take milliseconds. A hostile invitation or feed can hold thousands of
/// series that each start centuries ago. Once it is spent, each remaining series
/// shows only its first time, and the calendar stays responsive.
const EXPANSION_TIME: std::time::Duration = std::time::Duration::from_secs(1);

pub(super) struct Budget { deadline: std::time::Instant, warned: std::cell::Cell<bool> }

impl Budget {
    pub(super) fn new() -> Self {
        Self { deadline: std::time::Instant::now() + EXPANSION_TIME, warned: Default::default() }
    }

    fn spent(&self, o: &Object) -> bool {
        let spent = std::time::Instant::now() >= self.deadline;
        if spent && !self.warned.replace(true) {
            log::warn!(path = o.url.as_str(); "Calendar stopped expanding repeating events after {:?}", EXPANSION_TIME);
        }
        spent
    }
}

/// RDATE values honoured per event.
const MAX_RDATES: usize = 10_000;

#[allow(clippy::too_many_arguments)]
pub(super) fn expand(o: &Object, m: &Component, overrides: &[(i64, &Component)], from: CalendarTime, to: CalendarTime, tz: Tz, budget: &Budget, out: &mut Vec<Occurrence>) {
    let Some((start, len)) = span(m) else { return };
    // RFC 5545 deprecates more than one RRULE. Each one would cost a full expansion.
    let rules: Vec<&Prop> = if budget.spent(o) { vec![] } else { m.all("RRULE").take(1).collect() };
    let rdates: Vec<When> = m.all("RDATE").flat_map(stamps).take(MAX_RDATES).collect();
    if rules.is_empty() && rdates.is_empty() {
        let Some(occ) = occurrence(o, m, start, len, tz, false) else { return };
        if occ.start < to && (occ.end > from || occ.start >= from) {
            out.push(occ);
        }
        return;
    }
    // All-day keys are UTC midnight, independently of the display zone.
    let all_day = matches!(start, When::Date(_));
    let lo = Timestamp::from_second(from.instant.as_second().saturating_sub(len.as_secs()).saturating_sub(if all_day { 172800 } else { 0 }))
        .unwrap_or(Timestamp::MIN);
    let hi = Timestamp::from_second(to.instant.as_second() + if all_day { 86400 } else { 0 }).unwrap_or(Timestamp::MAX);
    let excluded: std::collections::HashSet<_> = m.all("EXDATE").flat_map(stamps).map(key)
        .chain(overrides.iter().map(|(id, _)| *id)).collect();
    let mut slots: std::collections::BTreeSet<_> = rdates.into_iter().map(When::instant).collect();
    if rules.is_empty() { slots.insert(start.instant()); }
    for r in rules {
        match recurrence::Rule::new(&r.value, start).context("invalid RRULE")
            .and_then(|rule| rule.between(lo, hi, 5001 + excluded.len())) {
            Ok(times) => slots.extend(times),
            Err(err) => {
                log::warn!("calendar: cannot expand recurrence: {err}");
                slots.insert(start.instant());
            }
        }
    }
    let mut in_window = 0;
    for at in slots {
        let k = at.as_second();
        if at < lo || at >= hi || excluded.contains(&k) { continue; }
        let w = if all_day {
            When::Date(jiff::tz::TimeZone::UTC.to_datetime(at).date())
        } else {
            When::At(at, start.zone())
        };
        let Some(mut occ) = occurrence(o, m, w, len, tz, true) else { continue };
        occ.instance = Some(k);
        if occ.start < to && (occ.end > from || occ.start >= from) {
            out.push(occ);
            in_window += 1;
            if in_window == 5000 {
                break;
            }
        }
    }
}

/// The actual master, even when its first occurrence was moved or excluded.
pub fn series_master(o: &Object, uid: &str, tz: Tz) -> Option<Occurrence> {
    let master = o.ical.master(Some(uid))?;
    let (start, len) = span(master)?;
    occurrence(o, master, start, len, tz, master.get("RRULE").is_some() || master.get("RDATE").is_some())
}

#[cfg(test)]
mod tests;
