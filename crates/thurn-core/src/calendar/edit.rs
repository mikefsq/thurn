use super::*;

#[derive(Clone, Debug, PartialEq, Default)]
pub enum Repeat {
    Never,
    Daily,
    Weekly,
    Monthly,
    Yearly,
    /// Custom recurrence rule in iCalendar RRULE syntax.
    Custom(String),
    /// Preserve the original RRULE during unrelated edits.
    #[default]
    Keep,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Alert {
    /// Preserve existing reminders during unrelated edits.
    #[default]
    Keep,
    None,
    /// Zero fires at the event start.
    Before(i64),
}

impl Repeat {
    pub fn of(rrule: Option<&str>) -> Repeat {
        let Some(r) = rrule else { return Repeat::Never };
        match r.to_ascii_uppercase().as_str() {
            "FREQ=DAILY" => Repeat::Daily,
            "FREQ=WEEKLY" => Repeat::Weekly,
            "FREQ=MONTHLY" => Repeat::Monthly,
            "FREQ=YEARLY" => Repeat::Yearly,
            _ => Repeat::Custom(r.to_string()),
        }
    }
    /// The RRULE value it stands for (None: no repeats, or keep).
    pub fn rule(&self) -> Option<String> {
        match self {
            Repeat::Daily => Some("FREQ=DAILY".into()),
            Repeat::Weekly => Some("FREQ=WEEKLY".into()),
            Repeat::Monthly => Some("FREQ=MONTHLY".into()),
            Repeat::Yearly => Some("FREQ=YEARLY".into()),
            Repeat::Custom(r) => Some(r.clone()),
            _ => None,
        }
    }
}

/// Edit times are local to `tz`, defaulting to the system zone. All-day end dates are inclusive.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Edit {
    pub summary: String,
    pub location: String,
    pub description: String,
    pub all_day: bool,
    pub start: DateTime,
    pub end: DateTime,
    pub repeat: Repeat,
    pub tz: Option<String>,
    pub alert: Alert,
    /// An absent value preserves the stored field.
    pub url: Option<String>,
    pub busy: Option<bool>,
    pub private: Option<bool>,
    /// Files to attach (name, content type, bytes), inline in the event.
    pub attach: Vec<(String, String, Vec<u8>)>,
    /// Remove attachments by their displayed names.
    pub detach: Vec<String>,
}

pub(crate) fn utc_stamp(t: Timestamp) -> String { t.strftime("%Y%m%dT%H%M%SZ").to_string() }
pub(crate) fn stamp_now() -> String { utc_stamp(Timestamp::now()) }

/// Apply the recurrence rule only when editing the series.
pub(super) fn apply(ev: &mut Component, e: &Edit, series: bool, editor: Option<(&Account, &Paths)>) -> Result<()> {
    let start = e.start;
    let end = e.end;
    if end < start {
        bail!("the event ends before it starts");
    }
    ev.set_text("SUMMARY", e.summary.trim());
    ev.set_text("LOCATION", e.location.trim());
    ev.set_text("DESCRIPTION", e.description.trim_end());
    ev.remove("DURATION");
    if e.all_day {
        let first = start.date();
        let after = end.date().tomorrow().context("bad end date")?;
        ev.set_raw("DTSTART", &[("VALUE", "DATE")], &first.strftime("%Y%m%d").to_string());
        ev.set_raw("DTEND", &[("VALUE", "DATE")], &after.strftime("%Y%m%d").to_string());
    } else {
        let name = e.tz.clone().or_else(|| local_zone().map(|z| z.name().to_string()));
        match name.filter(|n| !zone(n).is_local()) {
            Some(n) => {
                ev.set_raw("DTSTART", &[("TZID", &n)], &start.strftime("%Y%m%dT%H%M%S").to_string());
                ev.set_raw("DTEND", &[("TZID", &n)], &end.strftime("%Y%m%dT%H%M%S").to_string());
            }
            None => {
                let utc = |t| Tz::LOCAL.resolve(t).map(|l| l.strftime("%Y%m%dT%H%M%SZ").to_string());
                ev.set_raw("DTSTART", &[], &utc(start).context("bad start time")?);
                ev.set_raw("DTEND", &[], &utc(end).context("bad end time")?);
            }
        }
    }
    if series {
        match &e.repeat {
            Repeat::Keep => {}
            r => {
                ev.remove("RRULE");
                if let Some(rule) = r.rule() {
                    ev.set_raw("RRULE", &[], &rule);
                } else {
                    ev.remove("EXDATE");
                    ev.remove("RDATE");
                }
            }
        }
    }
    match e.alert {
        Alert::Keep => {}
        Alert::None => ev.children.retain(|c| c.name != "VALARM"),
        Alert::Before(m) => {
            ev.children.retain(|c| c.name != "VALARM");
            let mut a = Component::new("VALARM");
            a.set_raw("ACTION", &[], "DISPLAY");
            a.set_text("DESCRIPTION", e.summary.trim());
            a.set_raw("TRIGGER", &[], &if m == 0 { "PT0S".to_string() } else { format!("-PT{m}M") });
            ev.children.push(a);
        }
    }
    if let Some(u) = &e.url {
        ev.set_raw("URL", &[], u.trim());
    }
    if let Some(b) = e.busy {
        ev.set_raw("TRANSP", &[], if b { "OPAQUE" } else { "TRANSPARENT" });
    }
    if let Some(p) = e.private {
        ev.set_raw("CLASS", &[], if p { "PRIVATE" } else { "PUBLIC" });
    }
    if !e.detach.is_empty() {
        ev.props.retain(|p| {
            p.name != "ATTACH" || {
                let n = Component::param(p, "FILENAME").or(Component::param(p, "X-FILENAME")).unwrap_or("");
                !e.detach.iter().any(|d| d == n || p.value.ends_with(d.as_str()))
            }
        });
    }
    for (name, ctype, data) in &e.attach {
        use base64::Engine;
        let mut p = Prop::new("ATTACH", &base64::engine::general_purpose::STANDARD.encode(data));
        p.params = vec![
            ("ENCODING".into(), "BASE64".into()),
            ("VALUE".into(), "BINARY".into()),
            ("FMTTYPE".into(), ctype.clone()),
            ("FILENAME".into(), format!("\"{}\"", name.replace('"', ""))),
        ];
        ev.props.push(p);
    }
    if let Some((account, paths)) = editor {
        advance_if_organizer(ev, account, paths)?;
    } else {
        ev.set_raw("SEQUENCE", &[], "0");
    }
    ev.set_raw("DTSTAMP", &[], &stamp_now());
    ev.set_raw("LAST-MODIFIED", &[], &stamp_now());
    Ok(())
}

pub(crate) fn advance_if_organizer(event: &mut Component, account: &Account, paths: &Paths) -> Result<()> {
    let Some(organizer) = event.get("ORGANIZER").map(crate::invite::Person::of) else { return Ok(()) };
    if event.get(crate::invite::X_FROM).is_some_and(|p| !crate::invite::Person::of(p).email.eq_ignore_ascii_case(&organizer.email)) {
        return Ok(());
    }
    let owns = account.is_me(&organizer.email) || Config::read(&paths.config_file)?
        .is_some_and(|cfg| cfg.accounts.iter().any(|a| a.is_me(&organizer.email)));
    if owns {
        crate::invite::advance_sequence(event)?;
    }
    Ok(())
}

/// Assign scheduling to the client so calendar writes cannot trigger server-generated invitations.
pub(crate) fn no_scheduling(c: &mut Component) {
    for p in c.props.iter_mut().filter(|p| p.name == "ATTENDEE" || p.name == "ORGANIZER") {
        p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("SCHEDULE-AGENT") && !k.eq_ignore_ascii_case("SCHEDULE-FORCE-SEND"));
        p.params.push(("SCHEDULE-AGENT".into(), "CLIENT".into()));
    }
    for ch in &mut c.children {
        no_scheduling(ch);
    }
}

pub(crate) fn master_mut<'a>(root: &'a mut Component, uid: &str) -> Option<&'a mut Component> {
    root.master_mut(Some(uid))
}

/// Anchor a whole-series edit made from a later occurrence to the master's date.
pub fn anchor_series_edit(o: &Object, occ: &Occurrence, e: &mut Edit) {
    let tz = e.tz.as_deref().map(zone).unwrap_or(Tz::LOCAL);
    if let Some(master) = series_master(o, &occ.uid, tz) {
        let date = if occ.all_day { occ.start.date() } else { occ.start.in_zone(tz).date() };
        let shift = master.start.date() - date;
        e.start += shift;
        e.end += shift;
    }
}

pub(super) fn apply_series(root: &mut Component, uid: &str, e: &Edit, editor: Option<(&Account, &Paths)>) -> Result<()> {
    let ev = master_mut(root, uid).context("no event in this object")?;
    let previous = ev.get("DTSTART").cloned().context("no start")?;
    apply(ev, e, true, editor)?;
    let start = ev.get("DTSTART").cloned().context("no start")?;
    if e.repeat == Repeat::Never {
        root.children.retain(|c| c.name != "VEVENT" || c.text("UID") != uid || c.get("RECURRENCE-ID").is_none());
        return Ok(());
    }
    rekey_exceptions(root, uid, &previous, &start)
}

/// Translate recurrence keys in the old master's wall time, then write them in the new zone.
pub(super) fn rekey_exceptions(root: &mut Component, uid: &str, old: &Prop, new: &Prop) -> Result<()> {
    let before = when(old).context("invalid original series start")?;
    let after = when(new).context("invalid new series start")?;
    let old_zone = before.zone();
    let new_zone = after.zone();
    if before == after && old_zone == new_zone { return Ok(()) }
    let delta = before.local(old_zone).duration_until(after.local(new_zone));
    for ev in root.children.iter_mut().filter(|c| c.name == "VEVENT" && c.text("UID") == uid) {
        for p in ev.props.iter_mut().filter(|p| matches!(p.name.as_str(), "EXDATE" | "RDATE" | "RECURRENCE-ID")) {
            let mut values = Vec::new();
            for w in date_values(p)? {
                let local = w.local(old_zone).checked_add(delta).context("exception date out of range")?;
                let stamp = match after {
                    When::Date(_) => When::date(local.date()).context("exception date out of range")?,
                    When::At(..) => When::At(new_zone.resolve(local).context("invalid exception time in the new zone")?, new_zone),
                };
                values.push(stamp_like(&p.name, new, key(stamp))?.value);
            }
            p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("TZID") && !k.eq_ignore_ascii_case("VALUE"));
            p.params.extend(new.params.iter().filter(|(k, _)| k.eq_ignore_ascii_case("TZID") || k.eq_ignore_ascii_case("VALUE")).cloned());
            p.value = values.join(",");
        }
    }
    Ok(())
}

/// RECURRENCE-ID / EXDATE for an instance, written like the series' DTSTART.
pub(crate) fn instance_prop(name: &str, master: &Component, instance: i64) -> Result<Prop> {
    stamp_like(name, master.get("DTSTART").context("no start")?, instance)
}

fn stamp_like(name: &str, start: &Prop, instance: i64) -> Result<Prop> {
    let date = Component::param(start, "VALUE").is_some_and(|v| v.eq_ignore_ascii_case("DATE")) || start.value.trim().len() == 8;
    let t = Timestamp::from_second(instance).context("bad time")?;
    let (params, value): (Vec<(String, String)>, String) = if date {
        (vec![("VALUE".into(), "DATE".into())], t.strftime("%Y%m%d").to_string())
    } else if start.value.trim().ends_with('Z') {
        (vec![], t.strftime("%Y%m%dT%H%M%SZ").to_string())
    } else if let Some(tzid) = Component::param(start, "TZID") {
        (vec![("TZID".into(), tzid.to_string())], zone(tzid).rules().to_datetime(t).strftime("%Y%m%dT%H%M%S").to_string())
    } else {
        (vec![], Tz::LOCAL.rules().to_datetime(t).strftime("%Y%m%dT%H%M%S").to_string())
    };
    let mut p = Prop::new(name, &value);
    p.params = params;
    Ok(p)
}

#[cfg(test)]
mod tests;
