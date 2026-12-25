//! What the window shows: the chosen view or search results.
use super::{feed, month, timeline, ui, window, year};
use crate::Gui;
use jiff::{SignedDuration, ToSpan, civil::{Date, Time}};
use slint::{ComponentHandle, DataTransfer, ModelRc, SharedString, VecModel};
use std::{collections::HashSet, rc::Rc};
use thurn_app::events::{layout::{self, last_day}, text::hm};
use thurn_pim::calendar::{self as cal, Alert, Calendar, CalendarTime, Edit, Object, Occurrence, Repeat};

const MAX_FOUND: usize = 400;

/// Payload of a dragged event.
struct Dragged(i32);

pub fn strings<S: Into<SharedString>>(items: impl IntoIterator<Item = S>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from_iter(items.into_iter().map(Into::into)))
}

pub fn redraw(g: &Gui) {
    let state = &g.calendar;
    let Some(w) = window::screen(g) else { return };
    let cal = w.global::<ui::Cal>();
    timeline::cancel(g, &cal);
    state.shown.borrow_mut().clear();
    let (anchor, view) = (state.anchor.get(), state.view.get());
    super::sidebar::show_mini(g, anchor);
    cal.set_view(view);
    cal.set_can_paste(state.copied.borrow().is_some());
    let query = w.get_search().trim().to_lowercase();
    cal.set_searching(!query.is_empty());
    let heading = |strong: String, rest: String| {
        w.set_heading_strong(strong.into());
        w.set_heading(rest.into());
    };
    if !query.is_empty() {
        w.set_back_label(format!("Back to {view:?}").into());
        let count = search(g, &query, &cal);
        return if count == 0 { heading("Search".into(), String::new()) }
            else { heading(format!("Search · {}{count} results", if count == MAX_FOUND { "first " } else { "" }), String::new()) };
    }
    let part = |day: Date, format: &str| day.strftime(format).to_string();
    match view {
        ui::View::Year => { heading(anchor.year().to_string(), String::new()); year::show(g, &cal); }
        ui::View::Month => { heading(part(anchor, "%B"), anchor.year().to_string()); month::show(g, &cal); }
        ui::View::Week => {
            let start = layout::week_start(&feed::prefs(g), anchor);
            heading(part(start, "%B"), start.year().to_string());
            timeline::show(g, &cal, (0..7).map(|i| start + i.days()).collect());
        }
        ui::View::Day => { heading(part(anchor, "%-d %B"), part(anchor, "%Y   %A")); timeline::show(g, &cal, vec![anchor]); }
    }
    // A refresh can renumber the drawn events while the editor stays open.
    if let Some(form) = super::editor::current(g).filter(|f| f.attached())
        && let Some((_, event)) = &form.existing {
        cal.set_editing(super::popover::target(g, event, cal.get_editing()));
    }
}

/// Dates of matching events within ten years. Coming ones first, then the past from the newest.
fn search(g: &Gui, query: &str, cal: &ui::Cal<'_>) -> usize {
    let today = feed::today(g);
    let (from, to, now) = (feed::midnight(g, today - 3653.days()), feed::midnight(g, today + 3653.days()), feed::midnight(g, today));
    feed::load_range(g, from, to);
    let hidden = g.calendar.hidden.borrow().clone();
    let matching: Vec<Object> = g.calendar.objects.borrow().iter().filter(|o| !hidden.contains(&o.calendar))
        .filter(|o| o.ical.children_named("VEVENT").any(|e| ["SUMMARY", "LOCATION", "DESCRIPTION"].iter().any(|k| e.text(k).to_lowercase().contains(query))))
        .cloned().collect();
    let mut found = cal::occurrences(&matching, from, to);
    found.sort_by_key(|o| if o.end >= now { (0, o.start.instant.as_second()) } else { (1, -o.start.instant.as_second()) });
    let mut seen = HashSet::new();
    found.retain(|o| [&o.summary, &o.location, &o.description].iter().any(|s| s.to_lowercase().contains(query))
        && seen.insert((o.calendar, o.uid.clone(), o.instance, o.start.instant)));
    found.truncate(MAX_FOUND);
    cal.set_found(ModelRc::new(VecModel::from_iter(found.iter().map(|o| ui::Found {
        date: o.start.strftime("%a %-d %b %Y").to_string().into(),
        time: if o.all_day { "all-day".into() } else { o.start.strftime(hm()).to_string().into() },
        title: feed::line(&o.summary),
        place: feed::line(&o.location),
        source: feed::calendar(g, o.calendar).map(|c| feed::calendar_label(g, &c)).unwrap_or_default().into(),
        colour: feed::colour(g, o.calendar),
    }))));
    let count = found.len();
    g.calendar.found.replace(found);
    count
}

fn go(g: &Gui, view: ui::View, day: Date) {
    g.calendar.anchor.set(day);
    g.calendar.view.set(view);
    redraw(g);
}

fn day_at(g: &Gui, index: i32) -> Option<Date> { g.calendar.days.borrow().get(usize::try_from(index).ok()?).copied() }

/// Select a day without a rebuild, which would end a running drag.
fn choose_day(g: &Gui, index: i32) {
    let Some(day) = day_at(g, index) else { return };
    if g.calendar.anchor.replace(day) == day { return; }
    if let Some(w) = window::screen(g) { w.global::<ui::Cal>().set_chosen(index); }
    super::sidebar::show_mini(g, day);
}

fn open(g: &Gui, id: i32) {
    if id < -1 { super::work::open(g, id); }
    else if let Some(o) = feed::shown(g, id) { super::editor::open(g, &o, id); }
}

fn drop_target(g: &Gui, data: &DataTransfer, index: i32) -> Option<(Occurrence, Date)> {
    let id = data.user_data()?.downcast::<Dragged>().ok()?.0;
    let (occ, day) = (feed::shown(g, id)?, day_at(g, index)?);
    (day != occ.start.date()).then_some((occ, day))
}

/// Same clock time on another day, in the event's own zone.
fn drop_on(g: &Gui, data: &DataTransfer, index: i32) {
    let Some((occ, day)) = drop_target(g, data, index) else { return };
    let by = day - occ.start.date();
    let zone = occ.tzid.as_deref().map_or(occ.start.zone, cal::zone);
    let moved = |t: CalendarTime| cal::at_local(zone, t.in_zone(zone).datetime() + by);
    if let (Some(start), Some(end)) = (moved(occ.start), moved(occ.end)) { timeline::reschedule(g, occ, start, end); }
}

/// Copy an event. A timed one starts at `at`, an all-day one takes its day.
fn paste(g: &Gui, o: &Occurrence, at: CalendarTime) {
    let Some(calendar) = feed::calendar(g, o.calendar).filter(|c: &Calendar| c.can_add() && c.has_events()) else {
        return super::status(g, "Choose a calendar where you can add events.");
    };
    let Ok(account) = g.cfg().pim_account(&calendar.account) else { return };
    let zone = o.tzid.as_deref().map_or(g.calendar.tz.get(), cal::zone);
    let (start, end) = if o.all_day {
        let day = at.date();
        (day.to_datetime(Time::MIN), (day + (last_day(o.end) - o.start.date())).to_datetime(Time::MIN))
    } else {
        (at.in_zone(zone).datetime(), (at + (o.end - o.start)).in_zone(zone).datetime())
    };
    let edit = Edit {
        summary: o.summary.clone(),
        location: o.location.clone(),
        description: o.description.clone(),
        all_day: o.all_day,
        start,
        end,
        repeat: Repeat::Never,
        tz: o.tzid.clone().or_else(|| feed::tz_name(g)),
        alert: o.alert.map(Alert::Before).unwrap_or(Alert::None),
        url: Some(o.link.clone()),
        busy: Some(o.busy),
        private: Some(o.private),
        ..Default::default()
    };
    let (paths, name) = (g.paths.clone(), o.summary.clone());
    super::jobs::run(g, "Copying", move || {
        thurn_mail::send::block_on(cal::create(&account, &paths, &calendar, &edit))
            .map(|_| format!("Added a copy of {name}")).map_err(|e| format!("{e:#}"))
    });
}

pub fn bind(g: &Gui, window: &ui::CalendarWindow) {
    let cal = window.global::<ui::Cal>();
    let day = |run: fn(&Gui, i32)| {
        let g = g.weak();
        move |index| if let Some(g) = g.upgrade() { run(&g, index); }
    };
    cal.on_open(day(open));
    super::popover::bind(window);
    cal.on_copy(day(|g, id| {
        g.calendar.copied.replace(feed::shown(g, id));
        if let Some(w) = window::screen(g) { w.global::<ui::Cal>().set_can_paste(true); }
    }));
    cal.on_duplicate(day(|g, id| if let Some(o) = feed::shown(g, id) { paste(g, &o, o.start); }));
    cal.on_choose_day(day(choose_day));
    cal.on_open_day(day(|g, i| if let Some(date) = day_at(g, i) { go(g, ui::View::Day, date); }));
    cal.on_open_month(day(|g, m| go(g, ui::View::Month, g.calendar.anchor.get().first_of_year() + m.months())));
    cal.on_open_found(day(|g, i| {
        let Some(event) = g.calendar.found.borrow().get(i as usize).cloned() else { return };
        g.calendar.view.set(ui::View::Day);
        window::show_saved_event(g, &event);
    }));
    let two = |run: fn(&Gui, i32, i32)| {
        let g = g.weak();
        move |a, b| if let Some(g) = g.upgrade() { run(&g, a, b); }
    };
    cal.on_open_date(two(|g, m, d| go(g, ui::View::Day, g.calendar.anchor.get().first_of_year() + m.months() + (d - 1).days())));
    cal.on_new_at(two(|g, i, minute| if let Some(date) = day_at(g, i) {
        let at = date.to_datetime(Time::MIN) + SignedDuration::from_mins(minute.into());
        super::editor::new_event(g, at, at + feed::default_len(g), false);
    }));
    cal.on_paste_at(two(|g, i, minute| {
        let copied = g.calendar.copied.borrow().clone();
        if let (Some(o), Some(at)) = (copied, day_at(g, i).and_then(|d| feed::at(g, d, minute.into()))) { paste(g, &o, at); }
    }));
    cal.on_payload(|id| {
        let mut data = DataTransfer::default();
        data.set_user_data(Rc::new(Dragged(id)));
        data
    });
    let weak = g.weak();
    cal.on_takes(move |data, day| weak.upgrade().is_some_and(|g| drop_target(&g, &data, day).is_some()));
    let weak = g.weak();
    cal.on_dropped(move |data, day| if let Some(g) = weak.upgrade() { drop_on(&g, &data, day); });
}
