//! Personal task reservations share the timeline's lanes, never event actions.
//! Event ids are nonnegative, -1 means empty time, -2 and below index tasks.
use super::{feed, jobs, ui};
use crate::Gui;
use jiff::{Timestamp, ToSpan, civil::Date};
use slint::{ComponentHandle, SharedString};
use std::{cell::RefCell, collections::HashMap};
use thurn_app::{
    events::{layout::wall_minutes, text::hm},
    events::tasks as planning,
    tasks::availability::Period,
};
use thurn_pim::calendar::{self as cal, TaskItem, WorkBlock};

#[derive(Default)]
pub(super) struct State {
    items: RefCell<Vec<TaskItem>>,
    ids: RefCell<HashMap<String, usize>>,
    dragging: RefCell<Option<(i32, i64)>>,
    busy: RefCell<Vec<Period>>,
}

fn index(id: i32) -> usize {
    (-2 - id) as usize
}

pub(super) fn load(g: &Gui) {
    let state = &g.calendar.work;
    let cals = g.calendar.cals.borrow();
    let items = planning::work_items(&g.store, &cals, &g.calendar.task_objects.borrow());
    state
        .ids
        .replace(items.iter().enumerate().map(|(i, r)| (r.id(), i)).collect());
    state.items.replace(items);
}

fn writable(g: &Gui, row: &TaskItem) -> bool {
    !row.workflow.project
        && feed::calendar(g, row.task.calendar).is_some_and(|c| row.task.check_edit(&c).is_ok())
}

pub(super) fn side(g: &Gui, task: &cal::Task) -> (SharedString, SharedString) {
    let state = &g.calendar.work;
    let id = task.binding.id.to_string();
    let Some(&i) = state.ids.borrow().get(&id) else {
        return Default::default();
    };
    let items = state.items.borrow();
    let r = &items[i];
    let text = if let Some((start, _)) = r.work_block().and_then(WorkBlock::bounds) {
        let at = g.calendar.tz.get().display(start);
        format!("Planned · {} {}", at.strftime("%b %-d"), at.strftime(hm()))
    } else if let Some(n) = r.workflow.estimate_minutes {
        format!("Estimate · {n} min")
    } else {
        String::new()
    };
    (
        if writable(g, r) {
            id.into()
        } else {
            SharedString::new()
        },
        text.into(),
    )
}

pub(super) fn open(g: &Gui, id: i32) {
    let key = g
        .calendar
        .work
        .items
        .borrow()
        .get(index(id))
        .map(TaskItem::id);
    if let Some(key) = key {
        g.reveal_task(&key);
    }
}

pub(super) fn busy(g: &Gui, events: impl Iterator<Item = Period>) {
    g.calendar.work.busy.replace(events.collect());
}

fn conflict(g: &Gui, i: usize, span: Period) -> bool {
    let state = &g.calendar.work;
    planning::conflict(&state.items.borrow(), &state.busy.borrow(), i, span)
}

pub(super) fn blocks(g: &Gui, day: Date) -> Vec<(i64, i64, ui::Timed)> {
    let from = feed::midnight(g, day);
    let to = feed::midnight(g, day + 1.day());
    let zone = g.calendar.tz.get();
    g.calendar
        .work
        .items
        .borrow()
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let span = r.work_block()?.bounds()?;
            let (start, end) = (zone.display(span.0), zone.display(span.1));
            if start >= to || end <= from {
                return None;
            }
            let conflict = conflict(g, i, span);
            let time = format!("{} – {}", start.strftime(hm()), end.strftime(hm()));
            let label = if conflict { "Conflict" } else { "Task" };
            let title = feed::line(&r.task.summary);
            let item = ui::Timed {
                id: -2 - i as i32,
                title: format!("{label} · {title}").into(),
                tip: format!(
                    "{title} · {time} · {}",
                    if conflict {
                        "Overlaps other plans"
                    } else {
                        "Open in Tasks"
                    }
                )
                .into(),
                colour: feed::colour(g, r.task.calendar),
                time: time.into(),
                conflict,
                can_move: writable(g, r),
                ..Default::default()
            };
            Some((
                wall_minutes(start.max(from), day),
                wall_minutes(end.min(to), day),
                item,
            ))
        })
        .collect()
}

pub(super) fn cancel(g: &Gui) {
    g.calendar.work.dragging.take();
}

pub(super) fn grab(g: &Gui, id: i32, at: i64, day: i32) {
    let Some(&date) = g.calendar.days.borrow().get(day as usize) else {
        return;
    };
    let items = g.calendar.work.items.borrow();
    let Some(r) = items.get(index(id)).filter(|r| writable(g, r)) else {
        return;
    };
    let Some((start, _)) = r.work_block().and_then(WorkBlock::bounds) else {
        return;
    };
    let minutes = wall_minutes(g.calendar.tz.get().display(start), date);
    g.calendar.work.dragging.replace(Some((id, at - minutes)));
}

fn placement(g: &Gui, id: i32, day: i32, minute: i64) -> Option<(WorkBlock, bool)> {
    let date = *g.calendar.days.borrow().get(day as usize)?;
    let items = g.calendar.work.items.borrow();
    let row = items.get(index(id))?;
    if !writable(g, row) {
        return None;
    }
    let block = planning::placement(row, g.calendar.tz.get(), date, minute, Timestamp::now())?;
    let span = block.bounds()?;
    Some((block, conflict(g, index(id), span)))
}

fn preview(g: &Gui, cal: &ui::Cal<'_>, id: i32, day: i32, minute: i64) -> bool {
    let Some((block, conflict)) = placement(g, id, day, minute) else {
        cal.set_shadow(Default::default());
        return false;
    };
    let task = &g.calendar.work.items.borrow()[index(id)].task;
    let start = minute as i32;
    let end = start + i32::from(block.minutes);
    let label = if conflict { "Conflict" } else { "Task" };
    cal.set_shadow(ui::Shadow {
        active: true,
        id,
        day,
        start,
        end,
        label: format!(
            "{label} · {:02}:{:02} – {:02}:{:02}",
            start / 60,
            start % 60,
            end / 60,
            end % 60
        )
        .into(),
        colour: feed::colour(g, task.calendar),
    });
    true
}

pub(super) fn drag(g: &Gui, cal: &ui::Cal<'_>, day: i32, at: i64) -> bool {
    let Some((id, offset)) = *g.calendar.work.dragging.borrow() else {
        return false;
    };
    preview(g, cal, id, day, at - offset);
    true
}

pub(super) fn release(g: &Gui, cal: &ui::Cal<'_>) -> bool {
    let Some((id, _)) = g.calendar.work.dragging.take() else {
        return false;
    };
    let shadow = cal.get_shadow();
    cal.set_shadow(Default::default());
    if shadow.active && shadow.id == id {
        save(g, id, shadow.day, shadow.start.into());
    } else {
        super::status(g, "Choose a future time within the task dates.");
    }
    true
}

fn save(g: &Gui, id: i32, day: i32, at: i64) {
    let Some((block, conflict)) = placement(g, id, day, at) else {
        return;
    };
    let row = g.calendar.work.items.borrow()[index(id)].clone();
    if row.work_block() == Some(block) {
        return;
    }
    let Some(c) = feed::calendar(g, row.task.calendar) else {
        return;
    };
    let job = planning::Write::reserve(&c, row, block, conflict).prepare(g);
    jobs::run_then(g, "Planning work", move |_g| {
        #[cfg(feature = "mail")]
        crate::mail::shell::refresh_side(_g, "tasks");
    }, job);
}

pub(super) fn bind(g: &Gui, w: &ui::CalendarWindow) {
    let (weak, window) = (g.weak(), w.as_weak());
    w.global::<ui::Cal>()
        .on_plan(move |key, day, minute, commit| {
            let (Some(g), Some(w)) = (weak.upgrade(), window.upgrade()) else {
                return;
            };
            let Some(&i) = g.calendar.work.ids.borrow().get(key.as_str()) else {
                return;
            };
            let id = -2 - i as i32;
            let at = super::timeline::snap(minute);
            let cal = w.global::<ui::Cal>();
            if !preview(&g, &cal, id, day, at) {
                if commit {
                    super::status(&g, "Choose a future time within the task dates.");
                }
                return;
            }
            if commit {
                cal.set_shadow(Default::default());
                save(&g, id, day, at);
            }
        });
}
