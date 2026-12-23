//! Form, capture, pickers, tag tools, days and review through real windows.
use super::*;
use crate::testing::Session;
use slint::platform::Key;
use cal::{TaskBinding, Workflow};
use organize::has;


pub(super) struct Desk { pub s: Session, pub w: Rc<TaskWindow>, pub lists: Vec<Calendar> }

pub(super) fn day(offset: i64) -> Date { jiff::Zoned::now().date().checked_add(offset.days()).unwrap() }

pub(super) fn task(list: &Calendar, title: &str, edit: TaskEdit, flow: Workflow) -> TaskAction {
    TaskAction::Create(list.task_list_id(), TaskEdit { title: Some(title.into()), ..edit }, flow)
}

impl Desk {
    pub fn new(names: &[&str], seed: impl Fn(&Desk) -> Vec<TaskAction>) -> Result<Self> {
        let s = Session::seeded("", |db, folder| {
            let raw = b"From: Ann Example <ann@example.org>\r\nMessage-ID: <a@example.org>\r\nSubject: Report\r\n\r\nHello";
            db.insert_headers(folder, &[thurn_store::store::parse_header(1, raw, Some(1), 50, 0)])?;
            Ok(())
        })?;
        let acct = s.gui.cfg().pim_account(thurn_app::config::LOCAL_PIM)?;
        for name in names {
            thurn_mail::send::block_on(cal::create_collection(&acct, &s.gui.paths, cal::CollectionKind::Mixed, None, name, ""))?;
        }
        let lists = cal::calendars(&s.db)?;
        let w = host(&s.gui, true).context("no window")?;
        let d = Self { s, w, lists };
        let actions = seed(&d);
        if !actions.is_empty() { d.store(&actions)?; }
        Ok(d)
    }
    pub fn store(&self, actions: &[TaskAction]) -> Result<cal::TaskReceipt> {
        let receipt = cal::save_tasks(&self.s.gui.paths, &self.s.gui.cfg(), actions)?;
        self.w.reload();
        self.s.settle();
        Ok(receipt)
    }
    pub fn settle(&self) { self.s.wait(|| !self.w.busy.get()); }
    pub fn item(&self, title: &str) -> TaskItem {
        self.w.model().items.iter().find(|r| r.task.summary == title).unwrap_or_else(|| panic!("no {title}: {}", self.w.status())).clone()
    }
    pub fn view(&self, view: &str) {
        self.w.prefs.borrow_mut().view = view.into();
        self.w.navigation();
        self.w.redraw(&[]);
        self.s.settle();
    }
    pub fn select(&self, titles: &[&str]) {
        let ids: Vec<_> = titles.iter().map(|t| self.item(t).id()).collect();
        self.w.redraw(&ids);
        self.w.inspect();
        self.s.settle();
        assert_eq!(self.w.selected().len(), titles.len(), "{}", self.w.status());
    }
    pub fn editor(&self) -> TaskEditor<'_> { self.w.window.global() }
    pub fn picker(&self) -> TaskPicker<'_> { self.w.window.global() }
    pub fn planner(&self) -> TaskPlanner<'_> { self.w.window.global() }
}

pub(super) fn child(parent: &TaskBinding) -> TaskEdit { TaskEdit { parent: Some(Some(parent.clone())), ..Default::default() } }

#[test]
fn details_edit_one_task_or_many() -> Result<()> {
    let d = Desk::new(&["Work"], |d| vec![
        task(&d.lists[0], "Trip", Default::default(), Workflow { project: true, ..Default::default() }),
        task(&d.lists[0], "Pack", TaskEdit { categories: Some(vec!["old".into()]), ..Default::default() }, Default::default()),
        task(&d.lists[0], "Visa", TaskEdit { categories: Some(vec!["release".into()]), priority: Some(3), ..Default::default() }, Default::default()),
    ])?;
    let (s, w, e) = (&d.s, &d.w, d.editor());
    d.select(&["Pack"]);
    s.shot(&w.window, "details");
    // A choice saves at once, text waits for Save.
    e.invoke_choose("Priority".into(), 1);
    d.settle();
    assert_eq!(d.item("Pack").task.priority, 1, "{}", w.status());
    e.set_tag_text("rel".into());
    e.invoke_tags_typed("rel".into());
    s.settle();
    s.click(&w.window, "+ release");
    s.click(&w.window, "Remove old");
    assert!(w.dirty.get() && w.prevent_quit());
    w.reload();
    assert!(w.refresh_deferred.get());
    s.click(&w.window, "Save");
    d.settle();
    assert_eq!(d.item("Pack").task.categories, ["release"], "{}", w.status());
    assert!(!w.dirty.get());
    e.invoke_typed("Title".into(), "".into());
    w.save_form(false);
    assert_eq!(w.status(), "Enter a title");
    e.invoke_typed("Title".into(), "Pack bags".into());
    e.invoke_typed("Notes".into(), "One\nTwo".into());
    w.save_form(false);
    d.settle();
    assert_eq!(d.item("Pack bags").task.description, "One\nTwo");
    w.undo();
    d.settle();
    assert_eq!(d.item("Pack").task.description, "");
    // Mixed values change only when edited.
    d.select(&["Pack", "Visa"]);
    let form = e.get_form();
    assert!(form.multi && form.priority == 10);
    s.shot(&w.window, "details-many");
    e.invoke_tags_typed("travel".into());
    e.invoke_choose("Priority".into(), 0);
    w.save_form(false);
    d.settle();
    for title in ["Pack", "Visa"] {
        assert_eq!(d.item(title).task.categories, ["release", "travel"], "{}", w.status());
        assert_eq!(d.item(title).task.priority, 0);
    }
    w.undo();
    d.settle();
    // Dates come from the picker and save at once.
    d.select(&["Pack"]);
    e.invoke_pick_date("Deadline".into(), 10., 10.);
    s.settle();
    s.click(&w.window, "Tomorrow");
    s.click(&w.window, "Apply");
    d.settle();
    assert_eq!(d.item("Pack").task.deadline, Some(TaskDate::Day(day(1))), "{}", w.status());
    Ok(())
}

#[test]
fn unresolved_parent_and_local_repeats() -> Result<()> {
    let d = Desk::new(&["Work"], |d| vec![
        task(&d.lists[0], "Water", TaskEdit { deadline: Some(Some(TaskDate::Day(day(1)))), ..Default::default() }, Workflow { repeat_days: 7, ..Default::default() }),
    ])?;
    let raw = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:A\nSUMMARY:Lost\nRELATED-TO:gone\nEND:VTODO\nEND:VCALENDAR";
    d.s.db.put_event(d.lists[0].id, "local:A", "original", raw)?;
    let (w, e) = (&d.w, d.editor());
    w.reload();
    d.select(&["Lost"]);
    let form = e.get_form();
    use slint::Model as _;
    assert_eq!(form.parents.row_data(form.parent as usize).as_deref(), Some("Keep unresolved parent"));
    assert!(e.get_more() && !form.repair.is_empty());
    d.s.shot(&w.window, "details-repair");
    e.invoke_choose("Parent".into(), 0);
    w.save_form(false);
    d.settle();
    assert!(d.item("Lost").task.hierarchy_issue.is_none(), "{}", w.status());
    d.select(&["Water"]);
    let form = e.get_form();
    assert!(form.preview.contains(&day(8).to_string()) && form.repeat_position == 2, "{}", form.preview);
    e.set_more(true);
    let position = slint::LogicalPosition::new(950.0, 400.0);
    w.window.window().dispatch_event(slint::platform::WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: -2000.0 });
    d.s.shot(&w.window, "details-repeat");
    d.s.click(&w.window, "Skip This Occurrence");
    d.settle();
    assert_eq!(d.item("Water").task.deadline, Some(TaskDate::Day(day(8))), "{}", w.status());
    d.select(&["Water"]);
    // Drawing settles the scroll position.
    w.window.window().take_snapshot()?;
    d.s.click(&w.window, "Stop Repeating");
    d.settle();
    assert_eq!(d.item("Water").workflow.repeat_days, 0, "{}", w.status());
    Ok(())
}

#[test]
fn capture_from_mail_and_one_after_another() -> Result<()> {
    let d = Desk::new(&["Work"], |_| vec![])?;
    let (s, w) = (&d.s, &d.w);
    let row = s.db.list(&[s.first])?.remove(0);
    s.gui.capture_message(&row, Some("Excerpt".into()), None);
    let q = s.window::<CaptureWindow>();
    s.settle();
    s.shot(&q, "capture-mail");
    let e = q.global::<TaskEditor>();
    assert_eq!((q.get_heading().as_str(), e.get_title().as_str()), ("Quick Capture", "Report"));
    assert!(e.get_form().quote && !e.get_form().quote_on && e.get_form().inbox);
    let windows = || s.gui.frames.all().iter().filter(|f| f.is_open()).count();
    let before = windows();
    s.gui.capture_message(&row, None, None);
    assert_eq!(windows(), before, "a second capture must wait");
    s.click(&q, "Include selected email text in shared notes");
    s.key(&q, Key::Return, &[]);
    d.settle();
    assert!(w.quick.borrow().is_none() && !w.dirty.get(), "{}", w.status());
    let first = d.item("Report");
    assert_eq!(first.task.description, "Excerpt");
    assert!(first.workflow.source.is_some() && first.workflow.inbox);
    // Escape and the close button discard the draft.
    w.capture(false, None, None);
    let q = s.window::<CaptureWindow>();
    s.shot(&q, "capture");
    s.key(&q, "x", &[]);
    s.key(&q, Key::Escape, &[]);
    assert!(w.quick.borrow().is_none() && !w.dirty.get());
    // Enter saves and opens the next one, with the same parent.
    w.capture(false, Some(first.task.binding.clone()), None);
    for title in ["Two", "Three"] {
        let q = s.window::<CaptureWindow>();
        for c in title.chars() { s.key(&q, c.to_string(), &[]); }
        s.key(&q, Key::Return, &[]);
        d.settle();
        s.wait(|| w.quick.borrow().is_some());
    }
    let q = s.window::<CaptureWindow>();
    s.key(&q, "L", &[]);
    s.key(&q, "s", &[Key::Control]);
    d.settle();
    assert!(w.quick.borrow().is_none(), "{}", w.status());
    for title in ["Two", "Three", "L"] { assert_eq!(d.item(title).task.parent.as_ref(), Some(&first.task.binding.uid)); }
    Ok(())
}

#[test]
fn pickers_file_tasks_and_tags() -> Result<()> {
    let d = Desk::new(&["Work"], |d| ["Estimate", "Another"].iter()
        .map(|t| task(&d.lists[0], t, TaskEdit { categories: Some(vec!["Phone".into()]), ..Default::default() }, Workflow { inbox: true, ..Default::default() }))
        .collect())?;
    let (s, w, p) = (&d.s, &d.w, d.picker());
    let type_in = |text: &str| { p.set_text(text.into()); p.invoke_typed(text.into()); s.settle(); };
    d.view("Inbox");
    d.select(&["Estimate"]);
    w.quick_pick(true);
    s.settle();
    s.shot(&w.window, "pick-project");
    s.key(&w.window, Key::Escape, &[]);
    assert!(!p.get_open() && !w.picking.get() && !w.dirty.get());
    w.quick_pick(true);
    s.settle();
    for c in "Renewal".chars() { s.key(&w.window, c.to_string(), &[]); }
    s.key(&w.window, Key::Return, &[]);
    d.settle();
    let project = d.item("Renewal");
    assert!(project.workflow.project && !d.item("Estimate").workflow.inbox, "{}", w.status());
    assert_eq!(d.item("Estimate").task.parent, Some(project.task.binding.uid.clone()));
    assert_eq!(w.prefs.borrow().view, "Inbox");
    // Several tags at once. Others stay.
    d.view("All Tasks");
    d.select(&["Estimate", "Another"]);
    w.quick_pick(false);
    s.settle();
    for tag in ["Alex", "Billing"] {
        type_in(tag);
        s.key(&w.window, Key::Return, &[]);
    }
    s.shot(&w.window, "pick-tags");
    s.key(&w.window, Key::Return, &[Key::Control]);
    d.settle();
    for title in ["Estimate", "Another"] { assert_eq!(d.item(title).task.categories, ["Phone", "Alex", "Billing"], "{}", w.status()); }
    Ok(())
}

#[test]
fn tag_and_folder_tools() -> Result<()> {
    let d = Desk::new(&["Personal", "Business"], |d| {
        let tagged = |i: usize, title: &str| task(&d.lists[i], title, TaskEdit { categories: Some(vec!["Call".into()]), ..Default::default() }, Default::default());
        vec![tagged(0, "Bill"), tagged(1, "Invoice"), task(&d.lists[0], "Renewal", Default::default(), Workflow { project: true, ..Default::default() })]
    })?;
    let (s, w) = (&d.s, &d.w);
    let run = |target: &str, title: &str| {
        let menu = w.organization_menu(target);
        let Some((_, f)) = menu.iter().find(|c| c.0 == title) else { panic!("no {title}") };
        f(w);
        s.settle();
        d.settle();
    };
    let ask = |text: &str, ok: &str| {
        let q = s.window::<crate::ui::dialogs::TextDialog>();
        q.set_text(text.into());
        s.click(&q, ok);
    };
    let target = format!("project:{}", d.item("Renewal").id());
    run(&target, "Pause Project");
    assert!(d.item("Renewal").workflow.paused);
    run(&target, "Resume Project");
    run(&target, "Complete Project");
    assert!(d.item("Renewal").finished());
    run(&target, "Reopen Project");
    assert!(!d.item("Renewal").finished() && !d.item("Renewal").workflow.paused);
    run("Projects", "New Folder…");
    ask("Clients", "Save");
    let folder = w.prefs.borrow().organize.folders.keys().next().unwrap().clone();
    run(&target, "Move to Folder…");
    let q = s.window::<TaskChoiceWindow>();
    s.shot(&q, "move-definition");
    q.set_index(1);
    s.click(&q, "Move");
    assert_eq!(w.prefs.borrow().organize.filing[&d.item("Renewal").id()], folder);
    run(&format!("folder:{folder}"), "Remove Folder · Keep Projects");
    assert!(w.prefs.borrow().organize.filing.is_empty());

    run("tag:Call", "Drop Tag on This Device");
    assert!(w.prefs.borrow().organize.ordered().is_empty());
    w.reorganize(|c| c.retired = true);
    run("tag:Call", "Restore Tag");
    let key = w.prefs.borrow().organize.find("Call").unwrap();
    run("Tags", "New Tag…");
    ask("call", "Continue");
    assert_eq!(w.status(), "Choose a unique tag name without commas.");
    // No list is preselected when several use the tag.
    run("tag:Call", "Rename Tag…");
    ask("Phone", "Continue");
    let q = s.window::<TagChangeWindow>();
    s.click(&q, "Rename");
    assert!(q.get_error().starts_with("Select a writable list."));
    s.shot(&q, "tag-change");
    q.invoke_flipped(0, true);
    s.click(&q, "Rename");
    d.settle();
    assert_eq!(["Bill", "Invoice"].iter().filter(|t| has(&d.item(t), "Phone")).count(), 1, "{}", w.status());
    assert_eq!(w.prefs.borrow().organize.find("Call"), Some(key.clone()), "a part rename keeps the tag");
    w.undo();
    d.settle();
    let all = d.lists.iter().map(|c| c.id).collect();
    w.prefs.borrow_mut().saved.push(("Calls".to_owned(), "tag:Call".to_owned(), "tag:Call".to_owned(), 0).into());
    w.apply_tag(&key, "Call", Some("Ring back".into()), &all, &w.model());
    d.settle();
    assert_eq!(w.prefs.borrow().saved[0].query, "tag:\"Ring back\"");
    w.apply_tag(&key, "Ring back", None, &all, &w.model());
    d.settle();
    assert!(!w.model().items.iter().any(|r| has(r, "Ring back")));
    for name in ["Ring back", "Call"] {
        w.undo();
        d.settle();
        assert_eq!(w.prefs.borrow().organize.tags[&key].name, name, "{}", w.status());
    }
    assert_eq!(w.prefs.borrow().saved[0].query, "tag:Call");
    Ok(())
}

#[test]
fn days_and_events() -> Result<()> {
    let d = Desk::new(&["Studio"], |d| {
        let make = |title: &str, planned: Option<Date>, due: Option<Date>| task(&d.lists[0], title,
            TaskEdit { planned: Some(planned), deadline: Some(due.map(TaskDate::Day)), ..Default::default() }, Default::default());
        vec![make("Approve", None, Some(day(0))), make("Prepare", Some(day(0)), None), make("Feedback", None, Some(day(-1)))]
    })?;
    let (s, w, p) = (&d.s, &d.w, d.planner());
    let stamp = day(0).strftime("%Y%m%d");
    let ics = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:shared\nSUMMARY:Budget meeting\nDTSTART:{stamp}T100000\nDURATION:PT1H\nRRULE:FREQ=DAILY;COUNT=2\nEND:VEVENT\nEND:VCALENDAR");
    thurn_mail::send::block_on(cal::import_ics(&s.gui.cfg(), &s.gui.paths, &d.lists[0], &ics))?;
    let titles = |view: &str| -> Vec<String> {
        w.plan(view, day(0), w.visible.borrow().iter().flatten().map(|&i| (i, true)).collect()).into_iter()
            .filter_map(|r| match r { planner::Row::Section(s) => Some(s.title), _ => None }).collect()
    };
    let events = || w.shown.borrow().iter().flatten().filter(|r| matches!(r, planner::Row::Event(_))).count();
    d.view("Today");
    s.wait(|| events() == 1);
    assert_eq!(titles("Today"), ["Overdue", "Calendar", "Planned", "Due Today"]);
    s.shot(&w.window, "today");
    w.toggle_section("Today:Calendar");
    assert_eq!(events(), 0);
    w.toggle_section("Today:Calendar");
    d.select(&["Approve", "Prepare"]);
    w.schedule(day(1), false);
    d.settle();
    assert!(["Approve", "Prepare"].iter().all(|t| d.item(t).planned() == Some(day(1))), "{}", w.status());
    assert_eq!(d.item("Approve").task.deadline, Some(TaskDate::Day(day(0))));
    w.undo();
    d.settle();
    assert_eq!(d.item("Approve").planned(), None);
    d.select(&["Approve"]);
    w.schedule(day(1), true);
    d.settle();
    assert_eq!(d.item("Approve").task.deadline, Some(TaskDate::Day(day(1))));
    // Shift extends the range, at most six weeks.
    d.view("Upcoming");
    s.wait(|| events() == 2);
    w.window.global::<TaskShell>().set_month_on(true);
    w.prefs.borrow_mut().mini_calendar = true;
    w.month_grid();
    s.shot(&w.window, "upcoming");
    p.invoke_day(day(0).to_string().into(), false);
    p.invoke_day(day(1).to_string().into(), true);
    assert_eq!(planner::range(&w.prefs.borrow().view), Some((day(0), day(1))));
    p.invoke_day(day(60).to_string().into(), true);
    assert_eq!(w.status(), "Select up to six weeks.");
    s.wait(|| events() == 2);
    s.click(&w.window, "Calendar events");
    assert!(events() == 0 && w.prefs.borrow().hide_events);
    Ok(())
}

#[test]
fn review_keeps_its_place() -> Result<()> {
    let d = Desk::new(&["Work"], |d| (0..3).map(|i| task(&d.lists[0], ["A", "B", "C"][i as usize],
        TaskEdit { order: Some(i * 1024), ..Default::default() },
        Workflow { project: true, review: Some(day(i - 2).to_string()), ..Default::default() })).collect())?;
    let (s, w) = (&d.s, &d.w);
    let current = |title: &str| assert_eq!(*w.reviewing.borrow(), Some(d.item(title).id()), "{title}: {}", w.status());
    let before = d.item("B").workflow;
    d.view("Review");
    current("A");
    s.shot(&w.window, "review");
    s.click(&w.window, "Next project");
    for title in ["B", "C"] {
        current(title);
        s.click(&w.window, "Mark Reviewed");
        d.settle();
        assert_eq!(d.item(title).workflow.review, Some(day(7).to_string()), "{}", w.status());
    }
    current("A");
    for title in ["C", "B"] {
        w.undo();
        d.settle();
        current(title);
    }
    assert_eq!(d.item("B").workflow, before);
    w.review_interval();
    let q = s.window::<crate::ui::dialogs::TextDialog>();
    q.set_text("0".into());
    s.click(&q, "Save");
    assert_eq!(w.status(), "Enter a positive number of days.");
    // A save that lost the race must not advance.
    let item = d.item("B");
    let changed = Workflow { flagged: true, ..item.workflow.clone() };
    cal::save_tasks(&s.gui.paths, &s.gui.cfg(), &[TaskAction::Edit(Box::new(item), TaskEdit::default(), changed)])?;
    s.click(&w.window, "Mark Reviewed");
    d.settle();
    current("B");
    assert!(w.status().contains("changed"), "{}", w.status());
    Ok(())
}

#[test]
fn provider_limits_and_blockers() -> Result<()> {
    let d = Desk::new(&["Local", "Other"], |d| vec![
        task(&d.lists[0], "Cook", Default::default(), Workflow { project: true, sequential: true, ..Default::default() }),
        task(&d.lists[1], "Remote", TaskEdit { categories: Some(vec!["x".into()]), ..Default::default() }, Default::default()),
    ])?;
    let cook = d.item("Cook").task.binding;
    d.store(&[
        task(&d.lists[0], "Buy", TaskEdit { order: Some(1), start: Some(Some(TaskDate::Day(day(1)))), ..child(&cook) }, Default::default()),
        task(&d.lists[0], "Bake", TaskEdit { order: Some(2), ..child(&cook) }, Default::default()),
    ])?;
    let (s, w, e) = (&d.s, &d.w, d.editor());
    d.select(&["Bake"]);
    s.shot(&w.window, "details-blocked");
    s.click(&w.window, "Show Blocker");
    assert_eq!(w.selected_ids(), [d.item("Buy").id()]);
    w.go_back();
    assert_eq!(w.selected_ids(), [d.item("Bake").id()]);
    d.view("All Tasks");
    let mut model = Model::load(&s.gui.store, &s.gui.cfg())?;
    let other = model.index(d.item("Remote").task.calendar);
    let c = &mut model.lists[other];
    c.account = "second".into();
    c.url = "https://127.0.0.1:1/tasks".into();
    c.details.service = cal::Service::GoogleTasks;
    c.details.rights.edit = Some(true);
    let (list, id) = (c.task_list_id(), c.id);
    model.items.iter_mut().find(|r| r.task.calendar == id).unwrap().task.binding.list = list;
    w.model.replace(Rc::new(model));
    d.select(&["Remote"]);
    let form = e.get_form();
    assert!(!form.priority_enabled && !form.reminder.enabled && !form.tags_field && form.limits.contains("Unavailable here"), "{}", form.limits);
    s.shot(&w.window, "details-limits");
    w.quick_pick(false);
    assert!(w.status().starts_with("Tags unavailable in ") && !w.picking.get(), "{}", w.status());
    Ok(())
}
