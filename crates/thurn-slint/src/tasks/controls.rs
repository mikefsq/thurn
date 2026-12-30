//! Date and time picker. One popup per window, used by rows, forms and review.
use super::*;
use thurn_app::events::text::hm;

pub(super) struct Pick {
    day: Date,
    timed: bool,
    zone: Option<String>,
    apply: Rc<dyn Fn(Option<TaskDate>)>,
}

/// Both windows with a DatePopup call this once.
pub(super) fn connect(w: &Rc<TaskWindow>, ui: DatePick<'_>) {
    ui.on_pick({
        let weak = Rc::downgrade(w);
        move |day| if let (Some(w), Ok(day)) = (weak.upgrade(), day.parse()) { w.pick_day(day) }
    });
    ui.on_move({
        let weak = Rc::downgrade(w);
        move |days, months| {
            let Some(w) = weak.upgrade() else { return };
            let day = w.pick.borrow().as_ref().and_then(|p| p.day.checked_add(days.days().months(months)).ok());
            if let Some(day) = day { w.pick_day(day); }
        }
    });
    ui.on_jump({
        let weak = Rc::downgrade(w);
        move |days| if let (Some(w), Ok(day)) = (weak.upgrade(), jiff::ZonedDateTime::now().date().checked_add(days.days())) { w.pick_day(day) }
    });
    ui.on_tidy_time(w.on(|w| w.date_ui(|ui| {
        if let Some(t) = cal::input::typed_time(&ui.get_time()) { ui.set_time(t.strftime(hm()).to_string().into()); }
    })));
    ui.on_clear(w.on(|w| w.end_pick(None)));
    ui.on_cancel(w.on(|w| { w.close_pick(); }));
    ui.on_apply(w.on(|w| {
        let Some((day, timed, zone)) = w.pick.borrow().as_ref().map(|p| (p.day, p.timed, p.zone.clone())) else { return };
        let mut time = None;
        w.date_ui(|ui| if ui.get_has_time() { time = Some(ui.get_time()) });
        let value = if timed && let Some(text) = time {
            let Some(t) = cal::input::typed_time(&text) else { return w.date_ui(|ui| ui.set_error("Invalid time".into())) };
            TaskDate::Time { local: day.to_datetime(t), zone }
        } else {
            TaskDate::Day(day)
        };
        w.end_pick(Some(value));
    }));
}

impl TaskWindow {
    /// The form window has its own popup.
    fn date_ui(&self, f: impl FnOnce(DatePick<'_>)) {
        let quick = self.quick.borrow().as_ref().map(|q| q.window.clone_strong());
        match quick {
            Some(window) => f(window.global()),
            None => f(self.window.global()),
        }
    }

    /// Date-only values stay civil dates. A timed value keeps its zone when only the day changes.
    pub(super) fn pick(self: &Rc<Self>, at: Point, kind: &str, initial: Option<TaskDate>, timed: bool, apply: impl Fn(Option<TaskDate>) + 'static) {
        let today = jiff::ZonedDateTime::now().date();
        let (day, time, zone) = match initial {
            Some(TaskDate::Day(d)) => (d, None, None),
            Some(TaskDate::Time { local, zone }) => (local.date(), Some(local.time()), zone),
            None => (today, None, None),
        };
        let reminder = kind == "Reminder";
        self.date_ui(|ui| {
            ui.set_title(kind.into());
            ui.set_timed(timed);
            ui.set_must_time(reminder);
            ui.set_has_time(time.is_some() || reminder);
            ui.set_time(time.unwrap_or(jiff::civil::time(9, 0, 0, 0)).strftime(hm()).to_string().into());
            ui.set_times(outline::strings((0..96).map(|q| jiff::civil::time(q / 4, q % 4 * 15, 0, 0).strftime(hm()).to_string())));
            ui.set_zone(zone.as_deref().unwrap_or("Local time").into());
            ui.set_error("".into());
            ui.set_at_x(at.x);
            ui.set_at_y(at.y);
        });
        self.pick.replace(Some(Pick { day, timed, zone, apply: Rc::new(apply) }));
        self.picking.set(true);
        self.pick_day(day);
        self.date_ui(|ui| ui.set_open(true));
    }

    fn pick_day(&self, day: Date) {
        if let Some(p) = self.pick.borrow_mut().as_mut() { p.day = day; }
        let today = jiff::ZonedDateTime::now().date();
        let month = day.first_of_month();
        let sunday = self.gui.upgrade().is_some_and(|g| g.cfg().calendar.sunday_first());
        let start = if sunday { month.checked_sub(i64::from(month.weekday().to_sunday_zero_offset()).days()).unwrap_or(month) } else { cal::week_start(month) };
        let days: Vec<_> = (0..42).filter_map(|n| start.checked_add(n.days()).ok()).collect();
        self.date_ui(|ui| {
            ui.set_month(month.strftime("%B").to_string().into());
            ui.set_year(slint::format!("{}", month.year()));
            ui.set_weekdays(outline::strings(days.iter().take(7).map(|d| d.strftime("%a").to_string()[..1].to_owned())));
            ui.set_cells(ModelRc::new(VecModel::from_iter(days.iter().map(|&d| PickCell {
                text: slint::format!("{}", d.day()),
                date: slint::format!("{d}"),
                tip: d.strftime("%A, %B %-d, %Y").to_string().into(),
                other_month: d.month() != month.month(),
                today: d == today,
                selected: d == day,
            }))));
        });
    }

    pub(super) fn close_pick(&self) -> Option<Pick> {
        self.date_ui(|ui| ui.set_open(false));
        self.picking.set(false);
        if self.quick.borrow().is_none() { self.window.invoke_focus_outline(); }
        self.pick.take()
    }

    fn end_pick(&self, value: Option<TaskDate>) {
        if let Some(p) = self.close_pick() { (p.apply)(value); }
    }
}
