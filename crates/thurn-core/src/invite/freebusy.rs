use super::*;

/// Return availability by address from the calendar's scheduling server. An unknown recipient has
/// no result.
pub async fn availability(cfg: &Config, paths: &Paths, cal: &Calendar, me: &str, who: &[String], from: Timestamp, to: Timestamp) -> Result<Vec<(String, Option<Vec<Busy>>)>> {
    anyhow::ensure!(!cal.is_local(), "Local calendars have no scheduling server for availability checks.");
    let acct = cfg.pim_account(&cal.account)?;
    if crate::graph_calendar::is_graph(cal) {
        let got = crate::graph_calendar::schedule(&acct, paths, who, from, to).await?;
        return Ok(who.iter().map(|w| (w.clone(), got.iter().find(|(a, _)| a.eq_ignore_ascii_case(w)).map(|(_, b)| b.clone()))).collect());
    }
    let mut out = itip("REQUEST", &Component::new("VCALENDAR"), vec![]);
    let mut fb = Component::new("VFREEBUSY");
    fb.set_raw("UID", &[], &crate::ids::new_uid());
    fb.set_raw("DTSTAMP", &[], &utc_stamp(Timestamp::now()));
    fb.set_raw("DTSTART", &[], &utc_stamp(from));
    fb.set_raw("DTEND", &[], &utc_stamp(to));
    fb.props.push(Prop::new("ORGANIZER", &format!("mailto:{me}")));
    for w in who {
        fb.props.push(Prop::new("ATTENDEE", &format!("mailto:{w}")));
    }
    out.children.push(fb);
    let c = calendar::client(&acct, paths).await?;
    let got = c.free_busy(&out.to_string(), me, who).await?;
    Ok(who
        .iter()
        .map(|w| {
            let data = got.iter().find(|(r, _)| r.trim_start_matches("mailto:").trim_start_matches("MAILTO:").eq_ignore_ascii_case(w)).map(|(_, d)| d.as_str()).unwrap_or("");
            (w.clone(), busy_times(data))
        })
        .collect())
}

/// The busy periods in a VFREEBUSY reply (None: no data).
pub(super) fn busy_times(ics: &str) -> Option<Vec<Busy>> {
    let root = calendar::parse_ical(ics)?;
    let fb = root.children_named("VFREEBUSY").next()?;
    let t = |s: &str| jiff::civil::DateTime::strptime("%Y%m%dT%H%M%SZ", s.trim()).ok().and_then(|n| Tz::UTC.resolve(n));
    let mut out = vec![];
    for p in fb.all("FREEBUSY") {
        let kind = Component::param(p, "FBTYPE").unwrap_or("BUSY").to_ascii_uppercase();
        if kind == "FREE" {
            continue;
        }
        for period in p.value.split(',') {
            let Some((a, b)) = period.split_once('/') else { continue };
            let Some(start) = t(a) else { continue };
            let end = if b.starts_with('P') || b.starts_with("+P") { calendar::parse_duration(b).and_then(|d| start.checked_add(d).ok()) } else { t(b) };
            if let Some(end) = end {
                out.push(Busy { start, end, kind: kind.clone() });
            }
        }
    }
    out.sort_by_key(|b| b.start);
    Some(out)
}
