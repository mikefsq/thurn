//! Suggestions use local mail history. They do not modify a task unless accepted.
use super::{Model, TaskItem, Timestamp, cal, deadline};
use crate::store::{Row, Store};
use cal::MailSource;
use jiff::civil::Date;
use std::collections::HashSet;

pub fn title(row: &Row) -> String {
    crate::threads::subject_without_prefix(&row.subject).to_owned()
}

/// Local evidence for optional filing suggestions. Never copy the sender or
/// message identifiers into the task's shared fields.
#[derive(Default)]
pub struct Hints {
    pub sender: String,
    pub deadline: Option<Date>,
    pub existing: Option<usize>,
    pub projects: Vec<usize>,
    pub tags: Vec<(i64, String)>,
}

impl Hints {
    pub fn for_message(
        store: &Store,
        m: &Model,
        row: &Row,
        link: &MailSource,
        current: Option<usize>,
        body: &str,
        selection: Option<&str>,
    ) -> Self {
        let name = row.sender.split_whitespace().collect::<Vec<_>>().join(" ");
        let sender = match store.sender_addr(row.id).ok().flatten() {
            Some(email) if !email.is_empty() && !name.eq_ignore_ascii_case(&email) => {
                thurn_store::model::mail::Addr {
                    name: Some(name),
                    email,
                }
                .to_string()
            }
            _ => name,
        };
        let mut hints = Self {
            sender,
            ..Self::default()
        };
        let today = cal::Tz::LOCAL.now().date();
        let received = Timestamp::from_second(row.date)
            .ok()
            .map(|t| cal::Tz::LOCAL.display(t).date())
            .unwrap_or(today);
        hints.deadline = selection
            .and_then(|text| deadline::suggest("", text, received, today))
            .or_else(|| deadline::suggest(&row.subject, body, received, today));
        let mut seen_tags = HashSet::new();
        let mut add_tag = |list: i64, tag: &String| {
            if !tag.contains(',') && seen_tags.insert((list, tag.to_lowercase())) {
                hints.tags.push((list, tag.clone()));
            }
        };
        let mut history = Vec::new();
        for (i, item) in m.items.iter().enumerate() {
            if current == Some(i) {
                continue;
            }
            let Some(source) = &item.workflow.source else {
                continue;
            };
            if source.same_message(link) {
                if !item.finished() {
                    hints.existing.get_or_insert(i);
                }
            } else if !source.referenced_by(link, &row.refs) {
                if source.same_sender(link) {
                    history.push(i);
                }
                continue;
            }
            if let Some(p) = m.project_of(i)
                && !m.items[p].finished()
                && !m.context[p].unresolved
                && !hints.projects.contains(&p)
            {
                hints.projects.push(p);
            }
            for tag in &item.task.categories {
                add_tag(item.task.calendar, tag);
            }
        }
        // A conversation wins over sender history. Never guess between projects.
        let direct: HashSet<_> = hints
            .projects
            .iter()
            .map(|&i| m.items[i].task.calendar)
            .collect();
        for i in history {
            let item = &m.items[i];
            if !direct.contains(&item.task.calendar)
                && let Some(p) = m.project_of(i)
                && !m.items[p].finished()
                && !m.context[p].unresolved
                && !hints.projects.contains(&p)
            {
                hints.projects.push(p);
            }
            for tag in &item.task.categories {
                add_tag(item.task.calendar, tag);
            }
        }
        // Only recognize mail keywords already used as tags in this task list.
        if !row.keywords.is_empty() {
            for item in &m.items {
                for tag in &item.task.categories {
                    if row
                        .keywords
                        .split_whitespace()
                        .any(|word| word.eq_ignore_ascii_case(tag))
                    {
                        add_tag(item.task.calendar, tag);
                    }
                }
            }
        }
        hints
    }

    pub fn project(&self, model: &Model, calendar: i64, editing: &[TaskItem]) -> Option<usize> {
        let mut matches = self.projects.iter().copied().filter(|&i| {
            model.items[i].task.calendar == calendar
                && !super::editor::contains_branch(model, editing, i)
        });
        let project = matches.next()?;
        matches.next().is_none().then_some(project)
    }

    pub fn tags_for(&self, calendar: i64, current: &[String]) -> Vec<String> {
        self.tags
            .iter()
            .filter(|(id, tag)| {
                *id == calendar && !current.iter().any(|name| name.eq_ignore_ascii_case(tag))
            })
            .map(|(_, tag)| tag.clone())
            .collect()
    }
}
