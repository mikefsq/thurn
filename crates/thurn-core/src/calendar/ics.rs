use super::*;

/// Resolve embedded timezone definitions when reading iCalendar text.
pub fn parse_ical(text: &str) -> Option<Component> {
    let mut c = ical::parse(text)?;
    normalize_zones(&mut c);
    Some(c)
}

/// Import events from an .ics file, updating existing copies. Return the number imported.
pub async fn import_ics(cfg: &Config, paths: &Paths, cal: &Calendar, text: &str) -> Result<usize> {
    if cal.readonly {
        bail!("{} is read only", cal.name);
    }
    let acct = cfg.pim_account(&cal.account)?;
    let mut root = parse_ical(text).context("that isn't an iCalendar file")?;
    if cal.is_local() { return local_pim::import_calendar(paths, cal, root); }
    let mut n = 0;
    for uid in import_uids(&mut root) {
        let mut one = Component::calendar();
        one.children.extend(root.children_named("VTIMEZONE").cloned());
        one.children.extend(root.children_named("VEVENT").filter(|e| e.text("UID") == uid).cloned());
        let store = Store::open(paths)?;
        let matches = store.calendar_matches(cal.id, &Lookup::Uid(&uid))?;
        let mut existing = matches.iter();
        if let Some(o) = existing.next() {
            anyhow::ensure!(existing.next().is_none(), "Multiple events share this UID in the selected calendar");
            anyhow::ensure!(!(crate::graph_calendar::is_graph(cal) && crate::graph_calendar::exchange_meeting(o)),
                "This meeting is already managed by Microsoft 365");
            put_back(&acct, paths, cal, o, one).await?;
        } else {
            backend::insert(&acct, paths, cal, one, &uid).await?;
        }
        n += 1;
    }
    Ok(n)
}

pub(super) fn import_uids(root: &mut Component) -> Vec<String> {
    let mut uids = Vec::new();
    for event in root.children.iter_mut().filter(|c| c.name == "VEVENT") {
        let mut uid = event.text("UID");
        if uid.is_empty() {
            uid = crate::ids::new_uid();
            event.set_text("UID", &uid);
        }
        if !uids.contains(&uid) {
            uids.push(uid);
        }
    }
    uids
}

/// A calendar as one .ics text (its events and the time zones they use).
pub fn export_ics(store: &Store, cal: &Calendar) -> Result<String> {
    let mut out = Component::calendar();
    out.set_text("X-WR-CALNAME", &cal.name);
    let mut zones: Vec<String> = vec![];
    for o in objects_in(store, Some(cal.id))? {
        for z in o.ical.children_named("VTIMEZONE") {
            let id = z.text("TZID");
            if !zones.contains(&id) {
                zones.push(id);
                out.children.push(z.clone());
            }
        }
        for e in o.ical.children.iter().filter(|c| matches!(c.name.as_str(), "VEVENT" | "VTODO")) {
            let mut e = e.clone();
            e.props.retain(|p| !p.name.starts_with("X-THURN-"));
            out.children.push(e);
        }
    }
    Ok(out.to_string())
}
