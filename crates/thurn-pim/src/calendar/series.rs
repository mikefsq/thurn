use super::*;

pub(crate) fn rule_count(rule: &str) -> Option<u32> {
    thurn_ical::ical::RRule::parse(rule)?.count()
}

pub(super) struct SplitRules {
    pub(super) prefix: String,
    pub(super) successor: Repeat,
    /// Distance from an additional RDATE to the next regular slot in series wall time.
    pub(super) next_slot: SignedDuration,
}

/// Count RRULE slots before exclusions and detached edits. Additional RDATEs leave COUNT unchanged.
pub(super) fn split_rules(master: &Component, instance: i64, edit: &Repeat, graph: bool) -> Result<SplitRules> {
    let Some(rule) = master.get("RRULE") else {
        anyhow::ensure!(!graph && master.get("RDATE").is_some(), "this series has no repeat dates");
        return Ok(SplitRules { prefix: String::new(), successor: edit.clone(), next_slot: SignedDuration::ZERO });
    };
    let rule = &rule.value;
    anyhow::ensure!(master.all("RRULE").count() == 1, "cannot split a series with multiple repeat rules");
    let prop = master.get("DTSTART").context("missing series start")?;
    let start = when(prop).context("invalid series start")?;
    let zone = start.zone();
    let boundary = Timestamp::from_second(instance).context("invalid split time")?;
    let local = zone.rules().to_datetime(boundary);
    let until = if matches!(start, When::Date(_)) || graph {
        local.date().yesterday().context("invalid split date")?.strftime("%Y%m%d").to_string()
    } else {
        let prev = boundary.checked_sub(SignedDuration::from_secs(1)).context("invalid split time")?;
        if Component::param(prop, "TZID").is_none() && !prop.value.trim().ends_with('Z') { zone.rules().to_datetime(prev).strftime("%Y%m%dT%H%M%S").to_string() }
        else { prev.strftime("%Y%m%dT%H%M%SZ").to_string() }
    };
    let mut successor = if *edit == Repeat::Keep { Repeat::of(Some(rule)) } else { edit.clone() };
    let mut prefix = thurn_ical::ical::RRule::parse(rule).context("invalid recurrence rule")?;
    prefix.remove("COUNT");
    prefix.set("UNTIL", until);
    let mut old = prefix.to_string();
    let parsed = recurrence::Rule::new(rule, start).context("invalid recurrence rule")?;
    let ended = parsed.until.is_some_and(|until| until < boundary);
    if ended { old = rule.clone(); }
    let mut next_slot = SignedDuration::ZERO;
    let total = rule_count(rule);
    let additional = master.all("RDATE").flat_map(stamps).any(|w| key(w) == instance);
    if total.is_some() || additional {
        let before = if total.is_some() {
            let count = parsed.between(start.instant(), boundary, 1_000_001)?.len();
            anyhow::ensure!(count <= 1_000_000, "this series exceeds the split calculation limit");
            count as u32
        } else { 0 };
        let next = parsed.between(boundary, Timestamp::MAX, 1)?.into_iter().next();
        anyhow::ensure!(next.is_some() || total == Some(before) || ended, "could not establish the next regular occurrence");
        if let Some(total) = total {
            let replace_count = |r: &str, n| -> Result<String> {
                let mut fields = thurn_ical::ical::RRule::parse(r).context("invalid recurrence rule")?;
                fields.set("COUNT", n);
                Ok(fields.to_string())
            };
            if before > 0 { old = replace_count(rule, before)?; }
            if let Some(r) = successor.rule() && rule_count(&r) == Some(total) {
                successor = if before == total { Repeat::Never } else { Repeat::Custom(replace_count(&r, total - before)?) };
            }
        }
        // An extra Tuesday in a Monday series must not turn every future Monday into Tuesday.
        if additional && (*edit == Repeat::Keep || edit.rule().as_deref() == Some(rule)) {
            match next {
                Some(d) => next_slot = local.duration_until(zone.rules().to_datetime(d)),
                None => successor = Repeat::Never,
            }
        }
    }
    Ok(SplitRules { prefix: old, successor, next_slot })
}

/// Keep recurrence dates and detached instances on their side of the original split slot.
pub(super) fn split_exceptions(root: &mut Component, uid: &str, instance: i64, following: bool) -> Result<()> {
    let keep = |k| (k >= instance) == following;
    let master = master_mut(root, uid).context("no series master")?;
    for p in master.props.iter_mut().filter(|p| matches!(p.name.as_str(), "EXDATE" | "RDATE")) {
        let dates = date_values(p)?;
        p.value = p.value.split(',').zip(dates).filter(|(_, w)| keep(key(*w))).map(|(s, _)| s).collect::<Vec<_>>().join(",");
    }
    master.props.retain(|p| !matches!(p.name.as_str(), "EXDATE" | "RDATE") || !p.value.is_empty());
    for ev in root.children_named("VEVENT").filter(|c| c.text("UID") == uid) {
        if let Some(p) = ev.get("RECURRENCE-ID") { when_of(p).context("invalid occurrence identifier")?; }
    }
    root.children.retain(|c| {
        if c.name != "VEVENT" { return !following || c.name == "VTIMEZONE" }
        if c.text("UID") != uid { return !following }
        c.get("RECURRENCE-ID").and_then(when_of).is_none_or(keep)
    });
    Ok(())
}

pub(super) fn successor_root(o: &Object, uid: &str, instance: i64, new_uid: &str, e: &Edit, single: bool, next_slot: SignedDuration) -> Result<Component> {
    let mut root = o.ical.clone();
    split_exceptions(&mut root, uid, instance, true)?;
    let master = master_mut(&mut root, uid).context("no event")?;
    let boundary = instance_prop("DTSTART", master, instance)?;
    // A split beyond the last counted slot may still have explicit recurrence dates.
    if !single && e.repeat == Repeat::Never {
        apply(master, e, false, None)?;
        master.remove("RRULE");
    } else {
        apply(master, e, true, None)?;
    }
    let start = master.get("DTSTART").cloned().context("no new start")?;
    if single {
        master.remove("EXDATE");
        master.remove("RDATE");
        root.children.retain(|c| c.name != "VEVENT" || c.get("RECURRENCE-ID").is_none());
    } else {
        for ev in root.children.iter_mut().filter(|c| c.get("RECURRENCE-ID").and_then(when_of) == Some(instance)) {
            apply(ev, e, false, None)?;
        }
        rekey_exceptions(&mut root, uid, &boundary, &start)?;
        if !next_slot.is_zero() {
            let master = master_mut(&mut root, uid).context("no series master")?;
            for p in master.props.iter_mut().filter(|p| matches!(p.name.as_str(), "DTSTART" | "DTEND")) {
                p.value = shift_values(p, next_slot);
            }
        }
    }
    root.remove("METHOD");
    for ev in root.children.iter_mut().filter(|c| c.name == "VEVENT") {
        ev.set_text("UID", new_uid);
        ev.set_raw("SEQUENCE", &[], "0");
    }
    no_scheduling(&mut root);
    Ok(root)
}

fn shortened(acct: &Account, paths: &Paths, o: &Object, uid: &str, instance: i64, rule: &str) -> Result<Component> {
    let mut root = o.ical.clone();
    split_exceptions(&mut root, uid, instance, false)?;
    let m = master_mut(&mut root, uid).context("no event")?;
    m.set_raw("RRULE", &[], rule);
    advance_if_organizer(m, acct, paths)?;
    Ok(root)
}

#[allow(clippy::too_many_arguments)]
async fn shorten_series(backend: &impl CalendarBackend, acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, uid: &str, instance: i64, rule: &str) -> Result<()> {
    anyhow::ensure!(cal.can_edit(), "{} is read only", cal.name);
    let root = shortened(acct, paths, o, uid, instance, rule)?;
    if crate::graph_calendar::is_graph(cal) {
        return backend.set_rule(acct, paths, o, rule, &root, instance).await;
    }
    put_back_with(backend, acct, paths, cal, o, root).await
}

/// End a series immediately before the selected occurrence.
pub async fn end_series(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && o.calendar == cal.id, "Calendar changed");
    let instance = occ.instance.context("not part of a series")?;
    let master = o.ical.master(Some(&occ.uid)).context("no event")?;
    if master.get("DTSTART").and_then(when_of) == Some(instance) {
        return delete(acct, paths, cal, o).await;
    }
    let rules = split_rules(master, instance, &Repeat::Keep, crate::graph_calendar::is_graph(cal))?;
    shorten_series(&Backend::of(acct, Some(cal)), acct, paths, cal, o, &occ.uid, instance, &rules.prefix).await
}

/// Compare retry payloads without the timestamps generated by the editor.
pub(super) fn split_content(mut root: Component) -> String {
    for c in root.children.iter_mut().filter(|c| c.name == "VEVENT") {
        c.remove("DTSTAMP");
        c.remove("LAST-MODIFIED");
    }
    root.to_string()
}

/// Create the successor before truncating the original series.
pub async fn update_following(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence, e: &Edit) -> Result<()> {
    update_following_with(&Backend::of(acct, Some(cal)), acct, paths, cal, o, occ, e).await
}

async fn update_following_with(backend: &impl CalendarBackend, acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence, e: &Edit) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && o.calendar == cal.id, "Calendar changed");
    let instance = occ.instance.context("not part of a series")?;
    let master = o.ical.master(Some(&occ.uid)).context("no event")?;
    if master.get("DTSTART").and_then(when_of) == Some(instance) {
        return update_with(backend, acct, paths, cal, o, &occ.uid, e).await;
    }
    cal.require_add(false)?;
    anyhow::ensure!(cal.can_edit(), "{} is read only", cal.name);
    let kind = Backend::of(acct, Some(cal));
    let graph = kind == Backend::Graph;
    let rules = split_rules(master, instance, &e.repeat, graph)?;
    let edit = Edit { repeat: rules.successor, ..e.clone() };
    let uid = crate::store::digest(format!("{}\0{}\0{instance}", o.url, occ.uid).as_bytes());
    let mut root = successor_root(o, &occ.uid, instance, &uid, &edit, e.repeat == Repeat::Never, rules.next_slot)?;
    if kind == Backend::Local {
        let prefix = shortened(acct, paths, o, &occ.uid, instance, &rules.prefix)?;
        return local_pim::split_series(paths, cal, o, &prefix, &root);
    }
    backend.create_successor(acct, paths, cal, o, &edit, &mut root, &uid, instance).await?;
    shorten_series(backend, acct, paths, cal, o, &occ.uid, instance, &rules.prefix).await
        .context("the successor was saved, but shortening the original series did not finish")
}

/// Shift the master, detached occurrences and excluded dates together.
pub async fn shift_series(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, uid: &str, delta: SignedDuration, new_len: Option<SignedDuration>) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && o.calendar == cal.id, "Calendar changed");
    anyhow::ensure!(cal.can_edit(), "{} is read only", cal.name);
    if crate::graph_calendar::is_graph(cal) {
        let first = series_master(o, uid, Tz::UTC).context("no event")?;
        let tz = first.tzid.clone().unwrap_or_else(|| "UTC".into());
        let tzv = zone(&tz);
        let old_start = first.start.in_zone(tzv).datetime();
        let old_end = first.end.in_zone(tzv).datetime();
        let start = old_start + delta;
        let end = start + new_len.unwrap_or(old_end.duration_since(old_start));
        let end = if first.all_day { end - SignedDuration::from_hours(24) } else { end };
        let e = Edit { summary: first.summary, location: first.location, description: first.description, all_day: first.all_day, start, end, repeat: Repeat::Keep, tz: Some(tz), ..Default::default() };
        return crate::graph_calendar::update(acct, paths, o, &e).await;
    }
    let mut root = o.ical.clone();
    let m = master_mut(&mut root, uid).context("no event")?;
    let previous = m.get("DTSTART").cloned().context("no start")?;
    for p in m.props.iter_mut().filter(|p| matches!(p.name.as_str(), "DTSTART" | "DTEND")) {
        p.value = shift_values(p, delta);
    }
    let start = m.get("DTSTART").cloned().context("no start")?;
    if let Some(len) = new_len {
        let mut end = start.clone();
        end.name = "DTEND".into();
        end.value = shift_values(&start, len);
        m.remove("DURATION");
        m.remove("DTEND");
        m.props.push(end);
    }
    rekey_exceptions(&mut root, uid, &previous, &start)?;
    for c in root.children.iter_mut().filter(|c| c.name == "VEVENT" && c.text("UID") == uid) {
        advance_if_organizer(c, acct, paths)?;
        c.set_raw("DTSTAMP", &[], &stamp_now());
    }
    put_back(acct, paths, cal, o, root).await
}

/// Apply the offset in each property's original time zone.
pub(super) fn shift_values(p: &Prop, delta: SignedDuration) -> String {
    let tz = Component::param(p, "TZID").map(zone).unwrap_or(Tz::LOCAL);
    p.value
        .split(',')
        .map(|v| {
            let v = v.trim();
            let shifted = parse_stamp(v, tz).and_then(|w| match w {
                When::Date(d) => Some(d.checked_add(SignedDuration::from_hours(delta.as_hours() / 24 * 24)).ok()?.strftime("%Y%m%d").to_string()),
                When::At(_, z) => {
                    // Shift wall time so the new local hour survives DST changes.
                    let local = w.local(z).checked_add(delta).ok()?;
                    Some(local.strftime(if v.ends_with('Z') { "%Y%m%dT%H%M%SZ" } else { "%Y%m%dT%H%M%S" }).to_string())
                }
            });
            shifted.unwrap_or_else(|| v.to_owned())
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests;
