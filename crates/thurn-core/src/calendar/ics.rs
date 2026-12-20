use super::*;

/// Resolve embedded timezone definitions when reading iCalendar text.
pub fn parse_ical(text: &str) -> Option<Component> {
    let mut c = ical::parse(text)?;
    normalize_zones(&mut c);
    Some(c)
}

/// The selected destination and exact UID versions reviewed before import.
/// Recurrences count once, including their detached instances.
pub struct ImportPlan {
    calendar: Calendar,
    root: Component,
    expected: ImportVersions,
    pub skipped: Vec<String>,
    pub replacements: Vec<String>,
}

pub(crate) type ImportVersions = std::collections::HashMap<String, Option<(String, String)>>;

impl ImportPlan {
    pub fn new_count(&self) -> usize { self.expected.len() - self.replacements.len() }

    pub async fn apply(self, cfg: &Config, paths: &Paths) -> Result<usize> {
        let cal = &self.calendar;
        let store = Store::open_reader(paths)?;
        let current = visible_calendars(&store, cfg)?.into_iter().find(|c| c.id == cal.id &&
            c.account == cal.account && c.url == cal.url).context("Calendar changed. Review the import again.")?;
        anyhow::ensure!((self.new_count() == 0 || current.can_add()) && (self.replacements.is_empty() || current.can_edit()),
            "Calendar permissions changed. Review the import again.");
        drop(store);
        import_root(cfg, paths, &current, self.root, Some(&self.expected)).await
    }
}

pub(crate) fn check_import(expected: Option<&ImportVersions>, uid: &str, old: Option<&Object>) -> Result<()> {
    if let Some(expected) = expected {
        let version = old.map(|o| (o.url.clone(), o.etag.clone()));
        anyhow::ensure!(expected.get(uid) == Some(&version), "Calendar item changed. Review the import again.");
    }
    Ok(())
}

pub fn review_import(store: &Store, cal: &Calendar, mut root: Component) -> Result<ImportPlan> {
    anyhow::ensure!((cal.can_edit() || cal.can_add()) && root.name == "VCALENDAR", "Choose a writable calendar and an iCalendar file.");
    let mut groups = std::collections::BTreeMap::<String, Vec<Component>>::new();
    let mut keep = Vec::new();
    for mut item in root.children.drain(..) {
        if !matches!(item.name.as_str(), "VEVENT" | "VTODO") {
            if item.name == "VTIMEZONE" { keep.push(item); }
            continue;
        }
        let mut uid = item.text("UID");
        if uid.is_empty() {
            uid = crate::ids::new_uid();
            item.set_text("UID", &uid);
        }
        groups.entry(uid).or_default().push(item);
    }
    let mut expected = ImportVersions::new();
    let mut skipped = Vec::new();
    let mut replacements = Vec::new();
    for (uid, items) in groups {
        let task = items[0].name == "VTODO";
        let title_of = |item: &Component| {
            let title = item.text("SUMMARY");
            if title.trim().is_empty() { "Untitled item".into() } else { title.split_whitespace().collect::<Vec<_>>().join(" ") }
        };
        let title = title_of(items.iter().find(|e| e.get("RECURRENCE-ID").is_none()).unwrap_or(&items[0]));
        let found = if cal.is_local() {
            let url = format!("{}/{}.ics", cal.url, crate::store::digest(uid.as_bytes()));
            store.calendar_matches(cal.id, &Lookup::Url(&url))?
        } else {
            store.calendar_matches(cal.id, &Lookup::Uid(&uid))?
        };
        let mut instances = std::collections::HashSet::new();
        let reason = if found.is_empty() && !cal.can_add() {
            Some("cannot add items")
        } else if !found.is_empty() && !cal.can_edit() {
            Some("cannot replace items")
        } else if (task && !cal.has_tasks()) || (!task && !cal.has_events()) {
            Some("unsupported item type")
        } else if task && !cal.is_local() {
            Some("tasks import locally only")
        } else if items.iter().any(|e| e.name != items[0].name || !instances.insert(e.get("RECURRENCE-ID").map(|p| p.value.as_str())))
            || found.len() > 1 || found.first().is_some_and(|o| o.ical.children_named(&items[0].name).next().is_none()) {
            Some("conflicting IDs")
        } else if !task && items.iter().any(|e| e.get("DTSTART").and_then(when_of).is_none()) {
            Some("missing or invalid start")
        } else if !instances.contains(&None) {
            Some("missing series master")
        } else if crate::graph_calendar::is_graph(cal) && found.first().is_some_and(crate::graph_calendar::exchange_meeting) {
            Some("managed by Microsoft 365")
        } else { None };
        if let Some(reason) = reason {
            skipped.push(format!("{title} — {reason}"));
            continue;
        }
        let version = found.into_iter().next().map(|o| {
            let old = o.ical.children_named(&items[0].name).find(|e| e.get("RECURRENCE-ID").is_none()).map(title_of);
            replacements.push(match old {
                Some(name) if name != title => format!("{name} → {title}"),
                _ => title,
            });
            (o.url, o.etag)
        });
        expected.insert(uid, version);
        keep.extend(items);
    }
    root.children = keep;
    Ok(ImportPlan { calendar: cal.clone(), root, expected, skipped, replacements })
}

/// Import events from an .ics file, updating existing copies. Return the number imported.
pub async fn import_ics(cfg: &Config, paths: &Paths, cal: &Calendar, text: &str) -> Result<usize> {
    let root = parse_ical(text).context("that isn't an iCalendar file")?;
    import_root(cfg, paths, cal, root, None).await
}

async fn import_root(cfg: &Config, paths: &Paths, cal: &Calendar, mut root: Component, expected: Option<&ImportVersions>) -> Result<usize> {
    if !cal.can_add() && !cal.can_edit() {
        bail!("{} is read only", cal.name);
    }
    let acct = cfg.pim_account(&cal.account)?;
    anyhow::ensure!(cal.has_events() || root.children_named("VEVENT").next().is_none(), "Choose an event calendar for this import");
    anyhow::ensure!(cal.has_tasks() || root.children_named("VTODO").next().is_none(), "Choose a task list for this import");
    if cal.is_local() { return local_pim::import_calendar(paths, cal, root, expected); }
    anyhow::ensure!(root.children_named("VTODO").next().is_none(), "Choose a local task list to import tasks");
    let mut n = 0;
    for uid in import_uids(&mut root) {
        let mut one = Component::calendar();
        one.children.extend(root.children_named("VTIMEZONE").cloned());
        one.children.extend(root.children_named("VEVENT").filter(|e| e.text("UID") == uid).cloned());
        let store = Store::open(paths)?;
        let matches = store.calendar_matches(cal.id, &Lookup::Uid(&uid))?;
        check_import(expected, &uid, matches.first())?;
        let mut existing = matches.iter();
        if let Some(o) = existing.next() {
            anyhow::ensure!(existing.next().is_none(), "Multiple events share this UID in the selected calendar");
            anyhow::ensure!(!(crate::graph_calendar::is_graph(cal) && crate::graph_calendar::exchange_meeting(o)),
                "This meeting is already managed by Microsoft 365");
            anyhow::ensure!(cal.can_edit(), "Cannot replace items in {}", cal.name);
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
