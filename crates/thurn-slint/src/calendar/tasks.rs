//! Tasks panel of the calendar window.
use super::{dialogs, feed::{self, calendar_label}, ui, views, window};
use crate::Gui;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::collections::HashSet;
use thurn_app::events::{tasks as planning, text::hm};
use thurn_pim::calendar::{self as cal, Calendar, CollectionKind, TaskChange, TaskListId};

/// Show a list that was just created.
pub fn show_tasks_list(g: &Gui, list: TaskListId) {
    g.calendar.task_scope.set(Some(list));
    if let Some(w) = window::screen(g) { w.set_tasks_visible(true); }
    fill(g);
}

/// List a new task goes to.
fn target<'a>(g: &Gui, cals: &'a [Calendar]) -> anyhow::Result<&'a Calendar> {
    planning::target(&g.cfg(), &g.store, cals, g.calendar.task_scope.get())
}

/// Open tasks by due date, then done ones if shown.
pub fn fill(g: &Gui) {
    let Some(w) = window::screen(g) else { return };
    let side = w.global::<ui::Side>();
    let state = &g.calendar;
    let cals = state.cals.borrow().clone();
    let lists: Vec<_> = cals.iter().filter(|c| c.has_tasks() && c.tasks_visible(&g.store).unwrap_or(false)).cloned().collect();
    let ids: Vec<_> = lists.iter().map(Calendar::task_list_id).collect();
    let scope = state.task_scope.get();
    let mut names = vec!["All Tasks".to_owned()];
    names.extend(lists.iter().map(|c| calendar_label(g, c)));
    let index = scope.map_or(0, |id| ids.iter().position(|i| *i == id).map_or_else(|| {
        names.push("List unavailable".into());
        names.len() - 1
    }, |i| i + 1));
    side.set_lists(views::strings(names));
    side.set_list(index as i32);
    side.set_lists_visible(!lists.is_empty() || scope.is_some());
    state.task_lists.replace(ids);
    let target = target(g, &cals);
    side.set_can_add_task(target.is_ok());
    side.set_destination(match target {
        Ok(c) => format!("New tasks in {}", calendar_label(g, c)),
        Err(e) => e.to_string(),
    }.into());
    side.set_no_lists(!cals.iter().any(Calendar::can_create_task));

    let visible: Vec<_> = lists.into_iter().filter(|c| scope.is_none_or(|id| c.task_list_id() == id)).collect();
    let mut tasks = cal::tasks(&visible, &state.task_objects.borrow());
    let parents: HashSet<_> = tasks.iter().filter_map(|t| Some((t.calendar, t.parent.clone()?))).collect();
    let is_parent = |t: &cal::Task| parents.contains(&(t.calendar, t.binding.uid.clone()));
    let done = side.get_show_done();
    tasks.retain(|t| done || !(t.done || t.cancelled));
    let today = feed::today(g);
    side.set_tasks(ModelRc::new(VecModel::from_iter(tasks.iter().map(|t| {
        let list = visible.iter().find(|c| c.id == t.calendar);
        let refused = list.and_then(|c| t.check_change(c, TaskChange::SetDone(!t.done)).err());
        let can_delete = list.is_some_and(|c| t.check_change(c, TaskChange::Delete).is_ok());
        let due = t.due();
        let (plan, work) = super::work::side(g, t);
        ui::SideTask {
            plan, work,
            title: feed::line(&t.summary),
            done: t.done,
            cancelled: t.cancelled,
            can_change: refused.is_none(),
            reason: refused.map(|e| e.to_string()).unwrap_or_default().into(),
            depth: t.depth as i32,
            colour: feed::colour(g, t.calendar),
            pending: t.pending_action().unwrap_or_default().into(),
            late: !t.done && !t.cancelled && due.is_some_and(|d| d.date() < today),
            due: due.map(|d| {
                let format = if t.due_has_time() { format!("%a %-d %b {}", hm()) } else { "%a %-d %b".into() };
                d.strftime(&format).to_string()
            }).unwrap_or_default().into(),
            menu: if !can_delete { "" } else if is_parent(t) { "Manage Subtree…" } else { "Delete Task" }.into(),
        }
    }))));
    state.tasks.replace(tasks.into_iter().map(|t| { let parent = is_parent(&t); (t, parent) }).collect());
}

/// The task, and whether it has subtasks.
fn task(g: &Gui, index: i32) -> Option<(cal::Task, bool)> { g.calendar.tasks.borrow().get(usize::try_from(index).ok()?).cloned() }

fn change(g: &Gui, task: cal::Task, change: TaskChange) {
    let Some(calendar) = feed::calendar(g, task.calendar) else { return };
    let (cfg, paths) = (g.cfg(), g.paths.clone());
    let action = if matches!(change, TaskChange::Delete) { "Deleting" } else { "Saving" };
    super::jobs::run(g, action, move || planning::change(&paths, &cfg, &calendar, task, change));
}

fn add(g: &Gui, title: &str) {
    let title = title.trim().to_owned();
    if title.is_empty() { return; }
    let found = target(g, &g.calendar.cals.borrow()).cloned();
    let calendar = match found {
        Ok(c) => c,
        Err(e) => return super::status(g, &e.to_string()),
    };
    let job = planning::Write::inbox(&calendar, title).prepare(g);
    super::jobs::run_then(g, "Adding the task", move |_g| {
        #[cfg(feature = "mail")]
        crate::mail::shell::refresh_side(_g, "tasks");
    }, job);
}

pub fn bind(g: &Gui, w: &ui::CalendarWindow) {
    super::work::bind(g, w);
    let side = w.global::<ui::Side>();
    let at = |run: fn(&Gui, i32)| {
        let g = g.weak();
        move |index| if let Some(g) = g.upgrade() { run(&g, index); }
    };
    side.on_pick_list(at(|g, index| {
        let scope = match index {
            0 => None,
            i => match g.calendar.task_lists.borrow().get(i as usize - 1) { Some(id) => Some(*id), None => return },
        };
        g.calendar.task_scope.set(scope);
        fill(g);
    }));
    side.on_open_task(at(|g, i| if let Some((t, _)) = task(g, i) { g.reveal_task(&t.binding.id.to_string()); }));
    side.on_task_menu(at(|g, i| {
        let Some((t, parent)) = task(g, i) else { return };
        if parent { g.reveal_task(&t.binding.id.to_string()); } else { change(g, t, TaskChange::Delete); }
    }));
    let weak = g.weak();
    side.on_set_done(move |i, done| if let Some(g) = weak.upgrade() && let Some((t, _)) = task(&g, i) { change(&g, t, TaskChange::SetDone(done)); });
    let weak = g.weak();
    side.on_add_task(move |title| if let Some(g) = weak.upgrade() { add(&g, &title); });
    let plain = |run: fn(&Gui)| {
        let g = g.weak();
        move || if let Some(g) = g.upgrade() { run(&g); }
    };
    side.on_fill_tasks(plain(fill));
    side.on_create_list(plain(|g| dialogs::new_collection(g, true, CollectionKind::Tasks)));
    #[cfg(feature = "tasks")]
    side.on_capture(plain(|g| crate::tasks::capture_inbox(g, g.calendar.task_scope.get())));
    #[cfg(not(feature = "tasks"))]
    side.on_capture(plain(|g| g.run("new-task", "")));
    side.on_open_tasks(plain(Gui::tasks_window));
}
