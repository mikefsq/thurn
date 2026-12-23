use super::*;

/// Prefer a matching attendee in the receiving account, then use the delivery address to resolve
/// the recipient identity.
pub fn recipient(cfg: &Config, msg_account: &str, raw: &[u8], inv: &Invite) -> Result<(String, Addr)> {
    let home = cfg.account(msg_account)?;
    for acct in std::iter::once(home).filter(|a| a.enabled && a.mail_enabled).chain(cfg.mail_accounts().filter(|a| a.name != msg_account)) {
        if let Some(p) = inv.attendees.iter().find(|p| acct.is_me(&p.email)) {
            let name = acct.identity(&p.email).and_then(|i| i.name.clone());
            return Ok((acct.name.clone(), Addr { name, email: p.email.clone() }));
        }
    }
    let msg = mail_parser::MessageParser::default().parse(raw).context("cannot parse the message")?;
    crate::compose::choose_identity(cfg, msg_account, &crate::compose::delivered_to(&msg))
}

pub(super) fn associated(cfg: &Config, cal: &Calendar, account: &str) -> bool {
    cfg.calendar_usable_for(account, &cal.account) && !cal.delegated && !cal.is_subscription() && cal.has_events()
}

/// A destination must belong to the receiving account or be associated with it.
pub fn eligible(cfg: &Config, cal: &Calendar, account: &str) -> bool {
    (cal.can_add() || cal.can_update()) && associated(cfg, cal, account)
}

pub(super) fn copies(store: &Store, cal: &Calendar, uid: &str) -> Result<Vec<Object>> {
    if uid.is_empty() { return Ok(Vec::new()); }
    calendar::lookup(store, std::slice::from_ref(cal), calendar::Lookup::Uid(uid))
}

/// A saved invitation can be viewed even when its calendar isn't writable.
/// Never offer to add an event there or to an unrelated account.
pub fn destinations(cfg: &Config, store: &Store, account: &str, uid: &str) -> Result<Vec<(Calendar, Option<Object>)>> {
    let mut result = Vec::new();
    for cal in calendar::visible_calendars(store, cfg)?.into_iter().filter(|c| associated(cfg, c, account)) {
        let saved = copies(store, &cal, uid)?;
        if saved.is_empty() && cal.can_add() {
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

/// Your status in an event (None: you aren't in it).
pub(crate) fn my_partstat(ev: &Component, me: &str) -> Option<String> {
    ev.all("ATTENDEE").map(Person::of).find(|p| p.email.eq_ignore_ascii_case(me)).map(|p| p.partstat)
}

/// Prefer the stored sending identity. Otherwise match organizer or attendee addresses, starting
/// with the calendar's account.
pub fn identity_in(cfg: &Config, ev: &Component, account: &str) -> Option<(String, Addr)> {
    if ev.get(X_FROM).is_none()
        && let Ok(acct) = cfg.account(account)
        && acct.enabled && acct.mail_enabled
        && let Some(p) = ev.all("ATTENDEE").map(Person::of).find(|p| acct.is_me(&p.email))
    {
        let name = acct.identity(&p.email).and_then(|i| i.name.clone());
        return Some((acct.name.clone(), Addr { name, email: p.email }));
    }
    identity_of(cfg, ev)
}

pub fn identity_of(cfg: &Config, ev: &Component) -> Option<(String, Addr)> {
    let from = ev.get(X_FROM).map(|p| Person::of(p).email);
    let account = Some(ev.text(X_ACCOUNT)).filter(|a| cfg.account(a).is_ok_and(|x| x.enabled && x.mail_enabled));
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

/// Your answer to an invitation in your calendar (the series), if it says
/// which of your addresses it came to.
pub fn my_status(root: &Component, cfg: &Config) -> Option<String> {
    let m = root.master_or_first()?;
    let (_, me) = identity_of(cfg, m)?;
    my_partstat(m, &me.email)
}

/// Empty when the event has no organizer.
pub(crate) fn organizer_of(o: &Object) -> String {
    o.ical.children_named("VEVENT").find_map(|e| e.get("ORGANIZER")).map(|p| Person::of(p).email).unwrap_or_default()
}
