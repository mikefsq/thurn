//! Resolve private task links once per task refresh, across every reader.
use super::{Gui, Pane, pane::model, panes};
use crate::ui::mail::LinkedTask;
use std::{cell::RefCell, rc::Rc};
use thurn_pim::calendar::{Assignment, MailSource};

struct Link {
    id: String,
    title: String,
    source: MailSource,
    assignment: Assignment,
    finished: bool,
}

#[derive(Default)]
pub(super) struct Links {
    cache: RefCell<Option<Vec<Link>>>,
    request: RefCell<Option<Rc<()>>>,
}

pub fn task_text(g: &Gui, id: i64) -> String {
    panes(g)
        .into_iter()
        .find(|p| p.ready() && p.id() == Some(id))
        .map(|p| p.ui.get_text().chars().take(8192).collect())
        .unwrap_or_default()
}

pub fn tasks_changed(g: &Gui) {
    let links = &g.mail.reader.links;
    links.cache.take();
    links.request.take();
    for p in panes(g) {
        if p.ready() {
            show(g, &p);
        }
    }
}

pub(super) fn show(g: &Gui, p: &Pane) {
    p.ui.set_tasks(Default::default());
    let links = &g.mail.reader.links;
    let target = p.target.borrow();
    let Some(row) = target.as_ref().filter(|r| r.id >= 0) else {
        return;
    };
    if let Some(cache) = links.cache.borrow().as_ref() {
        if cache.is_empty() {
            return;
        }
        let Ok(source) = MailSource::capture(&g.store, row) else {
            return;
        };
        let incoming = !matches!(
            g.store
                .folder_special(row.folder_id)
                .ok()
                .flatten()
                .as_deref(),
            Some("sent" | "drafts" | "outbox")
        );
        let mut tasks: Vec<_> = cache
            .iter()
            .filter_map(|link| {
                let reply = !link.source.same_message(&source);
                if reply && (link.finished || !link.source.referenced_by(&source, &row.refs)) {
                    return None;
                }
                let follow_up = incoming && reply && !link.assignment.is_mine();
                let status = match &link.assignment {
                    _ if link.finished => "Completed task".to_owned(),
                    _ if follow_up => "Reply in thread · Check this follow-up".to_owned(),
                    Assignment::Waiting(name) => format!("Waiting for {name}"),
                    Assignment::Delegated(name) => format!("Delegated to {name}"),
                    Assignment::Mine if reply => "Task in this conversation".into(),
                    Assignment::Mine => "Linked task".into(),
                };
                Some(LinkedTask {
                    id: link.id.as_str().into(),
                    title: link.title.as_str().into(),
                    status: status.into(),
                    reply: follow_up,
                })
            })
            .collect();
        tasks.sort_by_key(|t| !t.reply);
        p.ui.set_tasks(model(tasks));
        return;
    }
    if links.request.borrow().is_some() {
        return;
    }
    let token = Rc::new(());
    let request = Rc::downgrade(&token);
    links.request.replace(Some(token));
    let (paths, cfg, weak) = (g.paths.clone(), g.cfg(), g.weak());
    thurn_app::runtime::spawn(async move {
        let result =
            thurn_app::jobs::work("mail-task-links", move || -> anyhow::Result<Vec<Link>> {
                let store = thurn_store::store::Store::open_reader(&paths)?;
                let tasks = thurn_app::tasks::Model::load(&store, &cfg)?;
                Ok(tasks
                    .items
                    .into_iter()
                    .filter_map(|r| {
                        Some(Link {
                            id: r.id(),
                            finished: r.finished(),
                            title: r.task.summary,
                            source: r.workflow.source?,
                            assignment: r.workflow.assignment,
                        })
                    })
                    .collect())
            })
            .await;
        let Some(g) = weak.upgrade().filter(|_| request.upgrade().is_some()) else {
            return;
        };
        let links = &g.mail.reader.links;
        links.request.take();
        if let Ok(Ok(cache)) = result {
            links.cache.replace(Some(cache));
            for pane in panes(&g) {
                if pane.ready() {
                    show(&g, &pane);
                }
            }
        }
    });
}
