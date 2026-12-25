//! Day and week views: hours grid and drags.
use super::{feed::{self, between, midnight, today}, ui, work};
use crate::Gui;
use jiff::{SignedDuration, ToSpan, civil::{Date, Time}};
use slint::{Color, ComponentHandle, ModelRc, VecModel};
use thurn_app::{events::{layout::{Drag, SNAP, day_layout, last_day, wall_minutes}, save::{Scope, Target}, text::{hm, meeting_notice, twelve_hour}}, runtime};
use thurn_pim::calendar::{self as cal, CalendarTime, Edit, Occurrence, Repeat};

pub fn show(g: &Gui, cal: &ui::Cal<'_>, days: Vec<Date>) {
    let after = days[days.len() - 1] + 1.day();
    let (all_day, timed): (Vec<_>, Vec<_>) = between(g, days[0], after).into_iter().partition(|o| o.all_day);
    let anchor = g.calendar.anchor.get();
    cal.set_chosen(days.iter().position(|d| *d == anchor).map_or(-1, |i| i as i32));
    cal.set_days(ModelRc::new(VecModel::from_iter(days.iter().map(|&day| ui::DayInfo {
        label: day.strftime("%a %-d").to_string().into(),
        today: day == today(g),
        weekend: day.weekday().to_monday_one_offset() >= 6,
        chips: ModelRc::new(VecModel::from_iter(all_day.iter()
            .filter(|o| o.start.date() <= day && o.end > midnight(g, day)).map(|o| feed::chip(g, o)))),
        ..Default::default()
    }))));
    work::busy(g, all_day.iter().chain(&timed).filter(|o| o.busy).map(|o| (o.start.instant, o.end.instant)));
    let mut boxes = Vec::new();
    for (column, &day) in days.iter().enumerate() {
        let (from, to) = (midnight(g, day), midnight(g, day + 1.day()));
        let parts: Vec<&Occurrence> = timed.iter().filter(|o| o.start < to && (o.end > from || o.start >= from)).collect();
        let mut spans: Vec<_> = parts.iter().map(|o| (wall_minutes(o.start.max(from), day), wall_minutes(o.end.min(to), day))).collect();
        let blocks = work::blocks(g, day);
        spans.extend(blocks.iter().map(|(start, end, _)| (*start, *end)));
        for (k, start, end, lane, lanes) in day_layout(&spans) {
            if k >= parts.len() {
                boxes.push(ui::Timed {
                    day: column as i32, start: start as i32, end: end as i32, lane: lane as i32, lanes: lanes as i32,
                    ..blocks[k - parts.len()].2.clone()
                });
                continue;
            }
            let chip = feed::chip(g, parts[k]);
            boxes.push(ui::Timed {
                id: chip.id, day: column as i32, start: start as i32, end: end as i32, lane: lane as i32, lanes: lanes as i32,
                title: chip.title, time: chip.time, place: feed::line(&parts[k].location), tip: chip.tip, colour: chip.colour,
                conflict: false, can_move: chip.can_move, can_add: chip.can_add,
            });
        }
    }
    cal.set_timed(ModelRc::new(VecModel::from(boxes)));
    let prefs = feed::prefs(g);
    cal.set_work_start(prefs.day_start.unwrap_or(8).min(23) as i32);
    cal.set_work_end(prefs.day_end.unwrap_or(18).min(24) as i32);
    cal.set_hours(super::views::strings((0..24).map(|h| {
        if twelve_hour() { Time::constant(h, 0, 0, 0).strftime("%-I %p").to_string() } else { format!("{h:02}:00") }
    })));
    if let Some(hour) = g.calendar.scroll_to.take() { cal.set_scroll(-hour * cal.get_hour()); }
    g.calendar.days.replace(days);
    clock(g, cal);
}

/// The first working hour, with half an hour above it.
pub fn work_start(g: &Gui) -> f32 { (feed::prefs(g).day_start.unwrap_or(8) as f32 - 0.5).max(0.) }

/// Move the line of the current time.
pub fn clock(g: &Gui, cal: &ui::Cal<'_>) {
    let now = g.calendar.tz.get().now();
    cal.set_now_day(g.calendar.days.borrow().iter().position(|d| *d == now.date()).map_or(-1, |i| i as i32));
    cal.set_now_minute(wall_minutes(now, now.date()) as i32);
    cal.set_now_label(now.strftime(hm()).to_string().into());
}

pub(super) fn snap(minute: i32) -> i64 { i64::from(minute).clamp(0, 24 * 60 - SNAP) / SNAP * SNAP }

pub fn grab(g: &Gui, id: i32, resize: bool, day: i32, minute: i32) {
    let at = snap(minute);
    g.calendar.drag.take();
    g.calendar.ghost.take();
    work::cancel(g);
    if id < -1 { return work::grab(g, id, at, day); }
    let drag = match feed::shown(g, id) {
        Some(o) if feed::read_only(g, o.calendar) => None,
        Some(occ) if resize => Some(Drag::Resize { occ }),
        Some(occ) => Some(Drag::Move { grab: at - wall_minutes(occ.start, occ.start.date()), occ }),
        None => Some(Drag::Create { day: day as usize, at }),
    };
    g.calendar.drag.replace(drag);
    g.calendar.ghost.set(None);
}

pub fn drag_to(g: &Gui, cal: &ui::Cal<'_>, day: i32, minute: i32) {
    if work::drag(g, cal, day, snap(minute)) { return; }
    let Some(drag) = g.calendar.drag.borrow().clone() else { return };
    let calendar = match &drag {
        Drag::Move { occ, .. } | Drag::Resize { occ } => Some(occ.calendar),
        Drag::Create { .. } => g.calendar.cals.borrow().iter().find(|c| c.can_add() && c.has_events()).map(|c| c.id),
    };
    let id = match &drag {
        Drag::Move { occ, .. } | Drag::Resize { occ } => g.calendar.shown.borrow().iter().position(|o| o.url == occ.url && o.start == occ.start).map_or(-1, |i| i as i32),
        Drag::Create { .. } => -1,
    };
    let ghost = drag.ghost(day.max(0) as usize, snap(minute), &g.calendar.days.borrow());
    g.calendar.ghost.set(Some(ghost));
    let clock = |m: i64| format!("{:02}:{:02}", m / 60, m % 60);
    cal.set_shadow(ui::Shadow {
        active: true, id, day: ghost.day as i32, start: ghost.start as i32, end: ghost.end as i32,
        label: format!("{} – {}", clock(ghost.start), clock(ghost.end.min(24 * 60))).into(),
        colour: calendar.map_or(Color::from_rgb_u8(0, 0, 255), |id| feed::colour(g, id)),
    });
}

pub fn cancel(g: &Gui, cal: &ui::Cal<'_>) {
    g.calendar.drag.take();
    g.calendar.ghost.take();
    work::cancel(g);
    cal.set_shadow(Default::default());
}

pub fn release(g: &Gui, cal: &ui::Cal<'_>) {
    if work::release(g, cal) { return; }
    let (drag, ghost) = (g.calendar.drag.take(), g.calendar.ghost.take());
    cal.set_shadow(Default::default());
    let (Some(drag), Some(ghost)) = (drag, ghost) else { return };
    let Some(day) = g.calendar.days.borrow().get(ghost.day).copied() else { return };
    match drag {
        Drag::Create { .. } => {
            let at = |minutes| day.to_datetime(Time::MIN) + SignedDuration::from_mins(minutes);
            super::editor::new_event(g, at(ghost.start), at(ghost.end.max(ghost.start + 30)), false);
        }
        Drag::Move { occ, .. } => if let (Some(start), Some(end)) = (feed::at(g, day, ghost.start), feed::at(g, day, ghost.end)) {
            reschedule(g, occ, start, end);
        },
        Drag::Resize { occ } => if let Some(end) = feed::at(g, day, ghost.end) {
            let start = occ.start;
            reschedule(g, occ, start, end);
        },
    }
}

/// Move an event. A repeating one first asks which dates to change.
pub fn reschedule(g: &Gui, occ: Occurrence, start: CalendarTime, end: CalendarTime) {
    if start == occ.start && end == occ.end { return; }
    let Some((object, calendar)) = feed::editable(g, &occ) else { return };
    let Ok(account) = g.cfg().pim_account(&calendar.account) else { return };
    let target = Target { cfg: (*g.cfg()).clone(), paths: g.paths.clone(), account, calendar };
    // The event keeps its own zone, whatever zone the view shows.
    let zone = occ.tzid.as_deref().map_or(g.calendar.tz.get(), cal::zone);
    let (from, to) = if occ.all_day {
        (start.date().to_datetime(Time::MIN), last_day(end).max(start.date()).to_datetime(Time::MIN))
    } else {
        (start.in_zone(zone).datetime(), end.in_zone(zone).datetime())
    };
    let edit = Edit {
        summary: occ.summary.clone(),
        location: occ.location.clone(),
        description: occ.description.clone(),
        all_day: occ.all_day,
        start: from,
        end: to,
        repeat: Repeat::Keep,
        tz: occ.tzid.clone().or_else(|| feed::tz_name(g)),
        ..Default::default()
    };
    let detail = format!("{}\nNew start · {} {}", meeting_notice(&object, &occ, &target.calendar), from.strftime(&format!("%a %-d %b %Y {}", hm())), zone.name());
    let weak = g.weak();
    runtime::spawn(async move {
        let Some(g) = weak.upgrade() else { return };
        let frame = g.calendar.frame.borrow().clone();
        let scope = if occ.recurring {
            let scopes = &[Scope::One, Scope::Following, Scope::Series];
            let Some(scope) = super::dialogs::scope(&g, frame.as_ref(), &occ.summary, &detail, scopes).await else { return };
            Some(scope)
        } else { None };
        super::jobs::run(&g, "Saving", move || target.reschedule(&object, &occ, &edit, scope, (start, end), zone));
    });
}

/// Wire the hours grid.
pub fn bind(g: &Gui, window: &ui::CalendarWindow) {
    let cal = window.global::<ui::Cal>();
    let on = |run: fn(&Gui, &ui::Cal<'_>)| {
        let (g, w) = (g.weak(), window.as_weak());
        move || if let (Some(g), Some(w)) = (g.upgrade(), w.upgrade()) { run(&g, &w.global::<ui::Cal>()); }
    };
    cal.on_release(on(release));
    cal.on_cancel(on(cancel));
    cal.on_clock(on(clock));
    let weak = g.weak();
    cal.on_grab(move |id, resize, day, minute| if let Some(g) = weak.upgrade() { grab(&g, id, resize, day, minute); });
    let (weak, w) = (g.weak(), window.as_weak());
    cal.on_drag_to(move |day, minute| if let (Some(g), Some(w)) = (weak.upgrade(), w.upgrade()) { drag_to(&g, &w.global::<ui::Cal>(), day, minute); });
}
