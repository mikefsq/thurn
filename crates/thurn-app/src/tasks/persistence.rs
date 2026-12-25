//! A window owns a bounded history. Writes, reversals and follow-up sync
//! requests finish even when the initiating window closes.
use super::*;
use crate::{App, jobs, runtime};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

const LIMIT: usize = 50;
#[derive(Default, Clone)]
pub struct History(Rc<State>);
#[derive(Default)]
struct State {
    entries: RefCell<Vec<Undo>>,
    busy: Cell<bool>,
}
impl History {
    pub fn len(&self) -> usize {
        self.0.entries.borrow().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn set_tag(&self, tag: Option<organize::TagUndo>) {
        if let Some(entry) = self.0.entries.borrow_mut().last_mut() {
            entry.tag = tag;
        }
    }
}

struct Undo {
    receipt: Arc<cal::TaskReceipt>,
    pub tag: Option<organize::TagUndo>,
    review: Option<String>,
    today: Vec<(String, bool)>,
}

pub struct Batch {
    actions: Vec<TaskAction>,
    project: Option<String>,
    destination: Option<TaskItem>,
    folder: Option<String>,
    review: Option<String>,
    pub today: Vec<(String, bool)>,
    pub filing: bool,
}

pub struct Saved {
    pub created: Option<String>,
    pub folder: Option<String>,
    pub remote: bool,
    pub today: Vec<(String, bool)>,
}

pub struct Restored {
    pub tag: Option<organize::TagUndo>,
    pub review: Option<String>,
    pub today: Vec<(String, bool)>,
    pub remote: bool,
}

impl Batch {
    pub fn new(
        actions: Vec<TaskAction>,
        project: Option<String>,
        destination: Option<TaskItem>,
        view: &str,
        reviewing: Option<&str>,
    ) -> Self {
        let folder = view
            .strip_prefix("folder:")
            .filter(
                |_| matches!(actions.first(),Some(TaskAction::Create(_,_,flow)) if flow.project),
            )
            .map(str::to_owned);
        let filing = matches!(actions.as_slice(),[TaskAction::Edit(row,_,flow)] if row.workflow.inbox && !flow.inbox);
        let review = reviewing
            .filter(|id| {
                view == "Review"
                    && actions.iter().any(|action| {
                        matches!(action, TaskAction::Edit(row, _, flow)
                if row.id() == *id && row.workflow.review != flow.review)
                    })
            })
            .map(str::to_owned);
        let today = if view == "Today" {
            actions
                .iter()
                .filter_map(|a| match a {
                    TaskAction::Change(row, TaskChange::SetDone(done)) => Some((row.id(), *done)),
                    _ => None,
                })
                .collect()
        } else {
            vec![]
        };
        Self {
            actions,
            project,
            destination,
            folder,
            review,
            today,
            filing,
        }
    }
}

fn refresh(app: &App, receipt: &cal::TaskReceipt) {
    let accounts: HashSet<_> = receipt
        .operations
        .iter()
        .map(|(account, _)| account)
        .collect();
    for account in accounts {
        app.calendar_sync.request_for(account.clone());
    }
    app.tasks_updated();
    app.refresh_reminders();
    runtime::wake();
}

impl App {
    pub fn save_task_edit(
        &self,
        batch: Batch,
        history: History,
        done: impl FnOnce(Result<Option<Saved>, String>) + 'static,
    ) {
        if history.0.busy.replace(true) {
            return done(Err("Saving tasks…".into()));
        }
        let (weak, paths, cfg) = (self.weak.clone(), self.paths.clone(), self.cfg());
        let Batch {
            actions,
            project,
            destination,
            folder,
            review,
            today,
            ..
        } = batch;
        runtime::spawn(async move {
            let result = jobs::work("task-save", move || {
                cal::save_task_batch(
                    &paths,
                    &cfg,
                    &actions,
                    project.as_deref(),
                    destination.as_ref(),
                )
                .map_err(|e| format!("{e:#}"))
            })
            .await
            .and_then(|r| r);
            history.0.busy.set(false);
            let Some(app) = weak.upgrade() else { return };
            done(result.map(|receipt| {
                if receipt.is_empty() {
                    return None;
                }
                refresh(&app, &receipt);
                let saved = Saved {
                    created: receipt.selected.clone(),
                    remote: !receipt.operations.is_empty(),
                    folder,
                    today: today.clone(),
                };
                let mut entries = history.0.entries.borrow_mut();
                entries.push(Undo {
                    receipt: Arc::new(receipt),
                    tag: None,
                    review,
                    today,
                });
                if entries.len() > LIMIT {
                    entries.remove(0);
                }
                Some(saved)
            }));
        });
    }

    pub fn undo_task_edit(
        &self,
        history: History,
        done: impl FnOnce(Result<Restored, String>) + 'static,
    ) {
        // Keep the receipt until the worker succeeds. A conflicting edit or
        // interrupted worker must leave the original undo available.
        let receipt = history
            .0
            .entries
            .borrow()
            .last()
            .map(|entry| entry.receipt.clone());
        let Some(receipt) = receipt else {
            return done(Err(
                "No more changes here. Manage Lists shows recent synced changes.".into(),
            ));
        };
        if history.0.busy.replace(true) {
            return done(Err("Saving tasks…".into()));
        }
        let (weak, paths, cfg) = (self.weak.clone(), self.paths.clone(), self.cfg());
        runtime::spawn(async move {
            let result = jobs::work("task-undo", move || {
                receipt.undo(&paths, &cfg).map_err(|e| format!("{e:#}"))
            })
            .await
            .and_then(|r| r);
            history.0.busy.set(false);
            let Some(app) = weak.upgrade() else { return };
            done(result.map(|reversed| {
                let mut entries = history.0.entries.borrow_mut();
                let entry = entries.pop().expect("one task write per history at a time");
                // Multiple offline edits can share one confirmed server operation.
                if !reversed.is_empty() {
                    entries.retain_mut(|older| {
                        let receipt =
                            Arc::get_mut(&mut older.receipt).expect("older receipt is idle");
                        receipt.operations.retain(|(_, id)| !reversed.contains(id));
                        !receipt.is_empty()
                    });
                }
                drop(entries);
                refresh(&app, &entry.receipt);
                Restored {
                    tag: entry.tag,
                    review: entry.review,
                    today: entry.today,
                    remote: !reversed.is_empty(),
                }
            }));
        });
    }
}

pub fn acknowledge(held: &mut HashSet<String>, changes: &[(String, bool)], undo: bool) {
    for (id, done) in changes {
        if *done != undo {
            held.insert(id.clone());
        } else {
            held.remove(id);
        }
    }
}
