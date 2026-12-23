//! Year view.
use super::{feed::{between, last_shown, prefs, today}, ui};
use crate::Gui;
use jiff::{ToSpan, civil::Date};
use slint::{ModelRc, VecModel};
use std::collections::HashSet;
use thurn_app::events::layout;

pub fn show(g: &Gui, cal: &ui::Cal<'_>) {
    let anchor = g.calendar.anchor.get();
    let prefs = prefs(g);
    let first = anchor.first_of_year();
    let mut busy: HashSet<Date> = HashSet::new();
    for o in between(g, first, first + 1.year()) {
        let mut day = o.start.date().max(first);
        while day <= last_shown(&o) && day.year() == anchor.year() {
            busy.insert(day);
            day += 1.day();
        }
    }
    cal.set_weekdays(super::views::strings(layout::weekday_names(&prefs, true)));
    cal.set_months(ModelRc::new(VecModel::from_iter((0..12).map(|m| {
        let month = first + m.months();
        let lead = (month - layout::week_start(&prefs, month)).get_days();
        ui::YearMonth {
            name: month.strftime("%B").to_string().into(),
            days: ModelRc::new(VecModel::from_iter((0..i32::from(month.days_in_month())).map(|n| {
                let day = month + n.days();
                ui::YearDay { day: n + 1, slot: lead + n, busy: busy.contains(&day), today: day == today(g), chosen: day == anchor }
            }))),
        }
    }))));
}
