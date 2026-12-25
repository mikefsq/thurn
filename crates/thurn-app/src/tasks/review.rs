//! Stable review traversal across local edits and refreshes.
use super::*;

pub fn queue(
    m: &Model,
    today: Date,
    current: &mut Option<String>,
    previous: &mut Vec<String>,
) -> Vec<usize> {
    let mut queue: Vec<_> = m
        .items
        .iter()
        .enumerate()
        .filter(|(i, r)| outline::matches_view("Review", r, &m.context[*i], today))
        .map(|(i, _)| i)
        .collect();
    queue.sort_by_key(|&i| &m.items[i].workflow.review);
    // Follow the old queue across a save or sync, even if several projects
    // left it or new projects stand ahead of the cursor.
    let order: Vec<_> = queue.iter().map(|&i| m.items[i].id()).collect();
    if current.as_ref().is_none_or(|id| !order.contains(id)) {
        let remaining: HashSet<_> = order.iter().collect();
        *current = previous
            .iter()
            .position(|id| Some(id) == current.as_ref())
            .and_then(|pos| {
                previous[pos + 1..]
                    .iter()
                    .chain(&previous[..pos])
                    .find(|id| remaining.contains(id))
                    .cloned()
            })
            .or_else(|| order.first().cloned());
    }
    *previous = order;
    queue
}

pub fn mark_reviewed(m: &Model, ids: &[usize], today: Date) -> Result<Vec<TaskAction>> {
    let mut actions = Vec::new();
    for &i in ids {
        let item = &m.items[i];
        let mut flow = item.workflow.clone();
        if !flow.project {
            anyhow::bail!("Choose projects to review.");
        }
        if flow.review_days == 0 {
            flow.review_days = 7;
        }
        let Ok(next) = today.checked_add(i64::from(flow.review_days).days()) else {
            anyhow::bail!("Review date is out of range.")
        };
        flow.last_review = Some(today.to_string());
        flow.review = Some(next.to_string());
        actions.push(TaskAction::Edit(
            Box::new(item.clone()),
            TaskEdit::default(),
            flow,
        ));
    }
    Ok(actions)
}

pub fn reschedule(item: &TaskItem, date: Option<TaskDate>) -> TaskAction {
    let mut flow = item.workflow.clone();
    flow.review = match date {
        Some(TaskDate::Day(d)) => Some(d.to_string()),
        _ => {
            flow.review_days = 0;
            None
        }
    };
    TaskAction::Edit(Box::new(item.clone()), TaskEdit::default(), flow)
}

pub fn interval(item: &TaskItem, text: &str) -> Result<TaskAction> {
    let mut flow = item.workflow.clone();
    flow.review_days = text
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|d| *d > 0)
        .context("Enter a positive number of days.")?;
    Ok(TaskAction::Edit(
        Box::new(item.clone()),
        TaskEdit::default(),
        flow,
    ))
}
