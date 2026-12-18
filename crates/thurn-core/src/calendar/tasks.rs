use super::*;

#[derive(Clone, Debug)]
pub struct Task {
    pub calendar: i64,
    pub url: String,
    pub uid: String,
    pub summary: String,
    pub description: String,
    /// The due date (and time, if it has one), in local time.
    pub due: Option<CalendarTime>,
    pub due_has_time: bool,
    pub done: bool,
    /// 1 (high) … 9 (low); 0 none.
    pub priority: u8,
}

/// List incomplete tasks by due date before completed tasks.
pub fn tasks(objects: &[Object]) -> Vec<Task> {
    let mut out: Vec<Task> = vec![];
    for o in objects {
        for t in o.ical.children_named("VTODO") {
            let due = t.get("DUE").and_then(when);
            out.push(Task {
                calendar: o.calendar,
                url: o.url.clone(),
                uid: t.text("UID"),
                summary: Some(t.text("SUMMARY")).filter(|x| !x.trim().is_empty()).unwrap_or_else(|| "(no title)".into()),
                description: t.text("DESCRIPTION"),
                due: due.map(|w| in_tz(w, Tz::LOCAL)),
                due_has_time: matches!(due, Some(When::At(..))),
                done: t.text("STATUS").eq_ignore_ascii_case("COMPLETED") || t.get("COMPLETED").is_some(),
                priority: t.text("PRIORITY").parse().unwrap_or(0),
            });
        }
    }
    out.sort_by_key(|t| (t.done, t.due.map(|d| d.instant.as_second()).unwrap_or(i64::MAX), t.summary.to_lowercase()));
    out
}

pub async fn create_task(acct: &Account, paths: &Paths, cal: &Calendar, summary: &str, due: Option<Date>) -> Result<String> {
    if cal.readonly {
        bail!("{} is read only", cal.name);
    }
    Backend::of(acct, Some(cal)).require_tasks()?;
    let uid = crate::ids::new_uid();
    let mut t = Component::new("VTODO");
    t.set_text("UID", &uid);
    t.set_text("SUMMARY", summary.trim());
    t.set_raw("DTSTAMP", &[], &stamp_now());
    t.set_raw("CREATED", &[], &stamp_now());
    t.set_raw("STATUS", &[], "NEEDS-ACTION");
    if let Some(d) = due {
        t.set_raw("DUE", &[("VALUE", "DATE")], &d.strftime("%Y%m%d").to_string());
    }
    let mut root = Component::calendar();
    root.children.push(t);
    backend::insert(acct, paths, cal, root, &uid).await
}

pub async fn set_task_done(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, uid: &str, done: bool) -> Result<()> {
    Backend::of(acct, Some(cal)).require_tasks()?;
    let mut root = o.ical.clone();
    let t = root.children.iter_mut().find(|c| c.name == "VTODO" && c.text("UID") == uid).context("no such task")?;
    if done {
        t.set_raw("STATUS", &[], "COMPLETED");
        t.set_raw("COMPLETED", &[], &stamp_now());
        t.set_raw("PERCENT-COMPLETE", &[], "100");
    } else {
        t.set_raw("STATUS", &[], "NEEDS-ACTION");
        t.remove("COMPLETED");
        t.remove("PERCENT-COMPLETE");
    }
    t.set_raw("DTSTAMP", &[], &stamp_now());
    t.set_raw("LAST-MODIFIED", &[], &stamp_now());
    put_back(acct, paths, cal, o, root).await
}
