use super::{dialogs, editor, feed, files, jobs, management, sharing, ui, window};
use crate::{testing::{ElementHandle, ElementRoot, Session}, ui::dialogs::MessageDialog};
use jiff::{SignedDuration, Timestamp, ToSpan};
use slint::{ComponentHandle, Model, platform::Key};
use std::{io::{Read, Write}, rc::Rc};
use thurn_app::{accounts, config::LOCAL_PIM, reminders::upcoming};
use thurn_mail::send::block_on;
use thurn_pim::{calendar::{self as cal, CollectionKind}, graph_calendar, invite::Elsewhere};

fn has(w: &impl ElementRoot, label: &str) -> bool { ElementHandle::find_by_accessible_label(w, label).next().is_some() }

fn enabled(w: &impl ElementRoot, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(w, label).next().is_some_and(|e| e.accessible_enabled() != Some(false))
}

fn idle(s: &Session) { s.wait(|| !super::busy(&s.gui)); }

fn answer(s: &Session, button: &str) {
    let d = s.window::<MessageDialog>();
    s.click(&d, button);
    s.wait(|| s.gui.frames.find::<MessageDialog>().is_none());
}

fn closed<T: ComponentHandle + 'static>(s: &Session) { s.wait(|| s.gui.frames.find::<T>().is_none()); }

fn session(names: &[&str]) -> anyhow::Result<(Session, ui::CalendarWindow)> {
    let s = Session::new(1)?;
    let account = s.gui.cfg().pim_account(LOCAL_PIM)?;
    for name in names { block_on(cal::create_collection(&account, &s.gui.paths, CollectionKind::Mixed, None, name, "#336699"))?; }
    s.run("calendar");
    let w = s.window();
    Ok((s, w))
}

fn put(s: &Session, data: &str) -> anyhow::Result<()> {
    let c = cal::calendars(&s.db)?.remove(0);
    block_on(cal::import_ics(&s.gui.cfg(), &s.gui.paths, &c, data))?;
    super::reload(&s.gui);
    Ok(())
}

fn event(uid: &str, more: &str) -> String {
    format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:{uid}\nSUMMARY:Budget\n{more}\nEND:VEVENT\nEND:VCALENDAR")
}

#[test]
fn unsaved_event_asks_first() -> anyhow::Result<()> {
    let (s, w) = session(&["Personal"])?;
    window::new_event_now(&s.gui);
    let form = s.window::<ui::EventEditor>();
    let data = form.global::<ui::EventData>();
    s.shot(&form, "test-new-event");
    assert!(!editor::has_edits(&s.gui) && has(&form, "Add Guests") && !has(&form, "Guests"));
    // Opening more fields is no edit.
    s.click(&form, "Add Guests");
    s.click(&form, "More Options");
    assert!(has(&form, "Guests") && has(&form, "alert") && !editor::has_edits(&s.gui));
    data.set_summary("Unsaved".into());
    assert!(editor::has_edits(&s.gui));
    window::new_event_now(&s.gui);
    s.settle();
    answer(&s, "Keep Editing");
    assert_eq!(data.get_summary(), "Unsaved");
    // Closing the calendar asks too, then saves and closes both.
    s.key(&w, "w", &[Key::Control]);
    answer(&s, "Save");
    closed::<ui::CalendarWindow>(&s);
    idle(&s);
    assert!(s.gui.frames.find::<ui::EventEditor>().is_none());
    assert!(cal::export_ics(&s.db, &cal::calendars(&s.db)?[0])?.contains("SUMMARY:Unsaved"));
    Ok(())
}

#[test]
fn outside_click_keeps_unsaved_event_until_confirmed() -> anyhow::Result<()> {
    let (s, w) = session(&["Personal"])?;
    // Monday: editor opens beside its column and leaves Tasks button clear. On Tuesday it covers it.
    let day = cal::week_start(feed::today(&s.gui));
    put(&s, &event("edited", &format!("DTSTART:{}T100000\nDURATION:PT1H", day.strftime("%Y%m%d"))))?;
    s.click(&w, "Budget");
    let form = s.window::<ui::CalendarWindow>();
    let data = form.global::<ui::EventData>();
    data.set_summary("Unsaved".into());
    s.click(&w, "Tasks");
    answer(&s, "Keep Editing");
    assert_eq!(data.get_summary(), "Unsaved");
    assert!(!w.get_tasks_visible());
    s.click(&w, "Tasks");
    answer(&s, "Discard Changes");
    s.wait(|| editor::current(&s.gui).is_none());
    assert_eq!(feed::between(&s.gui, day, day + 1.day())[0].summary, "Budget");
    Ok(())
}

#[test]
fn unreadable_fields_and_files() -> anyhow::Result<()> {
    let (s, _) = session(&["Personal"])?;
    let late = feed::today(&s.gui).at(23, 0, 0, 0);
    editor::new_event(&s.gui, late, late + 1.hour(), false);
    let form = s.window::<ui::EventEditor>();
    let data = form.global::<ui::EventData>();
    let start = data.get_start_time();
    data.set_start_time("noonish".into());
    s.click(&form, "Add");
    let d = s.window::<MessageDialog>();
    assert!(d.get_heading() == "Not saved" && d.get_detail().starts_with("noonish: give a time like"));
    answer(&s, "Close");
    // A late-evening default event ends tomorrow. This check needs both
    // times on the same day, independent of the runner's clock/time zone.
    data.set_end_date(data.get_start_date());
    data.set_start_time("23:59".into());
    data.set_end_time("0:10".into());
    s.click(&form, "Add");
    assert_eq!(s.window::<MessageDialog>().get_detail(), "it ends before it starts");
    answer(&s, "Close");
    data.set_start_time(start.clone());
    data.set_end_time(start);
    data.set_show_guests(true);
    data.set_guests("nobody".into());
    s.click(&form, "Add");
    assert_eq!(data.get_status(), "Enter a valid email address for each guest.");
    data.set_guests("".into());
    let (small, big) = (s.dir.path().join("notes.txt"), s.dir.path().join("big.bin"));
    std::fs::write(&small, "x")?;
    std::fs::write(&big, vec![0; (5 << 20) + 1])?;
    crate::files::ANSWERS.with_borrow_mut(|a| a.push_back(vec![small, big]));
    data.invoke_attach();
    s.settle();
    assert_eq!(data.get_files(), "notes.txt");
    data.invoke_clear_files();
    assert_eq!(data.get_files(), "None");
    Ok(())
}

#[test]
fn failed_save_keeps_the_editor() -> anyhow::Result<()> {
    let (s, _) = session(&["Personal"])?;
    window::new_event_now(&s.gui);
    let form = s.window::<ui::EventEditor>();
    let data = form.global::<ui::EventData>();
    data.set_summary("Unsaved edit".into());
    let me = editor::current(&s.gui).unwrap();
    me.run("Saving", None, || Err(graph_calendar::Conflict::Changed.to_string()));
    assert!(data.get_busy());
    editor::leave(&s.gui, |_| panic!("must wait"));
    assert_eq!(data.get_status(), "Wait for the calendar change to finish.");
    idle(&s);
    answer(&s, "Close");
    assert!(!data.get_busy() && data.get_summary() == "Unsaved edit");
    me.run("Saving", None, || Ok("Saved".into()));
    idle(&s);
    closed::<ui::EventEditor>(&s);
    let weak = Rc::downgrade(&me);
    drop((me, form));
    s.wait(|| weak.upgrade().is_none());

    // Jobs outlive the window and report in the main one.
    let (tx, rx) = std::sync::mpsc::channel();
    jobs::run(&s.gui, "Saving", || Err("closed calendar error".into()));
    jobs::run(&s.gui, "Next", move || { tx.send(()).unwrap(); Ok("done".into()) });
    let frame = s.gui.calendar.frame.borrow().clone().unwrap();
    frame.close();
    idle(&s);
    rx.try_recv()?;
    assert!(s.gui.frames.find::<MessageDialog>().is_none());
    assert!(s.gui.activity.borrow().iter().any(|e| e.error && e.text == "closed calendar error"));
    Ok(())
}

#[test]
fn series_edit_repeat_and_answers() -> anyhow::Result<()> {
    let (s, _) = session(&["Team"])?;
    let day = feed::today(&s.gui);
    let when = format!("DTSTART:{}T100000\nDURATION:PT1H\nRRULE:FREQ=DAILY;COUNT=2", day.strftime("%Y%m%d"));
    put(&s, &event("shared", &when))?;
    let find = |uid: &str| feed::between(&s.gui, day, day + 2.days()).into_iter().find(|o| o.uid == uid).unwrap();
    window::show_saved_event(&s.gui, &find("shared"));
    let form = s.window::<ui::CalendarWindow>();
    let data = form.global::<ui::EventData>();
    assert!(data.get_repeat() == 5 && data.get_repeat_note().contains("Pattern from this date"));
    // Cancel keeps the pattern, OK replaces it.
    s.click(&form, "Edit…");
    let d = s.window::<ui::RepeatDialog>();
    assert_eq!((d.get_freq(), d.get_ends(), d.get_times()), (0, 1, 2));
    s.click(&d, "Cancel");
    closed::<ui::RepeatDialog>(&s);
    assert!(!editor::has_edits(&s.gui));
    s.click(&form, "Edit…");
    let d = s.window::<ui::RepeatDialog>();
    d.set_times(3);
    s.click(&d, "OK");
    closed::<ui::RepeatDialog>(&s);
    s.wait(|| editor::has_edits(&s.gui));
    // The weekday choice of a monthly rule survives a second edit.
    s.click(&form, "Edit…");
    let d = s.window::<ui::RepeatDialog>();
    d.set_freq(2);
    s.settle();
    s.click(&d, &d.get_on_nth_text());
    s.shot(&d, "test-repeat");
    s.click(&d, "OK");
    closed::<ui::RepeatDialog>(&s);
    s.click(&form, "Edit…");
    let d = s.window::<ui::RepeatDialog>();
    assert_eq!((d.get_freq(), d.get_on(), d.get_times()), (2, 1, 3));
    s.settle();
    let nth = s.labelled(&d, &d.get_on_nth_text());
    assert_eq!(nth.accessible_checked(), Some(true));
    s.click(&d, "Cancel");
    closed::<ui::RepeatDialog>(&s);
    editor::leave(&s.gui, |_| {});
    s.settle();
    answer(&s, "Discard Changes");
    s.wait(|| editor::current(&s.gui).is_none());

    window::show_saved_event(&s.gui, &find("shared"));
    let form = s.window::<ui::CalendarWindow>();
    let data = form.global::<ui::EventData>();
    data.set_summary("Just once".into());
    s.click(&form, "Save");
    s.shot(&s.window::<MessageDialog>(), "test-scope");
    answer(&s, "This Occurrence");
    idle(&s);
    s.wait(|| editor::current(&s.gui).is_none());
    let titles: Vec<_> = feed::between(&s.gui, day, day + 2.days()).into_iter().map(|o| o.summary).collect();
    assert_eq!(titles, ["Just once", "Budget"]);

    put(&s, &event("guest", &format!("{when}\nORGANIZER:mailto:organizer@example.org\nATTENDEE;PARTSTAT=ACCEPTED:mailto:first@example.org")))?;
    window::show_saved_event(&s.gui, &find("guest"));
    let form = s.window::<ui::CalendarWindow>();
    let data = form.global::<ui::EventData>();
    s.shot(&form, "test-invited");
    let reply = data.get_reply();
    assert_eq!(reply.context, "Organizer · organizer@example.org\nReply as · first@example.org\nYour answer · accepted");
    assert!(has(&form, "Remove from Calendar…") && !has(&form, "Add Guests"));
    data.set_reply_notify(false);
    assert!(has(&form, "Your answer is recorded without emailing the organizer."));
    s.click(&form, "Decline");
    assert!(s.window::<MessageDialog>().get_detail().contains("No response email"));
    answer(&s, "Cancel");
    assert!(!super::busy(&s.gui));
    s.click(&form, "Propose New Time…");
    let d = s.window::<ui::ProposeDialog>();
    s.wait(|| editor::current(&s.gui).is_none());
    d.set_end("soon".into());
    s.click(&d, "Send");
    assert_eq!(s.window::<MessageDialog>().get_heading(), "Use times like 2026-12-10 15:00");
    answer(&s, "Close");
    d.set_end(d.get_start());
    s.click(&d, "Send");
    assert_eq!(s.window::<MessageDialog>().get_heading(), "Choose an end after the start.");
    answer(&s, "Close");
    s.click(&d, "Cancel");
    closed::<ui::ProposeDialog>(&s);

    window::show_saved_event(&s.gui, &find("guest"));
    s.click(&s.window::<ui::CalendarWindow>(), "Delegate…");
    let d = s.window::<ui::DelegateDialog>();
    s.shot(&d, "test-delegate");
    s.click(&d, "Send");
    assert_eq!(s.window::<MessageDialog>().get_heading(), "Enter one recipient address.");
    answer(&s, "Close");
    s.click(&d, "Cancel");

    window::show_saved_event(&s.gui, &find("shared"));
    s.click(&s.window::<ui::CalendarWindow>(), "Delete");
    answer(&s, "Entire Series");
    idle(&s);
    assert!(feed::between(&s.gui, day, day + 2.days()).iter().all(|o| o.uid == "guest"));
    Ok(())
}

#[test]
fn exchange_event_files_and_links() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let id = s.db.upsert_calendar("first", "https://graph.microsoft.com/v1.0/me/calendars/x", "Work", "", false, false)?;
    let mut cfg = (*s.gui.cfg()).clone();
    cfg.accounts[0].cal = Some(Default::default());
    cfg.filters.virus = thurn_app::config::ClamMode::Off;
    s.gui.replace_settings(std::sync::Arc::new(cfg), false);
    let file = |name: &str| format!(r##"{{"id":"{name}","name":"{name}","@odata.type":"#microsoft.graph.fileAttachment","contentType":null,"size":12}}"##);
    let day = feed::today(&s.gui);
    let raw = event("ex", &format!("DTSTART:{}T100000\nDURATION:PT1H\nX-THURN-GRAPH-ID:ex\nX-THURN-EXCHANGE-FILES:plan.pdf\nX-THURN-OUTLOOK-URL:https://outlook.office.com/x\nCONFERENCE;VALUE=URI:https://meet.example.org/a\nDESCRIPTION:Notes https://xn--80ak6aa92e.example/", day.strftime("%Y%m%d")));
    let listed = raw.replace("X-THURN-OUTLOOK", &format!("X-THURN-EXCHANGE-ATTACHMENTS:[{}]\nX-THURN-OUTLOOK", [file("plan.pdf"), file("setup.exe")].join("\\,")));
    s.run("calendar");
    for (raw, loaded) in [(raw, false), (listed, true)] {
        s.db.put_event(id, "https://graph.microsoft.com/v1.0/me/events/ex", if loaded { "2" } else { "1" }, &raw)?;
        super::reload(&s.gui);
        let saved = feed::between(&s.gui, day, day + 1.day()).remove(0);
        window::show_saved_event(&s.gui, &saved);
        let form = s.window::<ui::CalendarWindow>();
        let data = form.global::<ui::EventData>();
        assert!(data.get_can_overwrite() && has(&form, "View attachments in Outlook") && has(&form, "Join meeting"));
        assert_eq!((data.get_exchange_loadable(), data.get_exchange_loaded()), (!loaded, loaded));
        s.shot(&form, if loaded { "test-exchange" } else { "test-exchange-names" });
        if loaded {
            let rows: Vec<_> = data.get_exchange_rows().iter().map(|r| (r.name.to_string(), r.save_only)).collect();
            assert_eq!(rows, [("plan.pdf".into(), false), ("setup.exe".into(), true)]);
            s.click(&form, "Open");
            assert_eq!(s.window::<MessageDialog>().get_heading(), "Could not access the attachment");
            answer(&s, "Close");
            assert!(data.get_status().starts_with("plan.pdf: ") && !data.get_exchange_rows().row_data(0).unwrap().busy);
            s.click(&form, "Join meeting");
            let d = s.window::<ui::LinkDialog>();
            assert_eq!((d.get_host().as_str(), d.get_open_label().as_str()), ("meet.example.org", "Open Link"));
            s.shot(&d, "test-link");
            s.key(&d, Key::Escape, &[]);
        } else {
            s.click(&form, "Load attachments");
            s.wait(|| data.get_status().starts_with("Loading attachments: "));
        }
    }
    Ok(())
}

#[test]
fn answers_elsewhere_are_asked_in_turn() -> anyhow::Result<()> {
    let (s, _) = session(&[])?;
    let one = |uid: &str| Elsewhere {
        uid: uid.into(), instance: 0, summary: uid.into(), calendar: "Work".into(), calendar_id: 1, account: "first".into(),
        email: "first@example.org".into(), partstat: "ACCEPTED".into(), was: "TENTATIVE".into(),
    };
    super::synced(&s.gui, "Synced", vec![one("First"), one("Second")]);
    s.settle();
    for (name, button) in [("First", "Later"), ("Second", "Don't Send")] {
        let d = s.window::<MessageDialog>();
        assert!(d.get_heading().contains(name) && d.get_detail().starts_with("Your response changed from maybe to accepted on another device."));
        s.click(&d, button);
    }
    closed::<MessageDialog>(&s);
    Ok(())
}

#[test]
fn guests_ask_before_mail() -> anyhow::Result<()> {
    let (s, _) = session(&["Team", "Other"])?;
    window::new_event_now(&s.gui);
    let form = s.window::<ui::EventEditor>();
    let data = form.global::<ui::EventData>();
    // Two calendars and no default: nothing is chosen for the user.
    if data.get_calendars().row_count() == 3 {
        s.click(&form, "Add");
        assert_eq!(data.get_status(), "Calendar unavailable. Choose an available calendar before saving.");
        data.set_calendar(1);
    }
    data.set_summary("Lunch".into());
    data.set_show_guests(true);
    data.set_guests("bob@example.org".into());
    s.click(&form, "Add");
    let d = s.window::<MessageDialog>();
    assert!(d.get_heading() == "Send invitations?" && d.get_detail().contains("From first@example.org\nTo bob@example.org"));
    answer(&s, "Cancel");
    s.click(&form, "Add");
    answer(&s, "Save Only");
    idle(&s);
    closed::<ui::EventEditor>(&s);
    let day = feed::today(&s.gui);
    let saved = feed::between(&s.gui, day, day + 1.day()).remove(0);
    window::show_saved_event(&s.gui, &saved);
    let form = s.window::<ui::CalendarWindow>();
    let data = form.global::<ui::EventData>();
    assert!(data.get_guests() == "bob@example.org" && data.get_guest_status() == "bob@example.org: no answer yet");
    // Move to the other calendar.
    data.set_calendar(1 - data.get_calendar());
    s.click(&form, "Save");
    answer(&s, "Save Only");
    idle(&s);
    let moved = feed::between(&s.gui, day, day + 1.day());
    assert!(moved.len() == 1 && moved[0].calendar != saved.calendar);
    Ok(())
}

#[test]
fn import_review_and_export() -> anyhow::Result<()> {
    let (s, w) = session(&["A", "B"])?;
    let data = event("same", "DTSTART:20270210T120000Z");
    put(&s, &data)?;
    let cals = cal::calendars(&s.db)?;
    let path = s.dir.path().join("review.ics");
    std::fs::write(&path, &data)?;
    crate::files::ANSWERS.with_borrow_mut(|a| a.push_back(vec![path]));
    s.run("cal-import");
    let d = s.window::<ui::ImportDialog>();
    let blank = d.get_calendars().row_count() as i32 - 2;
    assert!(blank == 0 || d.get_review() == "Default unavailable. Choose a destination.");
    d.set_calendar(blank);
    d.invoke_calendar_changed();
    s.wait(|| d.get_ready());
    s.shot(&d, "test-import");
    assert!(enabled(&d, "Import and Replace") && d.get_review().contains("0 new · 1 to replace · 0 skipped"));
    d.set_calendar(blank + 1);
    d.invoke_calendar_changed();
    s.wait(|| d.get_ready());
    s.click(&d, "Import");
    idle(&s);
    assert!(w.get_status().starts_with("Imported 1 items into B (") && cal::export_ics(&s.db, &cals[1])?.contains("Budget"));

    let out = s.dir.path().join("out.ics");
    crate::files::ANSWERS.with_borrow_mut(|a| a.push_back(vec![out.clone()]));
    s.run("cal-export");
    s.click(&s.window::<ui::ExportDialog>(), "Export…");
    s.settle();
    assert!(std::fs::read_to_string(out)?.contains("Budget") && w.get_status().starts_with("Exported A to "));

    let bad = s.dir.path().join("bad.ics");
    std::fs::write(&bad, "hello")?;
    files::open(&s.gui, &bad);
    assert_eq!(s.window::<MessageDialog>().get_heading(), "Cannot open bad.ics");
    answer(&s, "Close");
    s.gui.calendar.anchor.set("2027-02-10".parse()?);
    s.run("cal-print");
    assert!(s.window::<MessageDialog>().get_detail().starts_with("2 events · "));
    Ok(())
}

#[test]
fn manage_collections() -> anyhow::Result<()> {
    let (s, _) = session(&["Both"])?;
    let c = cal::calendars(&s.db)?.remove(0);
    management::manage(&s.gui);
    let d = s.window::<ui::ManageWindow>();
    s.shot(&d, "test-manage");
    s.click(&d, "Show events");
    assert!(!cal::calendars(&s.db)?[0].visible && c.tasks_visible(&s.db)?);
    s.click(&d, "Show tasks");
    s.click(&d, "Show events");
    assert!(cal::calendars(&s.db)?[0].visible && !c.tasks_visible(&s.db)?);
    s.click(&d, "Show tasks");
    s.click(&d, "Default calendar");
    idle(&s);
    assert_eq!(s.gui.cfg().calendar.default_calendar, Some(c.preference_key()));
    management::manage(&s.gui);
    s.click(&s.window::<ui::ManageWindow>(), "New Task List…");
    let d = s.window::<ui::NewCollection>();
    assert!(!enabled(&d, "Create List"));
    s.shot(&d, "test-new-list");
    s.click(&d, "Name");
    for c in "Errands".chars() { s.key(&d, slint::SharedString::from(c), &[]); }
    s.click(&d, "Create List");
    idle(&s);
    let list = cal::calendars(&s.db)?.into_iter().find(|c| c.name == "Errands").unwrap();
    assert!(list.has_tasks() && !list.has_events());
    assert_eq!(s.gui.calendar.task_scope.get(), Some(list.task_list_id()));

    management::info(&s.gui, &list);
    let d = s.window::<ui::CalendarInfo>();
    s.shot(&d, "test-info");
    d.set_name("Shopping".into());
    s.click(&d, "Save");
    idle(&s);
    let list = cal::calendars(&s.db)?.into_iter().find(|c| c.name == "Shopping").unwrap();
    management::delete(&s.gui, &list);
    s.settle();
    assert!(s.window::<MessageDialog>().get_heading().starts_with("Delete the task list Shopping"));
    answer(&s, "Delete with Contents");
    idle(&s);
    assert_eq!(cal::calendars(&s.db)?.len(), 1);
    Ok(())
}

#[test]
fn sync_controls_and_errors_of_an_account() -> anyhow::Result<()> {
    let s = Session::seeded("", |_, _| Ok(()))?;
    let id = s.db.upsert_calendar("first", "https://127.0.0.1:1/home/list/", "Project", "", false, false)?;
    let mut cfg = (*s.gui.cfg()).clone();
    cfg.accounts[0].cal = Some(Default::default());
    cfg.calendar.default_calendar = Some(cal::calendars(&s.db)?[0].preference_key());
    s.gui.replace_settings(std::sync::Arc::new(cfg), false);
    s.run("calendar");
    management::manage(&s.gui);
    let d = s.window::<ui::ManageWindow>();
    s.shot(&d, "test-manage-account");
    assert!(has(&d, "Pause Sync…") && !has(&d, "Unsubscribe…"));
    s.click(&d, "Show events");
    assert!(s.gui.calendar.hidden.borrow().contains(&id) && s.gui.calendar.cals.borrow().len() == 1);
    s.click(&d, "Pause Sync…");
    answer(&s, "Pause Sync");
    idle(&s);
    assert!(s.gui.calendar.cals.borrow().is_empty());
    management::manage(&s.gui);
    let d = s.window::<ui::ManageWindow>();
    assert!(has(&d, "Resume Sync") && has(&d, "Default event calendar unavailable. Choose a new default below."));
    s.click(&d, "Done");
    // Requests that fail stay in their window.
    let c = cal::calendars(&s.db)?.remove(0);
    sharing::sharing(&s.gui, &c);
    let d = s.window::<ui::SharingWindow>();
    s.wait(|| d.get_message() != "Loading…");
    assert!(!d.get_message().is_empty());
    s.click(&d, "Done");
    sharing::browse(&s.gui, "first");
    let d = s.window::<ui::BrowseWindow>();
    s.wait(|| d.get_message() != "Loading…");
    s.shot(&d, "test-browse-error");
    assert!(!d.get_message().is_empty());
    Ok(())
}

#[test]
fn subscription_add_rename_remove() -> anyhow::Result<()> {
    let (s, _) = session(&[])?;
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let url = format!("http://{}/events.ics", listener.local_addr()?);
    let feed = std::thread::spawn(move || -> std::io::Result<()> {
        let (mut socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        let mut request = [0; 4096];
        let n = socket.read(&mut request)?;
        assert!(request[..n].starts_with(b"GET /events.ics "));
        let body = event("test", "DTSTART:20270101T120000Z").replace('\n', "\r\n") + "\r\n";
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    });
    dialogs::new_subscription(&s.gui);
    let d = s.window::<ui::NewSubscription>();
    assert!(!enabled(&d, "Subscribe"));
    d.set_url(url.as_str().into());
    d.invoke_url_edited();
    d.set_name("Test feed".into());
    s.shot(&d, "test-subscribe");
    s.click(&d, "Subscribe");
    idle(&s);
    feed.join().unwrap()?;
    assert_eq!(s.gui.cfg().subscriptions[0].url, url);
    let sub = || s.gui.calendar.cals.borrow().iter().find(|c| c.is_subscription()).cloned().unwrap();
    assert_eq!(sub().name, "Test feed");
    window::show_calendar(&s.gui, sub().id, false);
    super::reload(&s.gui);
    assert!(s.gui.calendar.hidden.borrow().contains(&sub().id) && sub().sync_enabled);
    // An edit of the file made elsewhere is picked up too.
    accounts::add_search(&s.gui.paths.config_file, "Saved", "is:read")?;
    management::info(&s.gui, &sub());
    let d = s.window::<ui::CalendarInfo>();
    s.shot(&d, "test-info-feed");
    d.set_name("Renamed".into());
    s.click(&d, "Save");
    idle(&s);
    assert_eq!((s.gui.cfg().subscriptions[0].name.as_str(), sub().name.as_str()), ("Renamed", "Renamed"));
    assert!(s.gui.cfg().searches.iter().any(|x| x.name == "Saved"));
    management::delete(&s.gui, &sub());
    s.settle();
    answer(&s, "Unsubscribe");
    idle(&s);
    assert!(s.gui.cfg().subscriptions.is_empty() && !s.gui.calendar.cals.borrow().iter().any(|c| c.is_subscription()));
    Ok(())
}

#[test]
fn reminders_follow_the_calendar() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let r = &s.gui.reminders;
    let id = s.db.upsert_calendar(LOCAL_PIM, "local:1", "Local", "", false, false)?;
    s.wait(|| r.until.get().is_some());
    assert!(r.watched.get());
    let start = Timestamp::from_second(Timestamp::now().as_second() + 3600)?;
    let later = start + SignedDuration::from_mins(30);
    for (title, time) in [("First", start), ("Rescheduled", later)] {
        let raw = event("one", &format!("DTSTART:{}\nDURATION:PT1H\nBEGIN:VALARM\nACTION:DISPLAY\nTRIGGER:-PT5M\nEND:VALARM", time.strftime("%Y%m%dT%H%M%SZ")))
            .replace("Budget", title).replace('\n', "\r\n") + "\r\n";
        s.db.transaction(|db| db.put_event(id, "one", title, &raw))?;
        s.wait(|| r.queue.borrow().front().is_some_and(|o| o.summary == title));
        assert_eq!((r.queue.borrow().len(), r.next().unwrap().as_second()), (1, time.as_second() - 300));
    }
    let target = r.register(r.queue.borrow().front().unwrap());
    super::open_notification(&s.gui, target);
    assert_eq!(s.window::<ui::CalendarWindow>().global::<ui::EventData>().get_summary(), "Rescheduled");
    super::open_notification(&s.gui, i64::MIN);
    assert_eq!(s.window::<ui::CalendarWindow>().get_status(), "This reminder has expired.");
    let (at, second) = (r.next().unwrap(), SignedDuration::from_secs(1));
    let paths = || s.gui.paths.clone();
    assert_eq!(upcoming(paths(), &s.gui.cfg(), at - second, at)?.len(), 1);
    assert!(upcoming(paths(), &s.gui.cfg(), at, later)?.is_empty());
    s.db.delete_event(id, "one")?;
    s.wait(|| r.queue.borrow().is_empty());
    super::open_notification(&s.gui, target);
    assert_eq!(s.window::<ui::CalendarWindow>().get_status(), "This event has moved or is no longer available.");
    Ok(())
}
