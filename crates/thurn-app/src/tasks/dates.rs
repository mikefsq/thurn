use super::*;
use jiff::tz::TimeZone;

pub fn date_text(value: &Option<TaskDate>) -> String {
    match value {
        Some(TaskDate::Day(d)) => d.to_string(),
        Some(TaskDate::Time { local, zone }) => format!(
            "{}{}",
            local.strftime("%F %T"),
            zone.as_ref().map(|v| format!(" {v}")).unwrap_or_default()
        ),
        None => String::new(),
    }
}

pub fn date(text: &str) -> Result<Option<TaskDate>> {
    if text.is_empty() {
        return Ok(None);
    }
    if let Ok(d) = text.parse::<Date>() {
        return Ok(Some(TaskDate::Day(d)));
    }
    let parts = text.split_whitespace().collect::<Vec<_>>();
    ensure!(
        (2..=3).contains(&parts.len()),
        "Enter YYYY-MM-DD, optionally followed by HH:MM and a time zone"
    );
    let local = parts[0].parse::<Date>()?.to_datetime(parts[1].parse()?);
    let zone = parts.get(2).map(|z| z.to_string());
    if let Some(z) = &zone {
        jiff::tz::TimeZone::get(z)?;
    }
    Ok(Some(TaskDate::Time { local, zone }))
}

pub fn reminder(r: &TaskItem) -> String {
    r.task
        .alarms
        .first()
        .and_then(|a| a.get("TRIGGER"))
        .and_then(cal::when_of)
        .and_then(|s| Timestamp::from_second(s).ok())
        .map(|t| t.to_string())
        .unwrap_or_default()
}

pub fn repeat_preview(flow: &cal::Workflow, dates: [&str; 3], today: Date) -> Result<String> {
    let anchor = dates
        .into_iter()
        .find(|s| !s.trim().is_empty())
        .map(|s| s.split_whitespace().next().unwrap().parse::<Date>())
        .transpose()?
        .unwrap_or(today);
    let next = flow.next_date(anchor, today, false)?;
    let interval = i64::from(flow.repeat_days).days();
    let second = next.checked_add(interval)?;
    let third = second.checked_add(interval)?;
    let when = if anchor < today {
        "If completed today (late)"
    } else if flow.from_completion {
        "If completed today"
    } else {
        "Next dates"
    };
    Ok(format!(
        "{when} · {next}, {second}, {third}\nSkip once · {}",
        flow.next_date(anchor, today, true)?
    ))
}

pub fn shown_date(value: &str, reminder: bool) -> Option<TaskDate> {
    if !reminder {
        return date(value).ok().flatten();
    }
    let instant = value.parse::<Timestamp>().ok()?;
    Some(TaskDate::Time {
        local: instant.to_zoned_datetime(TimeZone::system()).datetime(),
        zone: None,
    })
}

pub fn relative(day: Date, today: Date) -> String {
    if day == today {
        return "Today".into();
    }
    if today.checked_add(1.day()).ok() == Some(day) {
        return "Tomorrow".into();
    }
    if today.checked_sub(1.day()).ok() == Some(day) {
        return "Yesterday".into();
    }
    day.strftime(if day.year() == today.year() {
        "%b %-d"
    } else {
        "%b %-d, %Y"
    })
    .to_string()
}
