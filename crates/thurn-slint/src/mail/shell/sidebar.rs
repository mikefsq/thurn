//! Side bar with agenda, contacts, tasks and attachments. Reads local data only.
use super::model;
use crate::{Gui, mail::{list, message_window}, ui::mail as area};
use area::{Day, Side, SideItem};
use jiff::{Span, ToSpan, civil::Date};
use slint::{ComponentHandle, Global, SharedString};
use std::{cell::{Cell, RefCell}, rc::Rc, time::Duration};
use thurn_app::{config::ClamMode, events::layout::{week_start, weekday_names}, jobs, runtime, sidebar::{Data, Entry, agenda, files, people}};
use thurn_base::visible_text;
use thurn_mail::compose::{Draft, parse_addrs};
use thurn_store::store::Store;

const PAGE: usize = 30;

#[derive(Default)]
pub struct State {
    day: Cell<Option<Date>>,
    /// First day in the month grid.
    first: Cell<Option<Date>>,
    calendars: RefCell<Vec<i64>>,
    entries: RefCell<Vec<Entry>>,
    shown: Cell<usize>,
    /// A late result must not replace a newer one.
    generation: Cell<u64>,
    pending: RefCell<Option<runtime::Timer>>,
}

fn side(gui: &Gui) -> Side<'static> {
    Global::<area::MainWindow>::as_weak(&gui.main_window().global::<Side>()).upgrade().expect("main window")
}

fn today() -> Date { jiff::ZonedDateTime::now().date() }

pub fn install(gui: &Rc<Gui>) {
    gui.commands.add("conversation-files", |g, _| open(g, "files"));
    let s = side(gui);
    macro_rules! on {
        ($($set:ident |$g:ident $(, $arg:ident)*| $run:expr;)+) => { $(
            let weak = gui.weak();
            s.$set(move |$($arg),*| if let Some($g) = weak.upgrade() { $run });
        )+ };
    }
    on! {
        on_open |g, tab| open(&g, &tab);
        on_toggle |g, tab| if side(&g).get_tab() == tab { dismiss(&g) } else { open(&g, &tab) };
        on_dismiss |g| dismiss(&g);
        on_searched |g, _query| { let tab = side(&g).get_tab(); refresh(&g, &tab) };
        on_calendar_picked |g, _index| refresh(&g, "calendar");
        on_step_month |g, by| step(&g, Span::new().months(by));
        on_move_day |g, by| step(&g, by.days());
        on_pick_day |g, i| if let Some(first) = g.mail.shell.side.first.get() { set_day(&g, first.saturating_add(i.days())) };
        on_today |g| set_day(&g, today());
        on_add |g| match side(&g).get_tab().as_str() {
            "calendar" => g.calendar_date(day(&g), true),
            "contacts" => g.add_contact("", ""),
            _ => g.run("new-task", ""),
        };
        on_open_window |g| {
            let query = side(&g).get_query();
            match side(&g).get_tab().as_str() {
                "calendar" => g.calendar_date(day(&g), false),
                "contacts" => g.find_person(&query),
                _ => g.search_tasks(&query),
            }
        };
        on_show_more |g| { let shown = &g.mail.shell.side.shown; shown.set(shown.get() + PAGE); fill(&g) };
        on_activate |g, i| activate(&g, i as usize);
        on_open_card |g, i| open_card(&g, i as usize);
    }
}

fn day(gui: &Gui) -> Date { gui.mail.shell.side.day.get().unwrap_or_else(today) }

fn step(gui: &Gui, by: Span) { set_day(gui, day(gui).saturating_add(by)); }

fn set_day(gui: &Gui, date: Date) {
    let (s, cfg) = (side(gui), gui.cfg());
    let first = week_start(&cfg.calendar, date.first_of_month());
    gui.mail.shell.side.day.set(Some(date));
    gui.mail.shell.side.first.set(Some(first));
    s.set_month(date.strftime("%B").to_string().into());
    s.set_year(date.strftime("%Y").to_string().into());
    s.set_weekdays(model(weekday_names(&cfg.calendar, false).into_iter().map(SharedString::from)));
    s.set_days(model((0..42).map(|i| {
        let d = first.saturating_add(i.days());
        Day {
            label: d.day().to_string().into(), name: d.strftime("%A, %B %-d, %Y").to_string().into(),
            other: d.month() != date.month(), today: d == today(), chosen: d == date,
        }
    })));
    refresh(gui, "calendar");
}

fn open(gui: &Gui, tab: &str) {
    let s = side(gui);
    let changed = s.get_tab() != tab;
    if changed { s.set_query("".into()); }
    s.set_tab(tab.into());
    s.set_focus_search(s.get_focus_search() + 1);
    if tab == "calendar" { set_day(gui, day(gui)); } else { refresh(gui, tab); }
}

fn dismiss(gui: &Gui) {
    cancel(gui);
    clear(gui);
    side(gui).set_tab("".into());
}

fn cancel(gui: &Gui) {
    let state = &gui.mail.shell.side;
    state.pending.take();
    state.generation.set(state.generation.get() + 1);
}

fn clear(gui: &Gui) {
    gui.mail.shell.side.entries.take();
    let s = side(gui);
    s.set_items(Default::default());
    s.set_more(false);
    s.set_note("".into());
}

/// Call after the list selection or its conversation changed.
pub fn selection_changed(gui: &Gui) {
    side(gui).set_single_message(list::selected_count(gui) == 1);
    refresh(gui, "files");
    if side(gui).get_query().is_empty() { refresh(gui, "contacts"); }
}

/// Load `tab` again if it is the open one.
pub fn refresh(gui: &Gui, tab: &str) {
    if tab.is_empty() || side(gui).get_tab() != tab { return; }
    cancel(gui);
    clear(gui);
    let (weak, tab) = (gui.weak(), tab.to_owned());
    let state = &gui.mail.shell.side;
    let generation = state.generation.get();
    state.pending.replace(Some(runtime::after(Duration::from_millis(100), move || {
        let Some(g) = weak.upgrade() else { return };
        let s = side(&g);
        let (paths, cfg, date) = (g.paths.clone(), g.cfg(), day(&g));
        let query = s.get_query().trim().to_lowercase();
        let filter = usize::try_from(s.get_calendar() - 1).ok().and_then(|i| g.mail.shell.side.calendars.borrow().get(i).copied());
        let rows = if matches!(tab.as_str(), "calendar" | "tasks") || !query.is_empty() { vec![] } else { list::conversation(&g) };
        runtime::spawn(async move {
            let kind = tab.clone();
            let result = jobs::work("sidebar", move || {
                let db = Store::open_reader(&paths)?;
                match kind.as_str() {
                    "calendar" => agenda(&db, &cfg, date, filter, &query),
                    "contacts" => people(&db, &cfg, &rows, &query),
                    "tasks" => Ok(Data {
                        items: thurn_app::tasks::sidebar_tasks(&db, &cfg, &query)?.into_iter().map(Entry::Task).collect(),
                        empty: if query.is_empty() { "No open tasks." } else { "No matching open tasks." },
                        ..Default::default()
                    }),
                    _ => files(&db, rows, cfg.filters.virus != ClamMode::Off),
                }
            }).await;
            if generation != g.mail.shell.side.generation.get() { return; }
            match result {
                Ok(Ok(data)) => show(&g, data, filter),
                _ => side(&g).set_note("Could not read local data.".into()),
            }
        });
    })));
}

fn show(gui: &Gui, data: Data, filter: Option<i64>) {
    let (s, state) = (side(gui), &gui.mail.shell.side);
    if s.get_tab() == "calendar" {
        let chosen = data.calendars.iter().position(|(id, _)| Some(*id) == filter).map_or(0, |i| i + 1);
        s.set_calendars(model(std::iter::once("All calendars".into()).chain(data.calendars.iter().map(|(_, name)| name.as_str().into()))));
        s.set_calendar(chosen as i32);
        state.calendars.replace(data.calendars.into_iter().map(|(id, _)| id).collect());
    }
    if data.items.is_empty() { s.set_note(data.empty.into()); }
    state.entries.replace(data.items);
    state.shown.set(PAGE);
    fill(gui);
}

fn fill(gui: &Gui) {
    let (s, state) = (side(gui), &gui.mail.shell.side);
    let twelve = gui.cfg().calendar.twelve_hour();
    let entries = state.entries.borrow();
    let items: Vec<_> = entries.iter().take(state.shown.get()).map(|e| item(e, twelve)).collect();
    s.set_more(entries.len() > items.len());
    drop(entries);
    s.set_items(model(items));
}

fn item(entry: &Entry, twelve_hour: bool) -> SideItem {
    let title;
    let (mut lines, mut tip, mut card, mut enabled) = (vec![], String::new(), String::new(), true);
    let seen = |text: &str| visible_text(text).to_string();
    match entry {
        Entry::Event(e) => {
            title = seen(&e.summary);
            let format = if e.all_day { "%a %b %d · All day" } else if twelve_hour { "%a %b %d · %I:%M %p" } else { "%a %b %d · %H:%M" };
            lines.push(e.start.strftime(format).to_string());
        }
        Entry::Task(t) => {
            title = seen(&t.title);
            lines.push(seen(&t.detail));
        }
        Entry::Person(name, email, _) => {
            title = seen(if name.is_empty() { email } else { name });
            if !email.is_empty() && email != name && !name.is_empty() { lines.push(seen(email)); }
            enabled = address(name, email).is_some();
            if enabled { tip = format!("Write to {}", visible_text(email)); } else { lines.push("No email address".into()); }
            card = format!("Open contact card for {title}");
        }
        Entry::Message(row, files) => {
            title = seen(&row.subject);
            lines.push(seen(&row.sender));
            lines.extend(files.iter().map(|f| seen(f)));
            tip = "Open message to scan, open or save attachments".into();
        }
    }
    SideItem { title: title.into(), lines: model(lines.into_iter().map(SharedString::from)), tip: tip.into(), enabled, card: card.into() }
}

/// None unless `email` is exactly one address.
fn address(name: &str, email: &str) -> Option<thurn_store::model::mail::Addr> {
    let [addr] = parse_addrs(email).try_into().ok()?;
    let mut to: thurn_store::model::mail::Addr = addr;
    if !to.email.eq_ignore_ascii_case(email.trim()) { return None; }
    if !name.is_empty() && !name.eq_ignore_ascii_case(email) { to.name = Some(thurn_base::terminal_text(name, false).into_owned()); }
    Some(to)
}

fn activate(gui: &Rc<Gui>, index: usize) {
    let entries = gui.mail.shell.side.entries.borrow();
    match entries.get(index) {
        Some(Entry::Event(e)) => { let e = e.clone(); drop(entries); gui.calendar_event(&e); }
        Some(Entry::Task(t)) => { let id = t.id.clone(); drop(entries); gui.reveal_task(&id); }
        Some(Entry::Person(name, email, _)) => {
            let to = address(name, email);
            drop(entries);
            let Some(to) = to else { return };
            let Some(account) = gui.mail_account_for(gui.selected_row().map(|r| r.folder_id)) else { return };
            let Ok(mut draft) = Draft::new(&gui.cfg(), &account) else { return };
            draft.to = vec![to];
            gui.compose_draft(draft);
        }
        Some(Entry::Message(row, _)) => {
            let row = row.clone();
            drop(entries);
            match gui.store.row(row.id) {
                Ok(Some(now)) if now.message_id == row.message_id => message_window::open_files(gui, now),
                _ => gui.status("Message no longer available", true),
            }
        }
        None => {}
    }
}

fn open_card(gui: &Gui, index: usize) {
    let found = match gui.mail.shell.side.entries.borrow().get(index) {
        Some(Entry::Person(name, email, card)) => (name.clone(), email.clone(), *card),
        _ => return,
    };
    let account = gui.selected_row().and_then(|r| gui.account_of(r.folder_id));
    gui.contact_card(found.2, &found.0, &found.1, account);
}
