use super::{feed, ui, window};
use crate::testing::Session;
use i_slint_backend_testing::ElementHandle;
use jiff::{ToSpan, civil::Date};
use slint::{ComponentHandle, LogicalPosition, Model, SharedString, platform::{Key, PointerEventButton, WindowEvent}};
use thurn_pim::calendar as cal;

fn event(uid: &str, title: &str, start: &str, more: &str) -> String {
    format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:{uid}\nSUMMARY:{title}\nDTSTART{start}\n{more}\nEND:VEVENT\nEND:VCALENDAR")
}

/// Two local calendars. "Home" holds events of this week.
fn session() -> anyhow::Result<(Session, ui::CalendarWindow)> {
    let s = Session::new(1)?;
    let account = s.gui.cfg().pim_account(thurn_app::config::LOCAL_PIM)?;
    for (name, colour) in [("Home", "#16a34a"), ("Work", "#3b82f6")] {
        thurn_mail::send::block_on(cal::create_collection(&account, &s.gui.paths, cal::CollectionKind::Mixed, None, name, colour))?;
    }
    s.run("calendar");
    let w = s.window::<ui::CalendarWindow>();
    Ok((s, w))
}

fn put(s: &Session, list: usize, uid: &str, data: &str) -> anyhow::Result<()> {
    s.db.put_event(cal::calendars(&s.db)?[list].id, &format!("local:{uid}"), "1", data)?;
    Ok(())
}

fn fill(s: &Session) -> anyhow::Result<Date> {
    let today = feed::today(&s.gui);
    let week = cal::week_start(today);
    let at = |day: i64, time: &str| format!(":{}T{time}00", (week + day.days()).strftime("%Y%m%d"));
    put(s, 0, "a", &event("a", "Budget", &at(1, "1000"), "DURATION:PT1H\nRRULE:FREQ=DAILY;COUNT=3\nLOCATION:Room 1"))?;
    put(s, 1, "b", &event("b", "Overlap with a very long title for one narrow lane", &at(1, "1030"), "DURATION:PT2H"))?;
    put(s, 1, "c", &event("c", "Short", &at(2, "1400"), "DURATION:PT5M"))?;
    put(s, 0, "d", &event("d", "Holiday", &format!(";VALUE=DATE:{}", (week + 3.days()).strftime("%Y%m%d")), "DURATION:P2D"))?;
    for i in 0..5 { put(s, 1, &format!("m{i}"), &event(&format!("m{i}"), &format!("Meeting {i}"), &at(4, &format!("1{i}00")), "DURATION:PT30M"))?; }
    put(s, 0, "t", &format!("BEGIN:VCALENDAR\nBEGIN:VTODO\nUID:t\nSUMMARY:Pay *rent* now\nDUE:{}\nEND:VTODO\nBEGIN:VTODO\nUID:u\nSUMMARY:Done thing\nSTATUS:COMPLETED\nEND:VTODO\nEND:VCALENDAR", &at(0, "0900")[1..]))?;
    super::reload(&s.gui);
    s.settle();
    Ok(week)
}

fn chosen(s: &Session) -> (ui::View, Date) { (s.gui.calendar.view.get(), s.gui.calendar.anchor.get()) }

fn titles(s: &Session, day: Date) -> Vec<String> {
    feed::between(&s.gui, day, day + 1.day()).into_iter().map(|o| format!("{} {}", o.start.strftime("%H:%M"), o.summary)).collect()
}

fn idle(s: &Session) { s.wait(|| !super::busy(&s.gui)); }

#[test]
fn views_navigation_and_search() -> anyhow::Result<()> {
    let (s, w) = session()?;
    let week = fill(&s)?;
    let today = feed::today(&s.gui);
    s.shot(&w, "week");
    let cal = w.global::<ui::Cal>();
    // Two events at the same time share the column.
    let boxes: Vec<_> = cal.get_timed().iter().filter(|e| e.day == 1).map(|e| (e.start, e.end, e.lane, e.lanes)).collect();
    assert_eq!(boxes, [(600, 660, 0, 2), (630, 750, 1, 2)]);
    s.key(&w, Key::RightArrow, &[]);
    assert_eq!(chosen(&s), (ui::View::Week, today + 7.days()));
    s.key(&w, "t", &[]);
    for (key, view, name) in [("d", ui::View::Day, "day"), ("y", ui::View::Year, "year"), ("m", ui::View::Month, "month")] {
        s.key(&w, key, &[]);
        assert_eq!(chosen(&s), (view, today));
        s.shot(&w, name);
    }
    let friday = cal.get_days().iter().find(|d| d.more == "3 more…").expect("a full day");
    assert_eq!(friday.chips.row_count(), 3);

    s.key(&w, "f", &[Key::Control]);
    for c in "budget".chars() { s.key(&w, SharedString::from(c), &[]); }
    s.wait(|| cal.get_searching());
    assert_eq!((w.get_back_label().as_str(), w.get_heading_strong().as_str(), cal.get_found().row_count()), ("Back to Month", "Search · 3 results", 3));
    s.shot(&w, "search");
    s.click(&w, "Back to Month");
    assert_eq!(chosen(&s), (ui::View::Month, today));
    assert!(!cal.get_searching());
    // Escape first clears the field, and in an empty one keeps the window.
    w.set_search("nothing like this".into());
    w.invoke_searched();
    s.wait(|| cal.get_searching());
    assert_eq!(cal.get_found().row_count(), 0);
    s.key(&w, Key::Escape, &[]);
    s.key(&w, Key::Escape, &[]);
    assert!(!cal.get_searching() && s.gui.calendar.frame.borrow().is_some());

    s.click(&w, "3 more…");
    assert_eq!(chosen(&s), (ui::View::Day, week + 4.days()));
    s.run("today");
    assert_eq!(chosen(&s), (ui::View::Day, today));
    cal.invoke_open_month(2);
    assert_eq!(chosen(&s), (ui::View::Month, today.first_of_year() + 2.months()));
    Ok(())
}

#[test]
fn drags_move_resize_and_copy() -> anyhow::Result<()> {
    let (s, w) = session()?;
    let week = fill(&s)?;
    let cal = w.global::<ui::Cal>();
    let column = (w.window().size().width as f32 / w.window().scale_factor() - 292.) / 7.;
    let drag = |name: &str, days: f32, y: f32| {
        let e = s.labelled(&w, name);
        let (at, size) = (e.absolute_position(), e.size());
        e.mock_drag(LogicalPosition::new(at.x + size.width / 2. + days * column, at.y + size.height / 2. + y), PointerEventButton::Left);
        s.settle();
    };
    // One hour later on the next day.
    drag("Short", 1., 48.);
    idle(&s);
    assert!(titles(&s, week + 3.days()).contains(&"15:00 Short".into()));
    assert!(!cal.get_shadow().active);

    // Drawing on empty time opens a new event of that length.
    let label = s.labelled(&w, "Meeting 3").absolute_position();
    let at = |days: f32, y: f32| LogicalPosition::new(label.x + 40. + days * column, label.y + y);
    let send = |event| w.window().dispatch_event(event);
    send(WindowEvent::PointerMoved { position: at(1., 0.) });
    send(WindowEvent::PointerPressed { position: at(1., 0.), button: PointerEventButton::Left });
    send(WindowEvent::PointerMoved { position: at(1., 40.) });
    send(WindowEvent::PointerMoved { position: at(1., 88.) });
    let shadow = cal.get_shadow();
    assert_eq!((shadow.active, shadow.day, shadow.start, shadow.end), (true, 5, 13 * 60, 15 * 60));
    s.shot(&w, "create");
    send(WindowEvent::PointerReleased { position: at(1., 88.), button: PointerEventButton::Left });
    s.settle();
    s.window::<ui::EventEditor>();
    super::editor::leave(&s.gui, |_| {});
    s.settle();
    assert!(s.gui.frames.find::<ui::EventEditor>().is_none());

    // The lower edge changes the end.
    let e = s.labelled(&w, "Meeting 4");
    let (x, y) = (e.absolute_position().x + 20., e.absolute_position().y + e.size().height - 2.);
    send(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
    send(WindowEvent::PointerPressed { position: LogicalPosition::new(x, y), button: PointerEventButton::Left });
    send(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y + 24.) });
    send(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y + 48.) });
    assert_eq!((cal.get_shadow().start, cal.get_shadow().end), (14 * 60, 15 * 60 + 30));
    s.shot(&w, "resize");
    send(WindowEvent::PointerReleased { position: LogicalPosition::new(x, y + 48.), button: PointerEventButton::Left });
    idle(&s);
    let event = feed::between(&s.gui, week + 4.days(), week + 5.days()).into_iter().find(|o| o.summary == "Meeting 4").unwrap();
    assert_eq!(event.end.strftime("%H:%M").to_string(), "15:30");

    // A repeating event asks first.
    drag("Budget", 0., -48.);
    s.wait(|| s.gui.frames.find::<crate::ui::dialogs::MessageDialog>().is_some());
    s.click(&s.window::<crate::ui::dialogs::MessageDialog>(), "This Occurrence");
    idle(&s);
    assert!(titles(&s, week + 1.day()).contains(&"09:00 Budget".into()));
    assert!(titles(&s, week + 2.days()).contains(&"10:00 Budget".into()));

    // All-day events move between days, in the month too.
    s.key(&w, "m", &[]);
    let holiday = s.labelled(&w, "Holiday");
    let at = holiday.absolute_position();
    holiday.mock_drag(LogicalPosition::new(at.x - column, at.y + 40.), PointerEventButton::Left);
    s.settle();
    idle(&s);
    assert!(titles(&s, week + 2.days()).contains(&"00:00 Holiday".into()));
    assert!(!titles(&s, week + 4.days()).contains(&"00:00 Holiday".into()));

    let id = s.gui.calendar.shown.borrow().iter().position(|o| o.summary == "Meeting 0").unwrap() as i32;
    cal.invoke_copy(id);
    assert!(cal.get_can_paste());
    cal.invoke_paste_at(0, 8 * 60);
    idle(&s);
    let first = s.gui.calendar.days.borrow()[0];
    assert_eq!(titles(&s, first), ["08:00 Meeting 0"]);
    Ok(())
}

#[test]
fn menus_open_at_the_pointer() -> anyhow::Result<()> {
    let (s, w) = session()?;
    let week = fill(&s)?;
    let right = |e: &ElementHandle| { e.mock_single_click(PointerEventButton::Right); s.settle(); };
    right(&s.labelled(&w, "Meeting 1"));
    s.shot(&w, "event-menu");
    s.click(&w, "Duplicate");
    idle(&s);
    assert_eq!(titles(&s, week + 4.days()).iter().filter(|t| *t == "11:00 Meeting 1").count(), 2);
    right(&s.labelled(&w, "Home"));
    s.shot(&w, "calendar-menu");
    Ok(())
}

#[test]
fn keyboard_selects_events() -> anyhow::Result<()> {
    let (s, w) = session()?;
    let week = fill(&s)?;
    let label = "Events. Use Up and Down to select, Home and End for first and last, and Enter to open.";
    let grid = s.labelled(&w, label);
    for _ in 0..60 {
        s.key(&w, Key::Tab, &[]);
        s.key(&w, Key::End, &[]);
        if grid.accessible_description().is_some_and(|d| d.starts_with("Meeting 4")) { break; }
    }
    assert!(grid.accessible_description().unwrap().starts_with("Meeting 4"));
    assert_eq!(chosen(&s).1, week + 4.days());
    s.key(&w, Key::Home, &[]);
    assert_eq!(chosen(&s).1, week + 1.day());
    s.key(&w, Key::DownArrow, &[]);
    s.shot(&w, "keyboard");
    assert!(grid.accessible_description().unwrap().starts_with("Overlap"));
    // Working hours stay in view while the selection is there.
    assert!(w.global::<ui::Cal>().get_scroll() < -300.);
    s.key(&w, Key::Return, &[]);
    s.window::<ui::EventEditor>();
    Ok(())
}

#[test]
fn calendar_list_and_tasks() -> anyhow::Result<()> {
    let (s, w) = session()?;
    let week = fill(&s)?;
    let side = w.global::<ui::Side>();
    s.click(&w, "Show Home");
    assert!(!cal::calendars(&s.db)?[0].visible && titles(&s, week + 3.days()).is_empty());
    super::reload(&s.gui);
    assert!(!side.get_accounts().row_data(0).unwrap().calendars.row_data(0).unwrap().shown);
    // Opening an event of a hidden calendar shows the calendar.
    let id = cal::calendars(&s.db)?[0].id;
    let start = cal::at_local(cal::Tz::LOCAL, (week + 1.day()).at(10, 0, 0, 0)).unwrap().instant;
    window::show_occurrence(&s.gui, id, "a", start);
    assert!(cal::calendars(&s.db)?[0].visible);
    assert_eq!(chosen(&s).1, week + 1.day());
    window::show_occurrence(&s.gui, id, "a", start + jiff::SignedDuration::from_secs(60));
    assert_eq!(w.get_status(), "This event has moved or is no longer available.");

    s.click(&w, "On this computer");
    super::reload(&s.gui);
    assert!(!side.get_accounts().row_data(0).unwrap().open);
    s.click(&w, "On this computer");

    s.click(&w, "Tasks");
    assert_eq!(side.get_tasks().row_count(), 1);
    s.click(&w, "Show done and cancelled");
    assert_eq!(side.get_tasks().row_count(), 2);
    s.shot(&w, "tasks");
    s.click(&w, "Pay *rent* now");
    idle(&s);
    assert!(side.get_tasks().iter().all(|t| t.done));
    s.click(&w, "Show done and cancelled");
    assert_eq!(side.get_tasks().row_count(), 0);
    side.invoke_pick_list(2);
    assert_eq!(side.get_destination(), "New tasks in Work (On this computer)");
    s.click(&w, "New task (Enter)");
    for c in "Tea".chars() { s.key(&w, SharedString::from(c), &[]); }
    s.key(&w, Key::Return, &[]);
    idle(&s);
    assert_eq!(side.get_tasks().iter().map(|t| t.title).collect::<Vec<_>>(), ["Tea"]);
    side.invoke_task_menu(0);
    idle(&s);
    assert_eq!(side.get_tasks().row_count(), 0);
    Ok(())
}

#[test]
fn settings_and_zones() -> anyhow::Result<()> {
    let (s, w) = session()?;
    let old = feed::prefs(&s.gui);
    let mut cfg = (*s.gui.cfg()).clone();
    cfg.calendar.timezone_support = true;
    cfg.calendar.week_start = Some("sunday".into());
    s.gui.cfg.replace(cfg.into());
    super::settings_changed(&s.gui, &old, false);
    assert!(w.global::<ui::Cal>().get_days().row_data(0).unwrap().label.starts_with("Sun"));
    let fields = w.global::<ui::Fields>();
    fields.invoke_find_zones("new_york".into());
    assert_eq!(fields.get_zones().iter().collect::<Vec<_>>(), ["America/New_York"]);
    w.invoke_pick_zone("America/New_York".into());
    assert_eq!(feed::tz_name(&s.gui).as_deref(), Some("America/New_York"));
    s.click(&w, "Time zone");
    s.shot(&w, "zones");
    let old = feed::prefs(&s.gui);
    let mut cfg = (*s.gui.cfg()).clone();
    cfg.calendar.timezone_support = false;
    s.gui.cfg.replace(cfg.into());
    super::settings_changed(&s.gui, &old, false);
    assert!(s.gui.calendar.tz.get().is_local());
    // Closing forgets the view.
    s.key(&w, "m", &[]);
    let weak = w.as_weak();
    drop(w);
    let frame = s.gui.calendar.frame.borrow().clone().unwrap();
    frame.ask_close();
    drop(frame);
    s.settle();
    assert!(weak.upgrade().is_none(), "window leaked");
    s.run("calendar");
    assert_eq!(chosen(&s).0, ui::View::Week);
    Ok(())
}
