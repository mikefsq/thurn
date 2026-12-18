use super::*;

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
        let Some(master) = o.ical.master_or_first() else { continue };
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
    let master = o.ical.master_or_first().context("no event")?;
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
