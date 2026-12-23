//! Import, export and print.
use super::{dialogs::on, feed, jobs, ui, window};
use crate::{Gui, addresses::strings};
use jiff::{Timestamp, ToSpan, civil::Date};
use std::{cell::{Cell, RefCell}, path::Path, rc::Rc, sync::Arc};
use thurn_app::{events::{layout::week_start, text::hm}, jobs::work, runtime};
use thurn_mail::send::block_on;
use thurn_pim::calendar::{self as cal, Calendar, CollectionKind};
use thurn_store::store::Store;

crate::screen!(crate::ui::calendar => ImportDialog, ExportDialog);

pub fn import(g: &Gui) {
    let g = g.rc();
    runtime::spawn(async move {
        let parent = g.calendar.frame.borrow().clone();
        if let Some(path) = g.pick_file(parent.as_ref(), "Import Events", &[("Calendar files", &["ics", "vcs", "ical", "icalendar"])]).await { open(&g, &path); }
    });
}

/// Titles and times in the file, tasks after events.
fn items(root: &thurn_ical::ical::Component, zone: cal::Tz) -> (Vec<String>, usize) {
    let mut list: Vec<_> = root.children_named("VEVENT").map(|event| {
        let summary = event.text("SUMMARY");
        let title = if summary.is_empty() { "Untitled event" } else { &summary };
        let start = event.get("DTSTART").and_then(|p| {
            if let Ok(date) = Date::strptime("%Y%m%d", &p.value) { return Some(date.strftime("%a %-d %b %Y").to_string()); }
            let at = Timestamp::from_second(cal::when_of(p)?).ok()?;
            Some(zone.display(at).strftime(&format!("%a %-d %b %Y {} %Z", hm())).to_string())
        });
        start.map_or_else(|| title.to_owned(), |start| format!("{title} — {start}"))
    }).collect();
    let events = list.len();
    list.extend(root.children_named("VTODO").map(|t| format!("Task — {}", t.text("SUMMARY"))));
    (list, events)
}

fn parse(bytes: &[u8]) -> Result<thurn_ical::ical::Component, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "The file is not valid UTF-8.")?;
    let text = thurn_ical::vcalendar::upgrade(text).map_err(|e| e.to_string())?;
    cal::parse_ical(&text).filter(|root| root.name == "VCALENDAR").ok_or_else(|| "The file does not contain an iCalendar calendar.".into())
}

/// Preview of a calendar file. The user chooses whether and where it goes.
pub fn open(g: &Gui, path: &Path) {
    let (g, path) = (g.rc(), path.to_owned());
    runtime::spawn(async move {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let read = work("import", move || std::fs::read(path).map_err(|e| e.to_string()).and_then(|bytes| parse(&bytes))).await.and_then(|r| r)
            .and_then(|root| {
                let (list, events) = items(&root, g.calendar.tz.get());
                if list.is_empty() { Err("The calendar file contains no events or tasks to import.".into()) } else { Ok((root, list, events)) }
            });
        match read {
            Ok((root, list, events)) => show(&g, &name, root, list, events),
            Err(reason) => g.alert_in(g.calendar.frame.borrow().as_ref(), &format!("Cannot open {name}"), &reason),
        }
    });
}

fn show(g: &Rc<Gui>, name: &str, root: thurn_ical::ical::Component, list: Vec<String>, events: usize) {
    let Ok(d) = ui::ImportDialog::new() else { return };
    let tasks = list.len() - events;
    let cals: Vec<Calendar> = g.calendar.cals.borrow().iter().filter(|c| c.can_add()
        && ((events > 0 && c.has_events()) || (tasks > 0 && c.is_local() && c.has_tasks()))).cloned().collect();
    let names: Vec<_> = cals.iter().map(|c| format!("{} ({})", c.name, g.account_label(&c.account))).collect();
    let kind = if events == 0 { CollectionKind::Tasks } else { CollectionKind::Events };
    let chosen = kind.destination(&g.cfg(), &cals).ok().and_then(|c| cals.iter().position(|x| x.id == c.id));
    // A blank first row means nothing is chosen.
    let blank = usize::from(chosen.is_none() && !cals.is_empty());
    d.set_file(name.into());
    d.set_items(list.join("\n").into());
    if cals.is_empty() { d.set_no_calendar(if tasks > 0 { "Create a local task list to import tasks." } else { "Create a calendar first." }.into()); }
    d.set_calendars(strings(std::iter::repeat_n(String::new(), blank).chain(names.iter().cloned())));
    d.set_calendar(chosen.unwrap_or(0) as i32);
    let frame = g.open_modal(&d, g.calendar.frame.borrow().as_ref());
    let plan = Rc::new(RefCell::new(None));
    let review = {
        let (plan, root, asked, cals) = (plan.clone(), Arc::new(root), Rc::new(Cell::new(0)), cals.clone());
        on(g, &d, &frame, move |g, d, _| {
            let ask = asked.get() + 1;
            asked.set(ask);
            d.set_ready(false);
            plan.take();
            let Some(calendar) = (d.get_calendar() as usize).checked_sub(blank).and_then(|i| cals.get(i)).cloned() else {
                if !cals.is_empty() { d.set_review("Default unavailable. Choose a destination.".into()); }
                return;
            };
            d.set_review("Checking the selected calendar…".into());
            let (root, paths, asked, plan, d) = (root.clone(), g.paths.clone(), asked.clone(), plan.clone(), slint::ComponentHandle::as_weak(d));
            runtime::spawn(async move {
                let result = work("import", move || cal::review_import(&Store::open_reader(&paths)?, &calendar, (*root).clone())).await;
                let Some(d) = d.upgrade().filter(|_| asked.get() == ask) else { return };
                let review = match result {
                    Ok(Ok(review)) => review,
                    Ok(Err(e)) => return d.set_review(format!("Cannot review the import. {e:#}").into()),
                    Err(_) => return d.set_review("Import review interrupted.".into()),
                };
                let (new, replaced) = (review.new_count(), review.replacements.len());
                let mut text = format!("{new} new · {replaced} to replace · {} skipped\nOne-time copy. Repeating events count once.", review.skipped.len());
                for (label, items) in [("Replace", &review.replacements), ("Skip", &review.skipped)] {
                    for name in items { text.push_str(&format!("\n{label} · {}", name.chars().take(70).collect::<String>())); }
                }
                d.set_review(text.into());
                d.set_replaces(replaced > 0);
                d.set_ready(new + replaced > 0);
                plan.replace(Some(review));
            });
        })
    };
    review();
    d.on_calendar_changed(review);
    d.on_accepted(on(g, &d, &frame, move |g, d, frame| {
        let Some(review) = plan.take() else { return };
        let name = names.get(d.get_calendar() as usize - blank).cloned().unwrap_or_default();
        let (cfg, paths, skipped) = (g.cfg(), g.paths.clone(), review.skipped.len());
        frame.close();
        jobs::run(g, "Importing", move || block_on(review.apply(&cfg, &paths))
            .map(|n| format!("Imported {n} items into {name} · {skipped} skipped")).map_err(|e| format!("{e:#}")));
    }));
}

pub fn export(g: &Gui) {
    let cals = g.calendar.cals.borrow().clone();
    if cals.is_empty() { return window::status(g, "Add a calendar before exporting."); }
    let Ok(d) = ui::ExportDialog::new() else { return };
    d.set_calendars(strings(cals.iter().map(|c| if c.is_subscription() { c.name.clone() } else { format!("{} ({})", c.name, g.account_label(&c.account)) })));
    let frame = g.open_modal(&d, g.calendar.frame.borrow().as_ref());
    d.on_accepted(on(g, &d, &frame, move |g, d, frame| {
        let Some(c) = cals.get(d.get_calendar() as usize).cloned() else { return };
        frame.close();
        let g = g.clone();
        runtime::spawn(async move {
            let parent = g.calendar.frame.borrow().clone();
            let Some(path) = g.save_file(parent.as_ref(), "Export Calendar", &format!("{}.ics", c.name), &[]).await else { return };
            window::status(&g, &match cal::export_ics(&g.store, &c).and_then(|text| Ok(std::fs::write(&path, text)?)) {
                Ok(()) => format!("Exported {} to {}", c.name, path.display()),
                Err(e) => format!("Not exported: {e:#}"),
            });
        });
    }));
}

/// Shown period as a text agenda, with its title and number of events.
fn agenda(g: &Gui, sources: &str) -> (String, String, usize) {
    let at = g.calendar.anchor.get();
    let (first, last, title) = match g.calendar.view.get() {
        ui::View::Day => (at, at, at.strftime("%A %-d %B %Y").to_string()),
        ui::View::Week => {
            let start = week_start(&feed::prefs(g), at);
            (start, start + 6.days(), format!("{} – {}", start.strftime("%-d %b"), (start + 6.days()).strftime("%-d %b %Y")))
        }
        ui::View::Month => (at.first_of_month(), at.last_of_month(), at.strftime("%B %Y").to_string()),
        ui::View::Year => (at.first_of_year(), at.last_of_year(), at.year().to_string()),
    };
    let events = feed::between(g, first, last + 1.day());
    let mut text = format!("{title}\n{sources}\n");
    for d in first.series(1.day()).take_while(|d| *d <= last) {
        let mut heading = false;
        for o in events.iter().filter(|o| o.start.date() <= d && (o.end > feed::midnight(g, d) || o.start.date() == d)) {
            if !std::mem::replace(&mut heading, true) { text.push_str(&format!("\n{}\n", d.strftime("%A %-d %B"))); }
            let when = if o.all_day { "all day".to_owned() } else { format!("{}–{}", o.start.strftime(hm()), o.end.strftime(hm())) };
            text.push_str(&format!("  {when}  {}  ({})\n", o.summary, feed::calendar(g, o.calendar).map(|c| c.name).unwrap_or_default()));
            if !o.location.is_empty() { text.push_str(&format!("    {}\n", o.location)); }
        }
    }
    (title, text, events.len())
}

pub fn print(g: &Gui) {
    let shown: Vec<_> = {
        let hidden = g.calendar.hidden.borrow();
        g.calendar.cals.borrow().iter().filter(|c| c.has_events() && !hidden.contains(&c.id)).map(|c| feed::calendar_label(g, c)).collect()
    };
    if shown.is_empty() { return window::status(g, "Show a calendar before printing."); }
    let sources = shown.join(", ");
    let (title, text, count) = agenda(g, &sources);
    let detail = format!("{count} events · {}\n{sources}", g.calendar.tz.get().name());
    let g = g.rc();
    runtime::spawn(async move {
        let parent = g.calendar.frame.borrow().clone();
        if g.choose(parent.as_ref(), &format!("Print agenda for {title}?"), &detail, &["Cancel", "Print…"], Some(1)).await == 1 { g.print_text(parent.as_ref(), vec![text]); }
    });
}
