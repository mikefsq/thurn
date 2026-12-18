use super::*;

/// Send the changed response to the organizer from the originally invited address.
pub async fn respond(cfg: &Config, paths: &Paths, o: &Object, cal: &Calendar, partstat: &str, response: Option<&str>) -> Result<String> {
    if crate::graph_calendar::is_graph(cal) && crate::graph_calendar::exchange_meeting(o) {
        crate::graph_calendar::respond(&cfg.pim_account(&cal.account)?, paths, o, None, partstat, response, None).await?;
        log_server(paths, &cal.account, "REPLY", o, None, "", format!("Your answer: {}{}", answer_word(partstat), response.map(said).unwrap_or_else(|| " (without response email)".into())));
        return Ok(format!("{} {} ({})", answer_word(partstat), if response.is_some() { "sent by Microsoft 365" } else { "recorded without response email" }, cal.account));
    }
    let ev = o.ical.master(None).context("no event")?;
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
    let master = o.ical.master(Some(uid)).context("no event")?;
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
pub(super) fn one_time(m: &Component, instance: i64, length: SignedDuration) -> Result<Component> {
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

pub(super) fn answer_word(partstat: &str) -> &'static str {
    match partstat {
        "ACCEPTED" => "Accepted",
        "TENTATIVE" => "Tentative",
        "DECLINED" => "Declined",
        "DELEGATED" => "Delegated",
        _ => "Answer",
    }
}

/// Strip private metadata and personal alarms before sending the event to other participants.
pub(super) fn itip_event(ev: &Component) -> Component {
    let mut e = ev.clone();
    e.props.retain(|p| !p.name.starts_with("X-THURN-"));
    for p in e.props.iter_mut() {
        p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("SCHEDULE-AGENT") && !k.eq_ignore_ascii_case("SCHEDULE-STATUS"));
    }
    e.children.retain(|c| c.name != "VALARM");
    e
}

/// Sends your answer to the organizer (with a delegate's line, if you
/// passed it on), and remembers it.
#[allow(clippy::too_many_arguments)]
pub(super) async fn reply(cfg: &Config, paths: &Paths, account: &str, me: &Addr, root: &Component, partstat: &str, instance: Option<i64>, comment: &str) -> Result<()> {
    let ev = match instance {
        Some(k) => root.children_named("VEVENT").find(|e| instance_of(e) == Some(k)),
        None => root.master(None),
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
        e.props.push(person_prop("ATTENDEE", me));
    }
    for p in e.props.iter_mut().filter(|p| p.name == "ATTENDEE" && Person::of(p).email.eq_ignore_ascii_case(&me.email)) {
        p.params.retain(|(k, _)| !k.eq_ignore_ascii_case("PARTSTAT") && !k.eq_ignore_ascii_case("RSVP"));
        p.params.push(("PARTSTAT".into(), partstat.into()));
    }
    e.remove("COMMENT");
    if !comment.trim().is_empty() {
        e.set_text("COMMENT", comment.trim());
    }
    e.set_raw("DTSTAMP", &[], &calendar::stamp_now());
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

pub(super) fn said(comment: &str) -> String {
    if comment.trim().is_empty() { String::new() } else { format!("\nComment: “{}”", comment.trim()) }
}

/// Sends calendar mail and writes it in the calendar record (sent, or
/// why it failed).
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_logged(cfg: &Config, paths: &Paths, account: &str, built: &Built, method: &str, inv: &Invite, instance: i64, detail: String) -> Result<()> {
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
pub(super) fn log_server(paths: &Paths, account: &str, method: &str, o: &Object, instance: Option<i64>, people: &str, detail: String) {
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
pub(super) fn log_applied(paths: &Paths, inv: &Invite, account: &str, auto: Option<&str>, detail: &str) {
    let mut rec = Record::new("in", if auto.is_some() { "applied automatically" } else { "applied" }, &inv.method);
    rec.account = account.into();
    rec.uid = inv.uid.clone();
    rec.summary = inv.summary.clone();
    rec.people = activity::from_of(inv);
    rec.detail = detail.into();
    rec.file = auto.unwrap_or_default().into();
    activity::record(paths, rec);
}

pub(super) fn comment_text(comment: &str) -> String {
    if comment.trim().is_empty() { String::new() } else { format!("\n{}\n", comment.trim()) }
}

/// An iTIP calendar: METHOD, the zones `root` uses, these events.
pub(super) fn itip(method: &str, root: &Component, events: Vec<Component>) -> Component {
    let mut out = Component::calendar();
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
pub(super) fn build(cfg: &Config, account: &str, from: &Addr, to: &[Addr], subject: &str, text: &str, ics: &str, method: &str) -> Result<Built> {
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
pub(super) fn html_of(text: &str) -> String {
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

/// Sends invitations (REQUEST) or a cancellation (CANCEL) for one of your
/// events to `to` (all invitees if empty), from its identity.
pub async fn send_invitations(cfg: &Config, paths: &Paths, c: &Calendar, o: &Object, root: &Component, uid: &str, method: &str, to: &[String]) -> Result<String> {
    let ev = root.master(Some(uid)).context("No event")?;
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
        e.set_raw("DTSTAMP", &[], &calendar::stamp_now());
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

pub(super) fn person_prop(kind: &str, addr: &Addr) -> Prop {
    let mut p = Prop::new(kind, &format!("mailto:{}", addr.email));
    if let Some(n) = &addr.name { p.set_display_name(n); }
    p
}

/// Preserve existing attendee responses when changing the organizer identity or invitee list.
pub(super) fn set_people(ev: &mut Component, account: &str, from: &Addr, invitees: &[Addr]) {
    let old: Vec<Prop> = ev.all("ATTENDEE").cloned().collect();
    ev.remove("ATTENDEE");
    ev.remove("ORGANIZER");
    if invitees.is_empty() {
        ev.remove(X_ACCOUNT);
        ev.remove(X_FROM);
        return;
    }
    let org = person_prop("ORGANIZER", from);
    ev.props.push(org);
    let mut me = person_prop("ATTENDEE", from);
    me.params.push(("PARTSTAT".into(), "ACCEPTED".into()));
    me.params.push(("ROLE".into(), "CHAIR".into()));
    ev.props.push(me);
    for a in invitees.iter().filter(|a| !a.email.eq_ignore_ascii_case(&from.email)) {
        match old.iter().find(|p| Person::of(p).email.eq_ignore_ascii_case(&a.email)) {
            Some(p) => ev.props.push(p.clone()),
            None => {
                let mut p = person_prop("ATTENDEE", a);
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

/// The event component for one time (`instance`) or the series (None).
pub(super) fn event_for(root: &Component, uid: &str, instance: Option<i64>, length: SignedDuration) -> Result<Component> {
    let master = root.master(Some(uid));
    match instance {
        Some(k) => match root.children_named("VEVENT").find(|e| e.text("UID") == uid && instance_of(e) == Some(k)) {
            Some(e) => Ok(e.clone()),
            None => one_time(master.context("no event")?, k, length),
        },
        None => master.or_else(|| root.children_named("VEVENT").find(|e| e.text("UID") == uid)).cloned().context("no event"),
    }
}
