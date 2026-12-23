use super::*;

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
    let master = o.ical.master(Some(uid)).or_else(|| o.ical.children_named("VEVENT").next()).context("no event")?;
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
    let built = build(cfg, &account, &me, &[organizer.addr()], &format!("New time proposed: {}", inv.summary), &text, &out)?;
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

/// Who proposed a COUNTER (the attendee who confirmably sent it, else its first attendee),
/// and their comment.
pub fn proposer(inv: &Invite) -> Option<(Person, String)> {
    let ev = inv.ical.children_named("VEVENT").next()?;
    let who = match inv.verified_sender() {
        Some(sender) => inv.attendees.iter().find(|p| p.email.eq_ignore_ascii_case(sender)),
        None => inv.attendees.first(),
    };
    Some((who?.clone(), ev.text("COMMENT")))
}

/// Find the event named in the counterproposal and require a local organizer identity.
fn countered(cfg: &Config, paths: &Paths, inv: &Invite, calendar: i64) -> Result<(Object, Calendar, String, Addr)> {
    let (o, c) = selected_event(cfg, &Store::open(paths)?, inv, calendar)?;
    if crate::graph_calendar::is_graph(&c) && crate::graph_calendar::exchange_meeting(&o) {
        bail!("Microsoft 365 handles proposals for its meetings (answer it in Outlook on the web)");
    }
    let (_, source) = inv.evidence()?;
    agreement(cfg, &o, inv, source)?;
    let master = o.ical.master(None).context("no event")?;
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
    let sent = send_invitations(cfg, paths, &c, &o, &root, &inv.uid, "REQUEST").await?;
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
    let built = build(cfg, &account, &me, &[who.addr()], &format!("New time declined: {}", ev.summary), &text, &out)?;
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
    let master = o.ical.master(None).context("no event")?;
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
            let mut p = person_prop("ATTENDEE", to);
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
    let built = build(cfg, &account, &me, std::slice::from_ref(to), &format!("Invitation: {} @ {}", inv.summary, when_text(&inv)), &text, &out)?;
    send_logged(cfg, paths, &account, &built, "REQUEST", &inv, 0, format!("Passed on to {} (from {}){}", to.email, organizer.email, said(comment))).await?;
    Ok(format!("passed on to {}; {} told from {}", to.email, organizer.email, me.email))
}
