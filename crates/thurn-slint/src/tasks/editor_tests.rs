//! Form, capture, pickers, tag tools, days and review through real windows.
use super::*;
use crate::testing::Session;
use slint::platform::Key;
use cal::{TaskBinding, Workflow};
use organize::has;


pub(super) struct Desk { pub s: Session, pub w: Rc<TaskWindow>, pub lists: Vec<Calendar> }

pub(super) fn day(offset: i64) -> Date { jiff::ZonedDateTime::now().date().checked_add(offset.days()).unwrap() }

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
        // A standalone Tasks launch opened the window before we seeded these lists.
        if let Some(w) = open_window(&s.gui) { w.reload(); }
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
    // Inspector choices and text are saved together.
    e.set_scheduling(true);
    e.invoke_choose("Priority".into(), 1);
    d.settle();
    assert_eq!(d.item("Pack").task.priority, 0);
    assert!(w.dirty.get());
    w.act("toggle-details");
    assert!(w.window.global::<TaskShell>().get_show_details());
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
    assert_eq!(d.item("Pack").task.priority, 1);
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
    // Applying a date stages it. Cancel discards it, Save commits it.
    d.select(&["Pack"]);
    e.invoke_pick_date("Deadline".into(), 10., 10.);
    s.settle();
    s.click(&w.window, "Tomorrow");
    s.click(&w.window, "Apply");
    d.settle();
    assert_eq!(d.item("Pack").task.deadline, None);
    e.invoke_cancel();
    assert!(!w.dirty.get());
    e.invoke_pick_date("Deadline".into(), 10., 10.);
    s.settle();
    s.click(&w.window, "Tomorrow");
    s.click(&w.window, "Apply");
    e.invoke_save();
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
    assert!(e.get_form().email_notice.contains("link stays on this device"));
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
fn capture_follows_project_across_lists_without_moving_existing_tasks() -> Result<()> {
    use slint::Model as _;
    let d = Desk::new(&["Personal", "Work"], |d| vec![
        task(&d.lists[0], "Travel", Default::default(), Workflow { project: true, ..Default::default() }),
        task(&d.lists[1], "Launch", Default::default(), Workflow { project: true, ..Default::default() }),
    ])?;
    let (s, w) = (&d.s, &d.w);
    d.view("All Tasks");
    w.capture(false, None, None);
    let q = s.window::<CaptureWindow>();
    let e = q.global::<TaskEditor>();
    let p = q.global::<TaskPicker>();
    e.set_title("Call vendor".into());
    e.invoke_typed("Title".into(), "Call vendor".into());
    s.shot(&q, "choose-destination");
    assert_eq!(e.get_form().list, -1);
    assert!(!e.get_form().can_save);
    let pick = |name: &str| {
        e.invoke_pick_project(10., 10.);
        s.settle();
        let n = p.get_rows().iter().position(|r| r.starts_with(name)).unwrap();
        p.invoke_chosen(n as i32);
        s.settle();
    };
    pick("Travel");
    assert_eq!(e.get_form().list, 0);
    assert!(e.get_form().can_save && e.get_form().destination_fixed);
    pick("Launch");
    assert_eq!(e.get_form().list, 1);
    assert_eq!(e.get_form().project, "Launch");
    s.shot(&q, "project-destination");
    e.invoke_choose("List".into(), 0);
    assert_eq!(e.get_form().list, 1);
    s.click(&q, "Create");
    d.settle();
    let row = d.item("Call vendor");
    assert_eq!(row.task.calendar, d.lists[1].id);
    assert_eq!(row.task.parent, Some(d.item("Launch").task.binding.uid));
    assert!(!row.workflow.inbox);
    assert_eq!(w.prefs.borrow().view, "All Tasks");
    d.select(&["Call vendor"]);
    d.editor().invoke_pick_project(10., 10.);
    assert!(d.picker().get_rows().iter().all(|r| !r.contains("Travel")));
    d.picker().invoke_close();
    w.reveal_selected();
    s.settle();
    assert_eq!(w.prefs.borrow().view, d.lists[1].task_list_id().id.to_string());
    assert!(w.window.global::<TaskNav>().get_rows().iter().any(|r| r.text == "Work" && r.selected));
    Ok(())
}

#[test]
fn mail_suggestions_follow_references_and_respect_the_destination() -> Result<()> {
    let d = Desk::new(&["Personal", "Work"], |d| vec![
        task(&d.lists[1], "Launch", Default::default(), Workflow { project: true, ..Default::default() }),
    ])?;
    let (s, w) = (&d.s, &d.w);
    let row = s.db.list(&[s.first])?.remove(0);
    let source = cal::MailSource::capture(&s.db, &row)?;
    let edit = TaskEdit { categories: Some(vec!["Budget".into()]), ..child(&d.item("Launch").task.binding) };
    d.store(&[task(&d.lists[1], "Check totals", edit, Workflow { source: Some(source), ..Default::default() })])?;
    let raw = b"From: Ann Example <ann@example.org>\r\nMessage-ID: <b@example.org>\r\nReferences: <a@example.org>\r\nSubject: Re: Fwd: Launch Review\r\n\r\nHello";
    s.db.insert_headers(s.first, &[thurn_store::store::parse_header(2, raw, Some(2), 50, 0)])?;
    let reply = s.db.list(&[s.first])?.into_iter().find(|r| r.id != row.id).unwrap();
    let raw = b"From: Ann Example <ann@example.org>\r\nMessage-ID: <unrelated@example.org>\r\nSubject: Another report\r\n\r\nHello";
    s.db.insert_headers(s.first, &[thurn_store::store::parse_header(3, raw, Some(3), 50, 0)])?;
    let other = s.db.list(&[s.first])?.into_iter().find(|r| r.id != row.id && r.id != reply.id).unwrap();
    let link = cal::MailSource::capture(&s.db, &other)?;
    let hints = capture::hints(&s.gui, &w.model(), &other, &link, None, None);
    assert_eq!(hints.projects.len(), 1);
    assert_eq!(hints.tags, [(d.lists[1].id, "Budget".to_owned())]);
    assert!(hints.existing.is_none());

    s.gui.capture_message(&reply, Some("Send revised estimate".into()), None);
    let q = s.window::<CaptureWindow>();
    let e = q.global::<TaskEditor>();
    assert_eq!(e.get_title(), "Launch Review");
    assert!(!e.get_form().can_save);
    assert!(e.get_form().sender.contains("Ann"));
    e.invoke_choose("List".into(), 0);
    use slint::Model as _;
    assert!(e.get_form().suggested_project.is_empty() && e.get_form().suggested_tags.row_count() == 0);
    e.invoke_choose("List".into(), 1);
    s.settle();
    s.shot(&q, "capture-thread");
    assert_eq!(e.get_form().suggested_project, "Launch");
    assert_eq!(e.get_form().suggested_tags.row_data(0).unwrap(), "Budget");
    s.click(&q, "Use selected text as title");
    s.click(&q, "Add to Inbox");
    d.settle();
    let captured = d.item("Send revised estimate");
    assert!(captured.workflow.inbox && captured.task.parent.is_none());
    assert!(captured.task.description.is_empty() && captured.task.categories.is_empty());
    d.view("Inbox");
    d.select(&["Send revised estimate"]);
    s.shot(&w.window, "inbox-suggestions");
    s.click(&w.window, "+ Budget");
    s.click(&w.window, "Project · Launch");
    s.click(&w.window, "Mark Organized");
    d.settle();
    let filed = d.item("Send revised estimate");
    assert!(!filed.workflow.inbox && !filed.finished());
    assert_eq!(filed.task.categories, ["Budget"]);
    assert_eq!(filed.task.parent, Some(d.item("Launch").task.binding.uid));
    assert!(filed.workflow.source.is_some());

    s.gui.capture_message(&reply, None, None);
    let q = s.window::<CaptureWindow>();
    assert_eq!(q.global::<TaskEditor>().get_form().related, "Send revised estimate");
    s.click(&q, "Open Existing Task");
    s.settle();
    assert!(w.quick.borrow().is_none());
    assert_eq!(w.selected_ids(), [filed.id()]);
    assert_eq!(w.model().items.len(), 3);
    // Once the user edits, jumping to the existing task would discard their work.
    s.gui.capture_message(&reply, None, None);
    let q = s.window::<CaptureWindow>();
    let e = q.global::<TaskEditor>();
    e.invoke_typed("Title".into(), "Follow up".into());
    assert!(e.get_form().related.is_empty());
    e.invoke_related();
    assert!(w.quick.borrow().is_some());
    e.invoke_cancel();
    Ok(())
}

#[test]
fn organize_inbox_browses_one_task_at_a_time() -> Result<()> {
    let d = Desk::new(&["Personal", "Work"], |d| {
        let row = d.s.db.list(&[d.s.first]).unwrap().remove(0);
        let source = cal::MailSource::capture(&d.s.db, &row).unwrap();
        [
            ("Send the revised estimate", 1, Some(-1), Some("Budget")),
            ("Confirm the launch date with the team", 1, Some(0), Some("Launch")),
            ("Pick up replacement filters", 0, None, Some("Errands")),
            ("Draft the quarterly summary", 1, Some(3), Some("Finance")),
            ("Schedule the bike tune-up", 0, None, None),
            ("Review the onboarding checklist", 1, Some(7), Some("Team")),
        ].into_iter().enumerate().map(|(n, (title, list, due, tag))| {
            let edit = TaskEdit {
                deadline: due.map(|days| Some(TaskDate::Day(day(days)))),
                categories: tag.map(|name| vec![name.to_owned()]),
                notes: (n == 3).then(|| "Include the regional estimates.".into()),
                ..Default::default()
            };
            task(&d.lists[list], title, edit, Workflow {
                inbox: true, source: (n == 0).then(|| source.clone()), flagged: n == 1, ..Default::default()
            })
        }).collect()
    })?;
    let (s, w) = (&d.s, &d.w);
    d.view("Inbox");
    w.set_sort(1);
    w.draw();
    s.shot(&w.window, "inbox-list");
    s.click(&w.window, "Organize Inbox");
    s.settle();
    let e = d.editor();
    assert_eq!((e.get_form().inbox_position, e.get_form().inbox_count), (1, 6));
    assert_eq!(e.get_title(), "Send the revised estimate");
    s.shot(&w.window, "inbox-organize");
    s.click(&w.window, "Plan for Today");
    assert!(w.dirty.get() && !e.get_form().planned.unset);
    assert_eq!(d.item("Send the revised estimate").planned(), None);
    s.shot(&w.window, "inbox-planned");
    s.click(&w.window, "Cancel");
    assert!(e.get_form().planned.unset && !w.dirty.get());
    s.click(&w.window, "Next Inbox task");
    assert_eq!(e.get_form().inbox_position, 2);
    s.click(&w.window, "Previous Inbox task");
    assert_eq!(e.get_form().inbox_position, 1);
    assert!(w.undo.is_empty());
    w.window.window().set_size(LogicalSize::new(760., 580.));
    s.wait(|| w.narrow.get());
    s.shot(&w.window, "inbox-small");
    s.click(&w.window, "Organize Inbox");
    s.settle();
    assert!(w.window.global::<TaskShell>().get_show_details());
    e.invoke_tags_typed("Estimate".into());
    e.invoke_browse_inbox(1);
    assert_eq!(e.get_form().inbox_position, 1);
    s.shot(&w.window, "inbox-small-details");
    s.click(&w.window, "Organize & Next");
    d.settle();
    assert!(w.window.global::<TaskShell>().get_show_details());
    assert_eq!((e.get_form().inbox_position, e.get_form().inbox_count), (1, 5));
    assert_eq!(e.get_title(), "Confirm the launch date with the team");
    let first = d.item("Send the revised estimate");
    assert!(!first.finished() && !first.workflow.inbox && has(&first, "Estimate"));
    Ok(())
}

#[test]
fn inbox_filing_skips_context_parents_and_respects_search() -> Result<()> {
    let d = Desk::new(&["Work"], |d| vec![
        task(&d.lists[0], "Operations", Default::default(), Workflow { project: true, ..Default::default() }),
    ])?;
    let parent = d.item("Operations").task.binding;
    let inbox = Workflow { inbox: true, ..Default::default() };
    d.store(&[
        task(&d.lists[0], "Review invoice", child(&parent), inbox.clone()),
        task(&d.lists[0], "Review shipment", child(&parent), inbox.clone()),
        task(&d.lists[0], "Make a call", Default::default(), inbox),
    ])?;
    d.view("Inbox");
    d.w.set_search("Review");
    d.w.draw();
    d.w.browse_inbox(0);
    let e = d.editor();
    assert_eq!(e.get_form().inbox_count, 2);
    assert_eq!(e.get_title(), "Review invoice");
    e.invoke_choose("Priority".into(), 2);
    assert!(d.w.dirty.get() && !d.w.busy.get());
    e.invoke_organize();
    d.settle();
    assert_eq!(d.item("Review invoice").task.priority, 2);
    assert_eq!(e.get_title(), "Review shipment");
    assert_eq!((e.get_form().inbox_position, e.get_form().inbox_count), (1, 1));
    e.invoke_organize();
    d.settle();
    assert!(!e.get_form().open);
    assert!(d.item("Make a call").workflow.inbox);
    assert!(!d.item("Operations").finished());
    assert!(!d.w.window.global::<Outline>().get_inbox_clear());
    Ok(())
}

#[test]
fn inbox_organizes_without_completing_and_advances() -> Result<()> {
    let d = Desk::new(&["Work"], |d| ["First", "Second"].iter().map(|name| {
        task(&d.lists[0], name, Default::default(), Workflow { inbox: true, ..Default::default() })
    }).collect())?;
    let (s, w) = (&d.s, &d.w);
    d.view("Inbox");
    d.select(&["First"]);
    d.editor().invoke_typed("Notes".into(), "Keep me".into());
    s.click(&w.window, "Organize & Next");
    d.settle();
    assert_eq!(d.item("First").task.description, "Keep me");
    assert!(!d.item("First").finished() && !d.item("First").workflow.inbox);
    assert_eq!(w.selected_ids(), [d.item("Second").id()]);
    s.click(&w.window, "Mark Organized");
    d.settle();
    s.shot(&w.window, "inbox-clear");
    let outline = w.window.global::<Outline>();
    assert!(outline.get_empty().starts_with("Inbox clear"));
    assert!(!w.window.global::<TaskShell>().get_show_details());
    s.click(&w.window, "Undo");
    d.settle();
    assert!(d.item("Second").workflow.inbox);
    w.set_search("nothing-matches");
    w.draw();
    assert!(outline.get_empty().starts_with("No matching"));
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
    assert!(w.dirty.get() && d.item("Estimate").workflow.inbox);
    s.click(&w.window, "Organize & Next");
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

    run("tag:Call", "Drop Tag");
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

#[cfg(feature = "calendar")]
#[test]
fn reopen_calendar_event_from_today() -> Result<()> {
    use crate::ui::calendar::{Cal, CalendarWindow, EventData, Frame};

    let d = Desk::new(&["Studio"], |_| vec![])?;
    let (s, w) = (&d.s, &d.w);
    let stamp = day(0).strftime("%Y%m%d");
    for (name, hour) in [("Budget", "10"), ("Planning", "15")] {
        let ics = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:{name}\nSUMMARY:{name}\nDTSTART:{stamp}T{hour}0000\nDURATION:PT1H\nEND:VEVENT\nEND:VCALENDAR");
        thurn_mail::send::block_on(cal::import_ics(&s.gui.cfg(), &s.gui.paths, &d.lists[0], &ics))?;
    }
    d.view("Today");
    let open = |name: &str| {
        let label = || w.shown.borrow().iter().flatten().find_map(|r| match r {
            planner::Row::Event(e) if e.summary == name => Some(format!("{} {name}", e.time)),
            _ => None,
        });
        s.wait(|| label().is_some());
        s.shot(&w.window, &format!("before-{name}"));
        s.click(&w.window, &label().unwrap());
    };
    open("Budget");
    let calendar = s.window::<CalendarWindow>();
    let form = calendar.global::<EventData>();
    let grid = calendar.global::<Cal>();
    assert!(form.get_attached());
    assert_eq!(form.get_summary(), "Budget");
    s.click(&calendar, "Cancel");
    assert!(!form.get_attached());

    w.present();
    open("Planning");
    assert!(form.get_attached());
    assert_eq!(form.get_summary(), "Planning");
    s.shot(&calendar, "today-reopened-event");
    s.click(&calendar, "Cancel");
    assert!(!form.get_attached());
    assert_eq!(grid.get_editing(), -1);
    assert!(!calendar.global::<Frame>().get_blocked());
    s.click(&calendar, "Planning");
    assert!(form.get_attached());
    assert_eq!(form.get_summary(), "Planning");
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
    s.shot(&w.window, "today-events");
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

#[test]
fn find_time_and_copy_meeting_deadlines_in_one_draft() -> Result<()> {
    use slint::Model as _;
    let d = Desk::new(&["Work", "Personal"], |d| ["Prepare", "Follow up"].iter().map(|name| {
        task(&d.lists[0], name, TaskEdit { planned: Some(Some(day(1))), ..Default::default() }, Default::default())
    }).collect())?;
    let (w, s, e) = (&d.w, &d.s, d.editor());
    let stamp = day(1).strftime("%Y%m%d");
    for (list, title, start, end, extra) in [
        (0, "Standup", "0800", "1000", "RRULE:FREQ=DAILY;COUNT=2"),
        (1, "Call", "0930", "1015", "TRANSP:OPAQUE"),
        (1, "Optional", "1015", "1200", "TRANSP:TRANSPARENT"),
    ] {
        let ics = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:{title}\nSUMMARY:{title}\nDTSTART:{stamp}T{start}00\nDTEND:{stamp}T{end}00\n{extra}\nEND:VEVENT\nEND:VCALENDAR");
        thurn_mail::send::block_on(cal::import_ics(&s.gui.cfg(), &s.gui.paths, &d.lists[list], &ics))?;
    }
    d.view("All Tasks");
    d.select(&["Prepare"]);
    let panel = || e.get_form().availability;
    let open = |name: &str| {
        s.click(&w.window, name);
        s.wait(|| panel().choices.row_count() > 0);
    };
    open("Find Time");
    assert_eq!(panel().choices.row_count(), 30);
    assert!(panel().choices.row_data(0).unwrap().starts_with("10:15"));
    e.invoke_schedule("option".into(), 2);
    s.shot(&w.window, "tasks-find-time");
    assert_eq!(panel().choices.row_count(), 28);
    s.click(&w.window, "Plan This Time");
    assert!(d.item("Prepare").work_block().is_none() && w.dirty.get());
    open("Due by Event");
    assert_eq!(panel().choices.row_count(), 4);
    assert!(panel().choices.row_data(3).unwrap().contains("Standup"));
    e.invoke_schedule("choice".into(), 3);
    e.invoke_schedule("option".into(), 1);
    s.shot(&w.window, "tasks-meeting-deadline");
    s.click(&w.window, "Set Deadline");
    assert!(!e.get_form().deadline.unset);
    s.click(&w.window, "Save");
    d.settle();
    let saved = d.item("Prepare");
    let block = saved.work_block().unwrap();
    assert_eq!(block.minutes, 60);
    assert_eq!(cal::Tz::LOCAL.display(block.bounds().unwrap().0).datetime(), day(1).at(10,15,0,0));
    assert!(matches!(saved.task.deadline, Some(TaskDate::Time { local, .. }) if local == day(2).at(7,45,0,0)));
    assert!(saved.task.start.is_none() && saved.task.description.is_empty());
    d.select(&["Prepare"]);
    s.shot(&w.window, "tasks-work-block");
    s.click(&w.window, "Remove work time");
    s.click(&w.window, "Cancel");
    assert_eq!(d.item("Prepare").work_block(), Some(block));
    d.select(&["Follow up"]);
    open("Find Time");
    assert!(panel().choices.row_data(0).unwrap().starts_with("11:15"));
    s.click(&w.window, "Close");
    assert!(!w.dirty.get());
    w.undo();
    d.settle();
    assert!(d.item("Prepare").work_block().is_none() && d.item("Prepare").task.deadline.is_none());
    Ok(())
}

#[test]
fn schedule_respects_all_day_events_and_task_dates() -> Result<()> {
    use slint::Model as _;
    let d = Desk::new(&["Work"], |d| vec![
        task(&d.lists[0], "Briefing", TaskEdit {
            start: Some(Some(TaskDate::Day(day(1)))),
            planned: Some(Some(day(1))),
            deadline: Some(Some(TaskDate::Day(day(2)))),
            ..Default::default()
        }, Workflow { inbox: true, ..Default::default() })
    ])?;
    let (w, s, e) = (&d.w, &d.s, d.editor());
    let stamp = day(1).strftime("%Y%m%d");
    let end = day(2).strftime("%Y%m%d");
    let ics = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:trip\nSUMMARY:Trip\nDTSTART;VALUE=DATE:{stamp}\nDTEND;VALUE=DATE:{end}\nEND:VEVENT\nEND:VCALENDAR");
    thurn_mail::send::block_on(cal::import_ics(&s.gui.cfg(), &s.gui.paths, &d.lists[0], &ics))?;
    d.view("Inbox");
    w.window.window().set_size(LogicalSize::new(720., 520.));
    s.wait(|| w.narrow.get());
    w.browse_inbox(0);
    let panel = || e.get_form().availability;
    e.invoke_schedule("time".into(), 0);
    s.wait(|| panel().days.row_count() == 7);
    assert_eq!(panel().day, 1);
    assert!(panel().days.row_data(0).unwrap().contains("No times"));
    assert!(panel().days.row_data(2).unwrap().contains("No times"));
    e.invoke_schedule("day".into(), 0);
    assert_eq!(panel().choices.row_count(), 0);
    assert!(panel().apply.is_empty());
    e.invoke_schedule("day".into(), 1);
    s.shot(&w.window, "tasks-time-narrow");
    s.click(&w.window, "Plan This Time");
    assert!(w.dirty.get() && !e.get_form().work.is_empty());
    e.invoke_schedule("event".into(), 0);
    s.wait(|| panel().choices.row_count() == 1);
    assert_eq!(panel().options.row_count(), 2);
    assert!(panel().message.contains("planned work ends after"));
    e.invoke_schedule("option".into(), 1);
    assert!(panel().apply.is_empty(), "day before the task starts");
    e.invoke_schedule("week".into(), 1);
    e.invoke_schedule("close".into(), 0);
    s.settle();
    assert!(!panel().open && w.dirty.get());
    e.invoke_organize();
    d.settle();
    assert_eq!(d.item("Briefing").planned(), Some(day(2)));
    assert!(d.item("Briefing").work_block().is_some());
    d.view("All Tasks");
    d.select(&["Briefing"]);
    w.schedule(day(1), false);
    d.settle();
    assert!(d.item("Briefing").workflow.work_block.is_none());
    Ok(())
}

#[test]
fn custom_estimate_and_linked_deadline_follow_only_the_chosen_meeting() -> Result<()> {
    use slint::Model as _;
    let d = Desk::new(&["Work"], |d| vec![task(&d.lists[0], "Report", Default::default(), Default::default())])?;
    let (s, w, e) = (&d.s, &d.w, d.editor());
    let update = |hour: i32| -> Result<()> {
        let ics = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:sync\nSUMMARY:Planning\nDTSTART:{}T{hour:02}0000\nDURATION:PT1H\nEND:VEVENT\nEND:VCALENDAR", day(1).strftime("%Y%m%d"));
        s.db.put_event(d.lists[0].id, "local:sync", &hour.to_string(), &ics)?;
        Ok(())
    };
    update(12)?;
    d.view("All Tasks");
    d.select(&["Report"]);
    let panel = || e.get_form().availability;
    e.invoke_schedule("time".into(), 0);
    s.wait(|| panel().options.row_count() == 5);
    e.invoke_schedule("option".into(), 4);
    e.invoke_schedule("minutes".into(), 45);
    s.shot(&w.window, "custom-duration");
    s.click(&w.window, "Save Estimate Only");
    assert_eq!(e.get_form().estimate, 45);
    e.invoke_schedule("event".into(), 0);
    s.wait(|| panel().choices.row_count() > 0);
    e.invoke_schedule("option".into(), 2);
    e.invoke_schedule("follow".into(), 1);
    s.shot(&w.window, "link-meeting");
    s.click(&w.window, "Set Deadline");
    s.click(&w.window, "Save");
    d.settle();
    let saved = d.item("Report");
    assert!(saved.workflow.meeting.is_some() && saved.workflow.work_block.is_none());
    assert_eq!(saved.workflow.estimate_minutes, Some(45));
    let refresh = || {
        s.gui.refresh_tasks();
        s.wait(|| !s.gui.checking_linked_deadlines());
        w.reload();
    };
    update(14)?;
    refresh();
    let moved = d.item("Report");
    assert!(matches!(&moved.task.deadline, Some(TaskDate::Time { local, .. }) if *local == day(1).at(13,30,0,0)), "{:?}", moved.task.deadline);
    let edit = TaskEdit { deadline: Some(Some(TaskDate::Day(day(3)))), ..Default::default() };
    d.store(&[TaskAction::Edit(Box::new(moved.clone()), edit, moved.workflow)])?;
    update(15)?;
    refresh();
    assert_eq!(d.item("Report").task.deadline, Some(TaskDate::Day(day(3))));
    assert!(d.item("Report").workflow.meeting.is_none());
    Ok(())
}

#[test]
fn today_workload_and_rescheduling_keep_the_deadline() -> Result<()> {
    let now = cal::Tz::LOCAL.resolve(day(0).at(9, 15, 0, 0)).unwrap();
    let d = Desk::new(&["Work"], |d| {
        let make = |name, minutes, block| task(&d.lists[0], name, TaskEdit {
            planned: Some(Some(day(0))), deadline: Some(Some(TaskDate::Day(day(2)))), ..Default::default()
        }, Workflow { estimate_minutes: minutes, work_block: block, ..Default::default() });
        vec![
            make("Review launch notes", Some(30), None),
            make("Prepare the quarterly report", Some(480), None),
            make("Send meeting agenda", None, None),
            make("Review budget", Some(45), Some(cal::WorkBlock { start: (now + 45.minutes()).as_second(), minutes: 45 })),
        ]
    })?;
    let (s, w, p) = (&d.s, &d.w, d.planner());
    let stamp = day(0).strftime("%Y%m%d");
    let ics = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:review\nSUMMARY:Design Review\nDTSTART:{stamp}T100000\nDURATION:PT1H\nEND:VEVENT\nEND:VCALENDAR");
    thurn_mail::send::block_on(cal::import_ics(&s.gui.cfg(), &s.gui.paths, &d.lists[0], &ics))?;
    w.agenda.borrow_mut().clock = Some(now);
    d.view("Today");
    s.wait(|| !p.get_workload().is_empty());
    assert!(p.get_upcoming().contains("Design Review"));
    assert_eq!((p.get_fits(), p.get_conflicts()), (1,1));
    assert!(p.get_shortage().contains("over capacity"));
    assert!(p.get_workload().contains("1 needs an estimate"));
    assert_eq!(p.get_shortage(), "1h 30m over capacity");
    s.shot(&w.window, "today-plan");
    w.window.window().set_size(LogicalSize::new(520., 540.));
    s.settle();
    s.shot(&w.window, "today-plan-small");
    w.window.window().set_size(LogicalSize::new(1130., 730.));
    s.settle();
    for (label, title) in [("Find Work", "Review launch notes"), ("Resolve Conflicts (1)", "Review budget")] {
        s.click(&w.window, label);
        let e = d.editor();
        assert_eq!(e.get_title(), title);
        assert!(e.get_form().availability.open);
        e.invoke_schedule("close".into(), 0);
        assert!(!w.dirty.get());
    }
    s.click(&w.window, "Reschedule…");
    let picker = s.window::<TaskChoiceWindow>();
    s.shot(&picker, "today-reschedule");
    s.click(&picker, "Choose Date…");
    s.settle();
    let title = d.editor().get_title().to_string();
    s.click(&w.window, "Tomorrow");
    s.click(&w.window, "Apply");
    d.settle();
    assert_eq!(d.item(&title).planned(), Some(day(1)));
    assert_eq!(d.item(&title).task.deadline, Some(TaskDate::Day(day(2))));
    w.undo();
    d.settle();
    assert_eq!(d.item(&title).planned(), Some(day(0)));
    Ok(())
}
