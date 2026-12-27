use super::*;

pub fn term(field: &str, value: &str) -> String {
    if value.contains([' ', '"', '\\']) {
        format!("{field}:\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        format!("{field}:{value}")
    }
}

// Quoted values keep spaces. All terms must match, and a leading minus excludes.
pub fn terms(query: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = query.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' if quoted && matches!(chars.peek(), Some('"' | '\\')) => word.push(chars.next().unwrap()),
            c if c.is_whitespace() && !quoted => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

pub(crate) fn date_matches(value: Option<Date>, q: &str, today: Date) -> bool {
    if q == "none" {
        return value.is_none();
    }
    let Some(date) = value else { return false };
    match q {
        "today" => date == today,
        "tomorrow" => Some(date) == today.checked_add(1.day()).ok(),
        "past" | "overdue" => date < today,
        "future" => date > today,
        "week" => date >= today && date < today.saturating_add(7.days()),
        _ => {
            let parsed = q.trim_start_matches(['<', '>', '=']).parse::<Date>();
            let Ok(d) = parsed else { return false };
            match q.split_once(|c: char| c.is_ascii_digit()).map(|(s, _)| s) {
                Some("<") => date < d,
                Some(">") => date > d,
                Some("<=") => date <= d,
                Some(">=") => date >= d,
                _ => date == d,
            }
        }
    }
}

pub fn matches(m: &Model, i: usize, words: &[String], today: Date) -> bool {
    let r = &m.items[i];
    let t = &r.task;
    let list = || m.labels[m.index(t.calendar)].to_lowercase();
    let hay = std::cell::OnceCell::new();
    words.iter().all(|word| {
        let exclude = word.starts_with('-') && word.len() > 1;
        let word = if exclude { &word[1..] } else { word };
        let found = match word.split_once(':') {
            Some(("tag", v)) => t.categories.iter().any(|s| s.to_lowercase() == v),
            Some(("person", v)) => r.workflow.assignment.person().is_some_and(|p| p.to_lowercase().contains(v)),
            Some(("list", v)) => list().contains(v),
            Some(("project", v)) => {
                let mut root = Some(i);
                while let Some(n) = root {
                    if m.items[n].workflow.project && m.items[n].task.summary.to_lowercase().contains(v) {
                        return !exclude;
                    }
                    root = m.context[n].parent;
                }
                false
            }
            Some(("due", "overdue")) => m.context[i].overdue,
            Some(("due", v)) => date_matches(m.context[i].dates.due().map(|d| d.date()), v, today),
            Some(("planned", v)) => date_matches(m.context[i].dates.planned(), v, today),
            Some(("priority", v)) => v.parse::<u8>() == Ok(t.priority),
            Some(("has", "mail")) => r.workflow.source.is_some(),
            Some(("has", "notes")) => !t.description.is_empty(),
            Some(("has", "tag")) => !t.categories.is_empty(),
            Some(("is", "overdue")) => m.context[i].overdue,
            Some(("is", "repeating")) => {
                r.workflow.repeat_days > 0 || t.repeat_rule.is_some() || !t.exceptions.is_empty()
            }
            Some(("is", "flagged")) => m.context[i].flag_from.is_some(),
            Some(("is", "delegated")) => matches!(r.workflow.assignment, cal::Assignment::Delegated(_)),
            Some(("is", "waiting")) => matches!(r.workflow.assignment, cal::Assignment::Waiting(_)),
            Some(("is", "available")) => m.context[i].available,
            Some(("is", "first")) => m.context[i].first_available,
            Some(("is", "blocked")) => !r.finished() && m.context[i].blocker.is_some(),
            Some(("is", "project")) => r.workflow.project,
            Some(("is", "paused")) => r.workflow.paused,
            Some(("is", "open")) => !r.finished(),
            Some(("is", "done" | "completed")) => t.done,
            Some(("is", "cancelled")) => t.cancelled,
            _ => hay
                .get_or_init(|| {
                    let person = r.workflow.assignment.person().unwrap_or_default();
                    format!("{} {} {} {} {person}", t.summary, t.description, t.categories.join(" "), list()).to_lowercase()
                })
                .contains(word),
        };
        found != exclude
    })
}

#[test]
fn quoted_tags_and_relative_dates() {
    let value = r#"Anne's "phase 1" \ work"#;
    let input = format!("{} -is:done \"annual report\"", term("tag", value));
    assert_eq!(
        terms(&input),
        [format!("tag:{value}"), "-is:done".into(), "annual report".into()]
    );
    let today = jiff::civil::date(2027, 1, 31);
    let later = today + 1.day();
    for q in [
        "tomorrow",
        "future",
        "week",
        ">2027-01-31",
        "<=2027-02-01",
        "2027-02-01",
    ] {
        assert!(date_matches(Some(later), q, today), "{q}");
    }
    for q in ["today", "past", "overdue", "<2027-02-01", ">=2027-02-02", "none"] {
        assert!(!date_matches(Some(later), q, today), "{q}");
    }
    assert!(date_matches(None, "none", today));
}
