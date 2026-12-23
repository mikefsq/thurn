//! Month view.
use super::{feed::{self, between, midnight, today}, ui};
use crate::Gui;
use jiff::ToSpan;
use slint::{ModelRc, VecModel};
use thurn_app::events::layout;
use thurn_pim::calendar::Occurrence;

const LINES: usize = 4;

pub fn show(g: &Gui, cal: &ui::Cal<'_>) {
    let anchor = g.calendar.anchor.get();
    let prefs = feed::prefs(g);
    let start = layout::week_start(&prefs, anchor.first_of_month());
    let events = between(g, start, start + 42.days());
    let days: Vec<_> = (0..42).map(|n| start + n.days()).collect();
    cal.set_weekdays(super::views::strings(layout::weekday_names(&prefs, false)));
    cal.set_chosen(days.iter().position(|d| *d == anchor).map_or(-1, |i| i as i32));
    cal.set_days(ModelRc::new(VecModel::from_iter(days.iter().map(|&day| {
        let mine: Vec<&Occurrence> = events.iter()
            .filter(|o| o.start.date() <= day && (o.end > midnight(g, day) || o.start.date() == day)).collect();
        let lines = if mine.len() > LINES { LINES - 1 } else { LINES };
        ui::DayInfo {
            label: if day.day() == 1 { day.strftime("%-d %b").to_string() } else { day.day().to_string() }.into(),
            today: day == today(g),
            weekend: day.weekday().to_monday_one_offset() >= 6,
            other: day.month() != anchor.month(),
            more: if mine.len() > LINES { format!("{} more…", mine.len() - lines) } else { String::new() }.into(),
            chips: ModelRc::new(VecModel::from_iter(mine.iter().take(lines).map(|o| feed::chip(g, o)))),
        }
    }))));
    g.calendar.days.replace(days);
}
